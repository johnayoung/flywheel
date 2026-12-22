import { spawn, execFileSync } from "node:child_process";
import { createRequire } from "node:module";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { guardPages } from "./lib/guard.mjs";
import { hubListening } from "./lib/hub.mjs";
import { sleep, until } from "./lib/wait.mjs";

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT || "playwright");

const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../../..");
const fw = process.env.FW || path.join(root, "target/debug/fw");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-spec-author-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}

const bin = path.join(tmp, "bin");
fs.mkdirSync(bin);
const launches = path.join(tmp, "launches");
fs.mkdirSync(launches);
const claudeConfig = path.join(tmp, "claude-config");
fs.mkdirSync(claudeConfig);
fs.writeFileSync(
  path.join(bin, "claude"),
  `#!/bin/sh
[ "$1" = --version ] && { echo '2.1.0 (Claude Code)'; exit 0; }
d="$LAUNCHES/$(date +%s%N)-$$"
for a in "$@"; do printf '%s\\n' "$a"; done > "$d.args.tmp"
env > "$d.env.tmp"
mv "$d.env.tmp" "$d.env" && mv "$d.args.tmp" "$d.args"
echo 'fake claude'
printf '> '
exec cat >/dev/null
`,
  { mode: 0o755 },
);
const git = (...args) => execFileSync("git", ["-C", repo, ...args], { stdio: "ignore" });
const repo = path.join(tmp, "repo");
fs.mkdirSync(repo);
git("init", "-q", "-b", "main");
fs.writeFileSync(path.join(repo, "README"), "x");
git("add", ".");
git("-c", "user.name=e2e", "-c", "user.email=e2e@example.invalid", "commit", "-q", "-m", "init");
const state = path.join(tmp, "state");
const env = { ...process.env, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", CLAUDE_CONFIG_DIR: claudeConfig, FW_BIN: fw, LAUNCHES: launches, FLYWHEEL_HOME: path.join(tmp, "fwhome") };
for (const k of Object.keys(env)) if (k.startsWith("FLYWHEEL_") && k !== "FLYWHEEL_HOME") delete env[k];
execFileSync(fw, ["init", "--no-skills"], { cwd: repo, env, stdio: "ignore" });
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", "0"], { env, stdio: ["ignore", "ignore", "inherit"] });

const draft = {
  name: "Staged",
  outcome: "it is staged",
  scope_in: ["a"],
  scope_out: ["b"],
  criteria: [
    { id: "C1", text: "one" },
    { id: "C2", text: "two" },
  ],
};
const question = {
  id: "q1",
  theme: "default",
  text: "default?",
  why: "the code cannot say",
  stakes: "low",
  options: [
    { label: "yes", detail: "do it", effect: "it shows" },
    { label: "no", detail: "skip it" },
  ],
  recommended: 0,
};

let browser;
try {
  const { base } = await hubListening(state, hub);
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

  const seen = new Set();
  const launch = async () => {
    const found = await until("a session launched", () => {
      const names = fs.readdirSync(launches).filter((f) => f.endsWith(".env") && !seen.has(f)).sort();
      return names[0] || null;
    }, 60000);
    seen.add(found);
    const stem = path.join(launches, found.slice(0, -4));
    const args = fs.readFileSync(`${stem}.args`, "utf8");
    const env = Object.fromEntries(
      fs.readFileSync(`${stem}.env`, "utf8").split("\n").filter((l) => l.includes("=")).map((l) => [l.slice(0, l.indexOf("=")), l.slice(l.indexOf("=") + 1)]),
    );
    const list = args.split("\n");
    const mcp = JSON.parse(list[list.indexOf("--mcp-config") + 1]);
    const pid = Number(found.slice(0, -4).split("-").pop());
    return { args, list, env, pid, headers: mcp.mcpServers.flywheel.headers };
  };
  const tool = async (agent, name, argumentsObj) => {
    const headers = { "content-type": "application/json", accept: "application/json, text/event-stream" };
    for (const [k, v] of Object.entries(agent.headers)) headers[k] = agent.env[String(v).replace(/^\$/, "").replace(/^\{/, "").replace(/\}$/, "")] || "";
    const response = await fetch(`${base}/api/telemetry/mcp`, {
      method: "POST",
      headers,
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: argumentsObj } }),
    });
    const answer = await response.json();
    const text = answer.result?.content?.[0]?.text || "";
    if (answer.result?.isError) throw new Error(`${name}: ${text}`);
    return text;
  };
  const ws = await api("POST", "/api/workspaces", { name: "e2e", folders: [repo] });
  const writtenSpec = async (name) => {
    const started = await api("POST", "/api/specs", { request: `build ${name}`, folder: repo });
    const author = await launch();
    await api("PUT", `/api/sessions/${started.session}/start-policy`, { policy: "allowed" });
    const said = await tool(author, "spec_ask", { name, request: `build ${name}`, questions: [question] });
    const id = JSON.parse(said.split("\n")[0]).spec;
    await api("POST", `/api/specs/${id}/answer`, { qid: "q1", choice: 0 });
    await api("POST", `/api/specs/${id}/submit`, {});
    await tool(author, "spec_draft", { draft });
    return { id, session: started.session, author };
  };

  const first = await writtenSpec("revisable");
  check(first.author.args.includes("--disable-slash-commands"), "a spec session starts with skills and slash commands off");
  await api("DELETE", `/api/sessions/${first.session}?force=true`);

  const second = await writtenSpec("scrappable");
  await api("DELETE", `/api/sessions/${second.session}?force=true`);

  const firstView = await api("GET", `/api/specs/${first.id}`);
  check(firstView.spec.state === "ready", `the first spec is ready with no author (${firstView.spec.state})`);

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);
  const desk = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await desk.newPage();
  await page.goto(`${base}/login?token=${token}`);
  await page.waitForURL(`${base}/`);
  await page.locator('[data-view="specs"]').click();
  await page.locator(`[data-sp-pick="${first.id}"]`).click();
  const trouble = page.locator(".sp-trouble");
  await trouble.waitFor({ timeout: 15000 }).catch(() => {});
  const labels = await trouble.locator("button").allTextContents();
  check(labels.join(",") === "Revise,Scrap", `a ready spec with no author offers Revise and Scrap (${labels})`);
  await page.screenshot({ path: path.join(out, "revise-scrap.png") });

  await trouble.locator("[data-sp-resume]").click();
  const reviser = await launch().catch(() => null);
  check(!!reviser && reviser.args.includes("build revisable") && reviser.args.includes("--disable-slash-commands"), "Revise starts a spec session whose first prompt carries the request");
  const revised = await api("GET", `/api/specs/${first.id}`);
  check(revised.spec.session_id && revised.spec.session_id !== first.session, "the new session is bound to the spec");

  await page.locator(`[data-sp-pick="${second.id}"]`).click();
  const drop = page.locator(".sp-trouble [data-sp-scrap]");
  const listed = (id) => page.locator(`[data-sp-pick="${id}"]`);
  const gone = async (id) => (await api("GET", "/api/specs")).every((s) => s.id !== id);
  await drop.click();
  const offered = await page.locator("#dlg-confirm .sheet-foot button:visible").allTextContents();
  check(offered.join(",") === "Cancel,Scrap and start over,Scrap", `Scrap asks once, with start over beside it (${offered})`);
  await page.screenshot({ path: path.join(out, "scrap-confirm.png") });
  await page.locator('#dlg-confirm button[value="cancel"]').click();
  check(!(await gone(second.id)), "Cancel keeps the spec");
  await drop.click();
  await page.locator("#confirm-ok").click();
  await listed(second.id).waitFor({ state: "detached", timeout: 15000 });
  check(await gone(second.id), "Scrap deletes the spec and its row leaves the list");
  check((await page.locator("#sp-req").inputValue()) === "", "plain Scrap leaves the new-spec form empty");
  await page.screenshot({ path: path.join(out, "scrapped.png") });

  const asking = await api("POST", "/api/specs", { request: "build again\nwith two lines", folder: repo });
  const asker = await launch();
  const said = await tool(asker, "spec_ask", { name: "again", request: "build again\nwith two lines", questions: [question] });
  const askingId = JSON.parse(said.split("\n")[0]).spec;
  const held = async () => (await api("GET", "/api/holds?kind=spec")).count;
  check((await held()) === 1, "an asking spec holds in Needs you");
  await listed(askingId).click();
  await drop.waitFor();
  await page.screenshot({ path: path.join(out, "asking-before-scrap.png") });
  await drop.click();
  await page.locator("#confirm-alt").click();
  await listed(askingId).waitFor({ state: "detached", timeout: 15000 });
  const form = page.locator("#sp-req");
  check((await form.inputValue()) === "build again\nwith two lines", `start over fills the old request in (${JSON.stringify(await form.inputValue())})`);
  check(await form.evaluate((el) => el === document.activeElement), "the request is focused for editing");
  check((await page.locator("#sp-folder").inputValue()) === repo, "the folder is kept");
  check((await gone(askingId)) && (await held()) === 0, "start over deletes the old spec and its hold");
  const sessions = (await api("GET", "/api/sessions")).sessions;
  check(!sessions.some((s) => s.id === asking.session), "its author session is gone");
  await page.screenshot({ path: path.join(out, "start-over-form.png") });
  await page.locator("[data-sp-start]").click();
  const again = await launch();
  check(again.args.includes("build again\nwith two lines"), "one click starts a new spec with the same request");
  await drop.waitFor();
  await page.screenshot({ path: path.join(out, "reading.png") });
  await drop.click();
  await page.locator("#confirm-ok").click();
  await page.locator("#sp-req").waitFor();
  check((await page.locator('[data-sp-pick^="pending:"]').count()) === 0, "a spec that has not asked yet is scrapped too");

  const third = await writtenSpec("approvable");
  await page.locator(`[data-sp-pick="${third.id}"]`).click();
  await page.locator("[data-sp-approve]").click();
  await page.locator("#confirm-ok").click();
  const builder = await launch().catch(() => null);
  check(!!builder && !builder.args.includes("--disable-slash-commands") && builder.list[builder.list.indexOf("--model") + 1] === "opus", "Approve starts a build session as a lead on opus");
  const approved = await api("GET", `/api/specs/${third.id}`);
  check(approved.spec.state === "approved" && !!approved.spec.export_path && fs.existsSync(approved.spec.export_path), "Approve exports the spec");
  await page.locator(".sp-review").waitFor({ timeout: 15000 }).catch(() => {});
  check((await page.locator("[data-sp-scrap]").count()) === 0, "an approved spec offers no Scrap");
  const badge = page.locator(".sp-review .sp-task-note");
  const working = await page.waitForFunction(() => document.querySelector(".sp-review .sp-task-note")?.textContent === "working", null, { timeout: 15000 }).then(() => true, () => false);
  check(working, `a running build session reads working (${await badge.textContent().catch(() => "")})`);
  await page.screenshot({ path: path.join(out, "build-working.png") });
  if (builder) process.kill(builder.pid, "SIGKILL");
  await until("the build session stops", async () => !(await api("GET", `/api/specs/${third.id}`)).build?.live, 30000).catch(() => {});
  const stopped = await page.waitForFunction(() => document.querySelector(".sp-review .sp-task-note")?.textContent === "not running", null, { timeout: 15000 }).then(() => true, () => false);
  check(stopped, `a build session that stopped reads not running (${await badge.textContent().catch(() => "")})`);
  await page.screenshot({ path: path.join(out, "build-not-running.png") });
} finally {
  if (browser) await browser.close();
  hub.kill("SIGTERM");
  await new Promise((r) => hub.once("exit", r));
}

console.log(`screenshots: ${out}`);
if (failures.length) {
  console.log(`${failures.length} check(s) failed`);
  process.exit(1);
}
fs.rmSync(tmp, { recursive: true, force: true });
