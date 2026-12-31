import { execFileSync, spawn } from "node:child_process";
import { createRequire } from "node:module";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { guardPages } from "./lib/guard.mjs";
import { hubListening } from "./lib/hub.mjs";
import { until } from "./lib/wait.mjs";

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT || "playwright");

const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../../..");
const fw = process.env.FW || path.join(root, "target/debug/fw");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-close-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}
const SETTLE_MS = 60000;
const git = (dir, ...args) =>
  execFileSync("git", ["-C", dir, "-c", "user.name=e2e", "-c", "user.email=e2e@e2e", "-c", "commit.gpgsign=false", ...args], { encoding: "utf8" }).trim();

const bin = path.join(tmp, "bin");
fs.mkdirSync(bin);
const claudeConfig = path.join(tmp, "claude-config");
fs.mkdirSync(claudeConfig);
const question = JSON.stringify({
  tool_name: "mcp__flywheel__ask_operator",
  tool_use_id: "q1",
  tool_input: { kind: "decide", text: "Drop the table?", options: ["Drop it", "Keep it"], recommendation: "Drop it: nothing reads it.", context: "The table has had no reads for a month, and it costs a nightly backup." },
});
fs.writeFileSync(path.join(bin, "claude"), `#!/bin/sh
[ -n "$FLYWHEEL_HUB_SESSION" ] && printf '%s %s\\n' "$FLYWHEEL_HUB_SESSION" "$FLYWHEEL_HUB_REPORT_SECRET" > "${tmp}/$FLYWHEEL_HUB_SESSION.id"
echo 'fake claude'
rep() { printf '%s' "$2" | "$FW_BIN" hub report --source claude --event "$1" --stdin; }
case "$*" in *ASK-FIRST*)
  rep UserPromptSubmit '{"prompt":"go"}'
  rep PreToolUse '${question}'
  rep PostToolUse '${question}'
  rep Stop '{"last_assistant_message":"Asked."}'
  touch "${tmp}/asked";;
esac
printf '> '
exec cat >/dev/null
`, { mode: 0o755 });
const repo = path.join(tmp, "repo");
fs.mkdirSync(repo);
git(repo, "init", "-q", "-b", "main");
fs.writeFileSync(path.join(repo, "Cargo.toml"), "[package]\n");
fs.writeFileSync(path.join(repo, ".gitignore"), "target/\n");
git(repo, "add", ".");
git(repo, "commit", "-q", "-m", "init");
const state = path.join(tmp, "state");
const port = process.env.PORT ? Number(process.env.PORT) : 0;
let base = "";
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", String(port), "--no-flywheel"], {
  env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", CLAUDE_CONFIG_DIR: claudeConfig, FW_BIN: fw },
  stdio: ["ignore", "ignore", "inherit"],
});

let browser;
try {
  ({ base } = await hubListening(state, hub));
  const token = fs.readFileSync(path.join(state, "token"), "utf8").trim();
  const api = async (method, url, body) => {
    const response = await fetch(base + url, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    if (!response.ok) throw new Error(`${method} ${url}: ${response.status} ${text}`);
    return text ? JSON.parse(text) : null;
  };

  const ws = await api("POST", "/api/workspaces", { name: "e2e", folders: [repo] });
  const done = await api("POST", "/api/sessions", {
    workspace_id: ws.id, kind: "shell", name: "worker", command: ["sh", "-c", "sleep 1"],
    worktree: { task: "feat-x" }, cols: 100, rows: 30,
  });
  const wt = done.worktree.path;
  fs.writeFileSync(path.join(wt, "x"), "x");
  git(wt, "add", "x");
  git(wt, "commit", "-q", "-m", "x");
  fs.mkdirSync(path.join(wt, "target/debug"), { recursive: true });
  fs.writeFileSync(path.join(wt, "target/debug/blob"), Buffer.alloc(3 * 1024 * 1024));
  const busy = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "busy", worktree: { task: "feat-y" }, cols: 100, rows: 30 });
  fs.writeFileSync(path.join(busy.worktree.path, "y"), "y");
  git(busy.worktree.path, "add", "y");
  git(busy.worktree.path, "commit", "-q", "-m", "y");
  fs.writeFileSync(path.join(busy.worktree.path, "notes.md"), "unsaved");
  await until("worker exits", async () => (await api("GET", `/api/sessions/${done.id}`)).state === "exited");

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);
  const desk = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await desk.newPage();
  await page.goto(`${base}/login?token=${token}`);
  await page.waitForURL(`${base}/`);
  await page.waitForFunction(() => typeof closeSession === "function" && state.sessions.length >= 2, null, { timeout: SETTLE_MS });

  await page.evaluate((id) => openSession(id), done.id);
  await page.waitForSelector(".pane", { timeout: SETTLE_MS });
  const box = await page.locator(".pane").first().boundingBox();
  await page.evaluate(({ id, x, y }) => {
    const pane = L.panes(activeTab().root).find((p) => p.session === id);
    paneMenu({ id: pane.id, sessionId: id }, x, y);
  }, { id: done.id, x: box.x + 50, y: box.y + 50 });
  const item = page.locator("#ctx-menu").getByText("Close session worker");
  check(await item.count() === 1, "the pane menu offers Close session");
  await item.click();
  await page.waitForSelector("#dlg-close[open]", { timeout: SETTLE_MS });
  await page.waitForFunction(() => !document.querySelector("#cl-ok").disabled, null, { timeout: SETTLE_MS });
  const shown = await page.evaluate(() => ({
    rows: [...document.querySelectorAll("#cl-list li")].map((li) => li.textContent),
    removeOk: !document.querySelector("#cl-wt-remove").disabled,
    cleanOk: !document.querySelector("#cl-build-clean").disabled,
    why: document.querySelector("#cl-wt-why").textContent,
  }));
  check(shown.rows.some((r) => /not merged: 1 commit\(s\) main lacks/.test(r)), `the checklist says not merged (${shown.rows})`);
  check(shown.rows.some((r) => /build output target\/ present/.test(r)), `the checklist lists target/ (${shown.rows})`);
  check(shown.removeOk && shown.cleanOk, "remove and clean are offered (nothing lost)");
  check(/branch is kept/.test(shown.why), `it says the branch is kept (${shown.why})`);
  await page.screenshot({ path: path.join(out, "close-checklist.png") });
  await page.check("#cl-wt-remove");
  await page.check("#cl-build-clean");
  await page.uncheck("#cl-forget");
  await page.click("#cl-ok");
  await page.waitForSelector("#dlg-close", { state: "hidden", timeout: SETTLE_MS });
  const after = await api("GET", `/api/sessions/${done.id}`);
  const close = after.ended && after.ended.close;
  check(close && close.worktree.outcome === "done" && close.build.outcome === "done", `the close ran as fw hub close does (${JSON.stringify(close && [close.worktree, close.build])})`);
  check(!fs.existsSync(wt), "the worktree is gone");
  check(/feat-x/.test(git(repo, "branch", "--list", "*feat-x")), "its unmerged branch is kept");
  check(after.id === done.id, "kept in the list when asked to (its outcome on its record)");

  await api("POST", "/api/verdicts", { repo: busy.worktree.path, base: "main", head: "feat-y", verdict: "READY" })
    .catch(async () => api("POST", "/api/verdicts", { repo: busy.worktree.path, base: "main", head: git(busy.worktree.path, "rev-parse", "HEAD"), verdict: "READY" }));
  await page.evaluate((id) => inspector.toggle(id), busy.id);
  await page.waitForFunction(() => /all 1 commits READY/.test(document.querySelector("#inspector [data-wk=reviews]")?.textContent || ""), null, { timeout: SETTLE_MS })
    .then(() => check(true, "the inspector shows review coverage of its branch"))
    .catch(async () => check(false, `the inspector shows review coverage (${await page.locator("#inspector").textContent()})`));
  const inspectClose = page.locator(".inspector").getByRole("button", { name: "Close session" });
  check(await inspectClose.count() >= 1, "the inspector offers Close session");
  await inspectClose.first().click();
  await page.waitForSelector("#dlg-close[open]", { timeout: SETTLE_MS });
  await page.waitForFunction(() => !document.querySelector("#cl-ok").disabled, null, { timeout: SETTLE_MS });
  const busyShown = await page.evaluate(() => ({
    removeOff: document.querySelector("#cl-wt-remove").disabled,
    why: document.querySelector("#cl-wt-why").textContent,
  }));
  check(busyShown.removeOff && /untracked/.test(busyShown.why), `remove is refused over untracked work (${busyShown.why})`);
  await page.click("#cl-ok");
  await page.waitForFunction(() => !document.querySelector("#cl-kill").hidden, null, { timeout: SETTLE_MS });
  const said = await page.locator("#cl-state").textContent();
  check(/not at rest/.test(said), `a busy agent is not closed mid-flight (${said})`);
  await page.screenshot({ path: path.join(out, "close-busy.png") });
  await page.click("#dlg-close button[value=cancel]");
  check((await api("GET", `/api/sessions/${busy.id}`)).state === "running", "cancelled: it still runs");
  check(fs.existsSync(path.join(busy.worktree.path, "notes.md")), "its untracked work stays");

  const plain = path.join(tmp, "repo.worktrees", "plain-work");
  git(repo, "worktree", "add", "-q", "-b", "plain-work", plain, "main");
  await page.evaluate((id) => pickScope(id), ws.id);
  await page.waitForSelector(".ws-worktrees", { timeout: 70000 });
  const folded = await page.evaluate(() => ({
    line: document.querySelector(".ws-worktrees").textContent,
    rows: document.querySelectorAll(".ws-change").length,
    height: document.querySelector(".ws-worktrees").getBoundingClientRect().height,
  }));
  check(/1 not tracked/.test(folded.line) && folded.rows === 0 && folded.height < 40, `one quiet folded line, no row per worktree (${JSON.stringify(folded)})`);
  await page.click(".ws-worktrees");
  await page.locator(".ws-change button", { hasText: "adopt" }).click();
  await page.waitForSelector(".ws-change-list .ws-change[data-change]", { timeout: SETTLE_MS });
  check(await page.locator(".ws-worktrees").getAttribute("aria-expanded") === "true", "it stays open, the worktree now adopted");
  const adopted = await api("GET", "/api/changes");
  check(adopted.changes.length === 1 && adopted.changes[0].worktree.branch === "plain-work", "adopted from the list");
  check(adopted.changes[0].base_from === "reflog", `its base came from its reflog (${adopted.changes[0].base_from})`);
  await page.screenshot({ path: path.join(out, "adopted.png") });
  fs.writeFileSync(path.join(plain, "scratch.md"), "keep me");
  await page.locator(".ws-change[data-change] button", { hasText: "close" }).click();
  await page.waitForSelector("#dlg-close[open]", { timeout: SETTLE_MS });
  await page.waitForFunction(() => !document.querySelector("#cl-ok").disabled, null, { timeout: SETTLE_MS });
  check(await page.locator("#cl-wt-remove").isDisabled(), "remove is refused while the adopted worktree holds untracked work");
  await page.click("#dlg-close button[value=cancel]");
  fs.rmSync(path.join(plain, "scratch.md"));
  await page.locator(".ws-change[data-change] button", { hasText: "close" }).click();
  await page.waitForSelector("#dlg-close[open]", { timeout: SETTLE_MS });
  await page.waitForFunction(() => !document.querySelector("#cl-ok").disabled, null, { timeout: SETTLE_MS });
  check(await page.locator("#cl-forget").isHidden(), "a change has no list entry to forget");
  await page.check("#cl-wt-remove");
  await page.click("#cl-ok");
  await page.waitForSelector("#dlg-close", { state: "hidden", timeout: SETTLE_MS });
  check(!fs.existsSync(plain), "the adopted worktree is removed (clean, nothing lost)");
  check((await api("GET", "/api/changes")).changes.length === 0, "and no longer tracked");

  const lead = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "lead", cols: 100, rows: 30 });
  await api("PUT", `/api/sessions/${lead.id}/start-policy`, { policy: "allowed" });
  const workers = [];
  for (const name of ["left-a", "left-b"]) {
    const worker = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name, opened_by: lead.id, cols: 100, rows: 30 });
    await api("POST", `/api/sessions/${worker.id}/kill`);
    workers.push(worker);
  }
  const mine = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "shell", name: "mine", command: ["true"], cols: 100, rows: 30 });
  for (const s of [...workers, mine]) await until(`${s.name} exits`, async () => (await api("GET", `/api/sessions/${s.id}`)).state === "exited");
  await api("DELETE", `/api/sessions/${lead.id}`);
  const gone = workers.map((w) => w.id);
  await page.waitForFunction(({ id, gone }) => !sessionById(id) && gone.every((g) => sessionById(g)?.state === "exited"), { id: lead.id, gone }, { timeout: SETTLE_MS });
  const list = () => page.evaluate((gone) => ({
    folds: [...document.querySelectorAll("#workspaces .fold-line")].map((l) => l.textContent),
    rows: [...document.querySelectorAll("#workspaces li.session")].map((r) => r.dataset.id).filter((id) => gone.includes(id)),
  }), gone);
  const fold = page.locator("#workspaces .session-fold[data-id^='ended:lead-gone:'] .fold-line");
  const foldedOnce = (s) => s.rows.length === 0 && s.folds.length === 1 && /^2 ended/.test(s.folds[0]) && /left-a/.test(s.folds[0]) && /left-b/.test(s.folds[0]);
  let seen = await list();
  check(foldedOnce(seen), `workspace: ended workers of a removed lead are one folded line (${JSON.stringify(seen)})`);
  check(await page.locator(`#workspaces li.session[data-id="${mine.id}"]`).count() === 1, "an ended session the operator started stays a row");
  const offset = await fold.evaluate((line, id) => {
    const row = document.querySelector(`#workspaces li.session[data-id="${id}"]`);
    const mid = (node) => node.getBoundingClientRect().left + node.getBoundingClientRect().width / 2;
    const left = (node) => node.getBoundingClientRect().left;
    return { dot: mid(line.querySelector(".dot")) - mid(row.querySelector(".dot")), label: left(line.querySelector("b")) - left(row.querySelector(".session-name")) };
  }, mine.id);
  check(Math.abs(offset.dot) < 1 && Math.abs(offset.label) < 1, `its dot and label line up with the rows (${JSON.stringify(offset)})`);
  await fold.click();
  check((await list()).rows.length === 2, "the line opens to its sessions");
  await fold.click();
  await page.evaluate((id) => openSession(id), gone[1]);
  await page.waitForFunction((id) => state.attached === id, gone[1], { timeout: SETTLE_MS });
  seen = await list();
  check(seen.rows.length === 1 && seen.rows[0] === gone[1], `the attached one stays in sight while folded (${JSON.stringify(seen)})`);
  await page.evaluate((id) => openSession(id), busy.id);
  await page.waitForFunction((id) => state.attached === id, busy.id, { timeout: SETTLE_MS });
  await page.fill("#list-filter", "left-");
  check((await list()).rows.length === 2, "the filter finds them");
  await page.fill("#list-filter", "");
  await page.evaluate(() => {
    pickScope("all");
    state.restingOpen = true;
    render();
  });
  for (const by of ["", "@workspace", "@lead"]) {
    await page.evaluate((key) => setGroupBy(key), by);
    seen = await list();
    check(foldedOnce(seen), `Everything ${by || "by state"}: one folded line (${JSON.stringify(seen)})`);
  }
  await page.evaluate(() => setGroupBy(""));
  await page.setViewportSize({ width: 390, height: 844 });
  const fits = await fold.evaluate((l) => ({ height: l.getBoundingClientRect().height, over: l.scrollWidth > l.clientWidth }));
  check(fits.height >= 44 && fits.height < 60 && !fits.over, `phone: the line is one row a finger can hit (${JSON.stringify(fits)})`);
  const closeAll = page.getByRole("button", { name: "Close all 2 ended sessions" });
  const target = await closeAll.evaluate((b) => ({ height: b.getBoundingClientRect().height, right: b.getBoundingClientRect().right, side: document.querySelector("#sidebar").getBoundingClientRect().right }));
  check(target.height >= 44 && target.right <= target.side + 1, `phone: Close all fits beside it (${JSON.stringify(target)})`);
  await page.setViewportSize({ width: 1440, height: 900 });

  const boss = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "boss", cols: 100, rows: 30 });
  await api("PUT", `/api/sessions/${boss.id}/start-policy`, { policy: "allowed" });
  const under = {};
  for (const name of ["kid-a", "kid-b", "kid-live", "kid-handoff", "kid-ask"]) {
    under[name] = await api("POST", "/api/sessions", {
      workspace_id: ws.id, kind: "claude", name, opened_by: boss.id, cols: 100, rows: 30,
      ...(name === "kid-a" ? { worktree: { task: "kid-a" } } : {}),
      ...(name === "kid-ask" ? { prompt: "ASK-FIRST" } : {}),
    });
  }
  const kept = under["kid-a"].worktree.path;
  fs.writeFileSync(path.join(kept, "draft.md"), "unsaved");
  const tool = async (id, name, args) => {
    const file = path.join(tmp, `${id}.id`);
    await until(`${name} caller`, async () => fs.existsSync(file) && fs.readFileSync(file, "utf8").endsWith("\n"));
    const [session, secret] = fs.readFileSync(file, "utf8").trim().split(" ");
    const response = await fetch(`${base}/api/telemetry/mcp`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-flywheel-session": session, "x-flywheel-secret": secret },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } }),
    });
    const body = await response.json();
    if (!response.ok || body.error || body.result?.isError) throw new Error(`${name}: ${JSON.stringify(body)}`);
  };
  await tool(under["kid-handoff"].id, "handoff", { prompt: "go on from here" });
  await until("kid-ask asks", async () => fs.existsSync(path.join(tmp, "asked")));
  for (const name of ["kid-a", "kid-b", "kid-handoff", "kid-ask"]) {
    await api("POST", `/api/sessions/${under[name].id}/kill`);
    await until(`${name} exits`, async () => (await api("GET", `/api/sessions/${under[name].id}`)).state === "exited");
  }
  await page.evaluate((id) => pickScope(id), ws.id);
  const closeKids = page.locator(`#workspaces .session-fold[data-id="ended:${boss.id}"] .fold-close`);
  await page.waitForFunction((id) => {
    const line = document.querySelector(`#workspaces .session-fold[data-id="ended:${id}"]`);
    return line && /^4 ended/.test(line.textContent) && line.querySelector(".fold-close")?.getAttribute("aria-label") === "Close all 3 ended sessions";
  }, boss.id, { timeout: SETTLE_MS });
  await page.screenshot({ path: path.join(out, "close-all-line.png") });
  await closeKids.click();
  await page.waitForSelector("#dlg-confirm[open]", { timeout: SETTLE_MS });
  await page.screenshot({ path: path.join(out, "close-all-confirm.png") });
  await page.click("#dlg-confirm button[value=cancel]");
  check((await api("GET", `/api/sessions/${under["kid-a"].id}`)).state === "exited", "Close all cancelled: nothing is closed");
  await closeKids.click();
  await page.click("#confirm-ok");
  await page.waitForFunction((ids) => ids.every((id) => !sessionById(id)), [under["kid-a"].id, under["kid-b"].id], { timeout: SETTLE_MS });
  await page.locator(".toast", { hasText: /Closed 2 ended sessions; 1 not closed \(.*kid-ask left a question/ }).waitFor({ timeout: SETTLE_MS });
  await page.screenshot({ path: path.join(out, "close-all-done.png") });
  const left = (await api("GET", "/api/sessions")).sessions.map((s) => s.id);
  check(!left.includes(under["kid-a"].id) && !left.includes(under["kid-b"].id), "Close all takes the lead's ended workers off the hub");
  check([boss.id, under["kid-live"].id, mine.id, ...gone].every((id) => left.includes(id)), "and nothing else: the lead, its running worker and other ended sessions stay");
  check([under["kid-handoff"].id, under["kid-ask"].id].every((id) => left.includes(id)), "an ended worker with an open handoff or question is kept");
  check(await closeKids.getAttribute("aria-label") === "Close ended session kid-ask", "the one with a handoff is not offered");
  check(fs.existsSync(path.join(kept, "draft.md")), "a closed worker's worktree and unsaved work stay on disk");
} catch (error) {
  console.error(error);
  failures.push(String(error));
} finally {
  if (browser) await browser.close();
  hub.kill("SIGTERM");
}
console.log(failures.length ? `${failures.length} FAILED` : "all ok");
process.exit(failures.length ? 1 : 0);
