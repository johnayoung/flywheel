import { spawn } from "node:child_process";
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
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-inbox-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}

const bin = path.join(tmp, "bin");
fs.mkdirSync(bin);
const claudeConfig = path.join(tmp, "claude-config");
fs.mkdirSync(claudeConfig);
const ask = JSON.stringify({
  tool_name: "mcp__flywheel__ask_operator",
  tool_use_id: "t1",
  tool_input: {
    kind: "decide",
    text: "Which region?",
    options: ["eu-west", "us-east"],
    recommendation: "eu-west",
    context: "Most users are in Europe; us-east is cheaper.",
    cause: "deploy region",
  },
});
const questions = JSON.stringify({
  tool_name: "mcp__flywheel__ask_operator",
  tool_use_id: "t2",
  tool_input: {
    kind: "answer",
    text: "Two choices before I write the spec.",
    questions: [
      { theme: "Score", text: "How is the score computed?", why: "A rerun shows which check flipped.", options: [{ label: "equal weight", detail: "deterministic" }, { label: "per language" }], recommended: 0 },
      { theme: "Hub", text: "What does the hub show?", options: [{ label: "Readiness view" }, { label: "Run button only" }], recommended: 0 },
    ],
  },
});
fs.writeFileSync(
  path.join(bin, "claude"),
  `#!/bin/sh
rep() { printf '%s' "$2" | "$FW_BIN" hub report --source claude --event "$1" --stdin; }
case "$*" in *ASKME*)
  rep UserPromptSubmit '{"prompt":"deploy"}'
  rep PreToolUse '${ask}'
  rep PostToolUse '${ask}'
  rep Stop '{"last_assistant_message":"Which region?"}';;
*CHOOSE*)
  rep UserPromptSubmit '{"prompt":"spec"}'
  rep PreToolUse '${questions}'
  rep PostToolUse '${questions}'
  rep Stop '{"last_assistant_message":"Two choices."}';;
*SPEND*)
  rep statusline '{"cost":{"total_cost_usd":1.0}}'
  rep PreToolUse '{"tool_name":"Edit","tool_input":{"file_path":"/w/src/lib.rs"}}'
  rep statusline '{"cost":{"total_cost_usd":1.5}}'
  rep PreToolUse '{"tool_name":"Bash","tool_input":{"command":"cargo test -p app"}}'
  rep statusline '{"cost":{"total_cost_usd":1.98}}'
  rep statusline '{"cost":{"total_cost_usd":2.0}}';;
esac
printf '> '
while IFS= read -r line; do
  clean=$(printf '%s' "$line" | tr -cd 'a-zA-Z0-9 ,.;:-' | sed 's/^200//; s/201$//')
  [ -n "$clean" ] && rep UserPromptSubmit "{\\"prompt\\":\\"$clean\\"}" && echo "got: $clean" \\
    && rep Stop "{\\"last_assistant_message\\":\\"Deploying to $clean.\\\\n\\\\nIt takes ten minutes.\\"}"
done
`,
  { mode: 0o755 },
);
const repo = path.join(tmp, "repo");
fs.mkdirSync(path.join(repo, ".git"), { recursive: true });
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
  const regionGroup = async () => ((await api("GET", "/api/holds")).groups || []).find((g) => g.cause === "deploy region");

  const ws = await api("POST", "/api/workspaces", { name: "e2e", folders: [repo] });
  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);
  const phone = await browser.newContext({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });
  const pp = await phone.newPage();
  await pp.goto(`${base}/login?token=${token}`);
  await pp.waitForURL(`${base}/`);
  const caught = await until("all caught up", () => pp.evaluate(() => document.querySelector("#empty-attention .attn-caught-up")?.textContent || ""), 20000).catch(() => "");
  check(caught === "All caught up: nothing waits on you.", `phone: all caught up (${caught})`);
  const place = await pp.evaluate(() => {
    const r = document.querySelector("#empty-attention .attn-caught-up").getBoundingClientRect();
    const shifted = [...document.querySelectorAll("*")].filter((n) => n.scrollLeft > 0).map((n) => `${n.tagName}#${n.id}.${n.className}:${n.scrollLeft}`);
    return { left: r.left, right: r.right, scrollX: window.scrollX, shifted };
  });
  check(place.left >= 0 && place.right <= 391 && place.scrollX === 0 && !place.shifted.length, `phone: nothing is scrolled sideways (${JSON.stringify(place)})`);
  await pp.screenshot({ path: path.join(out, "phone-caught-up.png") });

  const a = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "a", prompt: "ASKME", cols: 100, rows: 30 });
  const first = await until("a's ask", regionGroup);
  check(!first.previous, "a first ask carries no earlier answer");
  await api("POST", "/api/holds/answer", { holds: first.holds.map((h) => h.id), answer: "us-east" });
  await until("a's answer recorded", async () => (await api("GET", `/api/decisions?session=${a.id}`)).decisions.find((d) => d.answer === "us-east"));

  const b = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "b", prompt: "ASKME", cols: 100, rows: 30 });
  const second = await until("b's ask", async () => {
    const g = await regionGroup();
    return g && g.holds.some((h) => h.session === b.id) ? g : null;
  });
  check(second.previous && second.previous.answer === "us-east" && second.previous.session_name === "a", `b's ask carries a's answer (${JSON.stringify(second.previous)})`);

  await pp.reload();
  await pp.waitForSelector("#empty-attention .attn-prev", { timeout: 15000 }).catch(() => {});
  const card = await pp.evaluate(() => {
    const prev = document.querySelector("#empty-attention .attn-prev");
    if (!prev) return null;
    const r = prev.getBoundingClientRect();
    const button = prev.querySelector("button");
    return { text: prev.textContent, right: r.right, button: button ? button.getBoundingClientRect().height : 0 };
  });
  check(card && /You answered this .* ago for a: us-east/.test(card.text), `phone: the card says the earlier answer (${card && card.text})`);
  check(card && card.right <= 391, `phone: the line fits the screen (${card && card.right})`);
  await pp.screenshot({ path: path.join(out, "phone-previous-answer.png") });
  const form = await pp.evaluate(() => {
    const f = document.querySelector("#empty-attention .attn-reply");
    return f ? [...f.children].map((c) => Math.round(c.getBoundingClientRect().right)) : [];
  });
  check(form.length === 2 && form.every((r) => r <= 391), `phone: reply and send fit one line (${form})`);
  await pp.locator("#empty-attention .attn-later").first().click();
  const asleep = await until("snoozed", async () => {
    const listed = await api("GET", "/api/holds");
    return (listed.snoozed || []).length === 1 && !listed.groups.length ? listed : null;
  }).catch(() => null);
  check(!!asleep && asleep.snoozed[0].session === b.id && asleep.snoozed[0].until > Date.now(), "Later snoozes b's ask on the hub");
  const line = await until("snoozed line", () => pp.evaluate(() => (document.querySelector("#empty-attention .attn-ask") ? "" : document.querySelector("#empty-attention .attn-snoozed")?.textContent || ""))).catch(() => "");
  check(/^1 snoozedWake$/.test(line), `phone: the card leaves, one snoozed line stays (${line})`);
  await pp.screenshot({ path: path.join(out, "phone-snoozed.png") });
  await pp.locator("#empty-attention .attn-snoozed button", { hasText: "Wake" }).click();
  const back = await until("woken", () => pp.evaluate(() => !!document.querySelector("#empty-attention .attn-prev"))).catch(() => false);
  check(back && !(await api("GET", "/api/holds")).snoozed.length, "Wake puts the card back");
  await pp.locator("#empty-attention .attn-prev button", { hasText: "Same answer" }).click();
  const given = await until("b answered", async () => (await api("GET", `/api/decisions?session=${b.id}`)).decisions.find((d) => d.answer === "us-east"), 20000).catch(() => null);
  check(!!given && given.by === "operator", `"Same answer" answers b with us-east, as the operator (${JSON.stringify(given)})`);

  const desk = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await desk.newPage();
  await until("b's answer pinned", async () => (await api("GET", `/api/sessions/${b.id}`)).answer, 20000);
  await page.goto(`${base}/login?token=${token}#session=${b.id}`);
  await page.waitForSelector(".pane .pane-answer:not([hidden])", { timeout: 15000 }).catch(() => {});
  const bar = await page.evaluate(() => {
    const a = document.querySelector(".pane .pane-answer:not([hidden])");
    return a ? { text: a.textContent, term: !!a.closest(".pane").querySelector(".pane-term .xterm") } : null;
  });
  check(bar && /Answer.*Deploying to us-east\./.test(bar.text) && bar.term, `desktop: the answer is pinned over the terminal (${JSON.stringify(bar)})`);
  await page.locator(".pane .pane-answer-toggle").click();
  const open = await page.evaluate(() => document.querySelector(".pane .pane-answer-text")?.textContent || "");
  check(open === "Deploying to us-east.\n\nIt takes ten minutes.", `desktop: opened, it shows the whole answer (${JSON.stringify(open)})`);
  await page.screenshot({ path: path.join(out, "desktop-pinned-answer.png") });
  await page.locator(".pane .pane-answer .icon").click();
  const gone = await page.evaluate(() => document.querySelector(".pane .pane-answer").hidden);
  check(gone, "desktop: dismissed, the strip goes");

  const q = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "q", prompt: "CHOOSE", cols: 100, rows: 30 });
  await until("q's ask", async () => ((await api("GET", "/api/holds")).groups || []).some((g) => g.holds.some((h) => h.session === q.id)));
  await page.goto(`${base}/#session=${q.id}`);
  await page.reload();
  await page.waitForSelector("#decide:not([hidden]) .attn-flow", { timeout: 15000 }).catch(() => {});
  const pane = await page.evaluate((id) => {
    const dock = document.querySelector("#decide");
    const row = document.querySelector(`#attention .attn-row[data-id="${id}"]`);
    return {
      open: !dock.hidden,
      step: dock.querySelector(".sp-pcount")?.textContent,
      theme: dock.querySelector(".attn-flow .attn-q-head b")?.textContent,
      picked: [...dock.querySelectorAll(".attn-choice input:checked")].map((i) => i.closest("label").querySelector(".sp-opt b").firstChild.textContent),
      side: row ? { cards: row.closest("li").querySelectorAll(".attn-flow").length, height: row.getBoundingClientRect().height } : null,
    };
  }, q.id);
  check(pane.open && pane.step === "Question 1 of 2" && pane.theme === "Score", `desktop: the asking session's pane opens on its first question (${JSON.stringify(pane)})`);
  check(pane.picked.join(",") === "equal weight", `desktop: the recommended option comes picked (${pane.picked})`);
  check(pane.side && pane.side.cards === 0 && pane.side.height < 60, `desktop: the sidebar keeps one line for it (${JSON.stringify(pane.side)})`);
  await page.screenshot({ path: path.join(out, "desktop-questions-pane.png") });
  await page.locator("#decide .attn-choice", { hasText: "per language" }).click();
  await page.locator("#decide .attn-step-next").click();
  const q2 = await page.evaluate(() => [...document.querySelectorAll("#decide .attn-choice input:checked")].map((i) => i.closest("label").querySelector(".sp-opt b").firstChild.textContent));
  check(q2.join(",") === "Readiness view", `desktop: Next shows question 2, its recommendation picked (${q2})`);
  await page.locator("#decide .attn-step-next").click();
  await page.locator("#decide .attn-note textarea").fill("Rust first");
  await page.locator("#decide .attn-send").click();
  const said = await until("q answered", async () => (await api("GET", `/api/decisions?session=${q.id}`)).decisions[0], 20000).catch(() => null);
  check(said && said.answer.startsWith("1. Score: per language"), `desktop: the stepper reply leads with the first pick (${JSON.stringify(said && said.answer)})`);
  check(said && said.recommendation === "1. equal weight; 2. Readiness view", `the hold records the recommended picks (${said && said.recommendation})`);
  await page.waitForFunction(() => document.querySelector("#decide").hidden, null, { timeout: 10000 }).catch(() => {});
  check(await page.evaluate(() => document.querySelector("#decide").hidden), "desktop: answered, the pane goes");

  fs.writeFileSync(path.join(repo, "cred.txt"), "An error occurred (ExpiredToken) when calling GetCallerIdentity\n");
  await api("POST", "/api/watches", { owner: b.id, check: "cat cred.txt", every: "1m", prompt: "Prod check moved." });
  await page.waitForSelector('#attention li[data-hold^="cred:"]', { timeout: 10000 }).catch(() => {});
  await page.locator("#attention .attn-open").click();
  await page.waitForSelector('#dlg-needs[open] li[data-hold^="cred:"]', { timeout: 5000 }).catch(() => {});
  const login = await page.evaluate(() => {
    const li = document.querySelector('#dlg-needs li[data-hold^="cred:"]');
    return li ? li.textContent : null;
  });
  check(login && /AWS ExpiredToken/.test(login) && /Logged in/.test(login), `desktop: a lapsed login is a Needs-you row (${login})`);
  await page.screenshot({ path: path.join(out, "desktop-login-lapsed.png") });
  fs.writeFileSync(path.join(repo, "cred.txt"), "account 1234\n");
  await page.locator('#dlg-needs li[data-hold^="cred:"] button', { hasText: "Logged in" }).click();
  await until("the login row clears", async () => page.evaluate(() => !document.querySelector('li[data-hold^="cred:"]')), 20000);
  check(true, "desktop: Logged in reruns the check and the row goes");
  await page.keyboard.press("Escape");

  await api("POST", "/api/claude-accounts", { name: "work", token: "sk-ant-oat01-" + "x".repeat(40) });
  await page.evaluate(() => openSessionDialog());
  await page.locator('#kind-picker input[value="claude"]').check({ force: true }).catch(() => {});
  await page.waitForSelector("#ao-account:not([hidden])", { timeout: 10000 }).catch(() => {});
  await page.selectOption("#agent-account", "work").catch(() => {});
  const note = await page.evaluate(() => {
    const n = document.querySelector("#agent-account-note");
    return n && !n.hidden ? n.textContent : null;
  });
  check(note && /claude\.ai connectors are not loaded/.test(note), `desktop: an account pick says it lacks the connectors (${note})`);
  await page.screenshot({ path: path.join(out, "desktop-account-note.png") });
  await page.keyboard.press("Escape");

  await api("POST", `/api/workspaces/${ws.id}/templates`, { name: "planner", kind: "claude", prompt: "go", model: "opus", permission_mode: "plan", worktree: true });
  await api("POST", `/api/workspaces/${ws.id}/templates`, { name: "sandboxed", kind: "codex", approval: "never", sandbox: "danger-full-access" });
  await page.waitForFunction((id) => (workspaceById(id).templates || []).length === 2, ws.id, { timeout: 10000 }).catch(() => {});
  await page.evaluate((id) => openSessionDialog(id), ws.id);
  const applied = async (name) => {
    await page.selectOption("#tpl-select", name);
    return page.evaluate(() => ({
      kind: selectedKind(),
      worktree: document.querySelector("#wt-on").checked,
      warned: !document.querySelector("#agent-warn").hidden,
      request: launcher.request(),
    }));
  };
  const planner = await applied("planner");
  check(planner.kind === "claude" && planner.worktree && planner.request.permission_mode === "plan" && planner.request.model === "opus", `desktop: a template sets its permissions and worktree (${JSON.stringify(planner)})`);
  const sandboxed = await applied("sandboxed");
  check(sandboxed.kind === "codex" && !sandboxed.worktree && sandboxed.warned && sandboxed.request.approval === "never" && sandboxed.request.sandbox === "danger-full-access" && !("permission_mode" in sandboxed.request), `desktop: a template of the other agent sets only its own options (${JSON.stringify(sandboxed)})`);
  await page.evaluate(() => [...document.querySelectorAll("#dlg-session option[value='danger-full-access']")].forEach((o) => o.remove()));
  await page.selectOption("#tpl-select", "planner");
  const outdated = await applied("sandboxed");
  const why = await page.evaluate(() => document.querySelector("#tpl-note").textContent);
  check(!("sandbox" in outdated.request) && outdated.request.approval === "never" && /sandbox danger-full-access is no longer offered for codex/.test(why), `desktop: a template says which of its options is gone (${JSON.stringify(outdated)})`);
  await page.keyboard.press("Escape");

  await page.evaluate((id) => localStorage.setItem(FwHubAccounts.key(id, "codex"), "night"), ws.id);
  let answerAccounts;
  const held = new Promise((resolve) => { answerAccounts = resolve; });
  await page.route("**/api/accounts", async (route) => { await held; await route.continue().catch(() => {}); });
  await page.reload();
  await page.waitForFunction((id) => typeof launcher !== "undefined" && workspaceById(id), ws.id, { timeout: 20000 });
  await page.evaluate((id) => openSessionDialog(id), ws.id);
  await page.locator('#kind-picker input[value="claude"]').check({ force: true });
  const quick = await page.waitForSelector("#ao-account:not([hidden])", { timeout: 5000 }).then(() => true, () => false);
  check(quick, "desktop: Claude's accounts show while another agent's login check hangs");
  await page.locator('#kind-picker input[value="codex"]').check({ force: true });
  const early = await page.evaluate(() => ({ picked: selectedKind(), login: document.querySelector("#ns-login").innerText, ...launcher.request() }));
  check(early.picked === "codex" && early.account === "night" && /night, checking its sign-in/.test(early.login), `desktop: a Codex start before its accounts load keeps the remembered one (${JSON.stringify(early)})`);
  answerAccounts();
  await page.unroute("**/api/accounts");
  await page.evaluate((id) => localStorage.removeItem(FwHubAccounts.key(id, "codex")), ws.id);
  await page.keyboard.press("Escape");

  const pauses = await page.evaluate(() => [null, "", "work", "codex:", "gemini:", "codex:work"].map(FwHubFmt.pauseLabel).join("|"));
  check(pauses === "all accounts|cli login|@work|codex cli login|gemini cli login|@codex:work", `desktop: a pause names its login as the CLI does (${pauses})`);

  const costs = await page.evaluate(() => {
    const spent = { total_tokens: 1000, cost_usd: 1.5, priced: true, tokens: { input: 1000 } };
    return launcher.rowChip({ usage: { ...spent, cost_estimated: true, models: [{ label: "gpt-5", ...spent }], last_turn: { model: "gpt-5", ...spent } } }).title;
  });
  check((costs.match(/~\$/g) || []).length === 3, `desktop: an estimated cost is marked on every line (${JSON.stringify(costs)})`);

  await api("PUT", `/api/sessions/${a.id}/start-policy`, { policy: "allowed" });
  const kid = (await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "a-kid", opened_by: a.id, cols: 100, rows: 30 }));
  await until("a-kid listed", async () => (await api("GET", "/api/workstreams")).workstreams.some((w) => w.members.some((m) => m.id === kid.id)));
  await page.locator('.rail-tool[data-action="fleet"]').click();
  await page.locator("#fl-views .rv-tab", { hasText: "Work" }).click();
  await page.waitForSelector("#fl-work .fl-wk", { timeout: 10000 }).catch(() => {});
  const board = await page.evaluate(() => [...document.querySelectorAll("#fl-work .fl-wk")].map((s) => ({
    lead: s.querySelector(".fl-lane-head span")?.textContent,
    headline: s.querySelector(".fl-wk-headline")?.textContent,
    cards: [...s.querySelectorAll(".fl-card .fl-name")].map((n) => n.textContent),
  })));
  const mine = board.find((w) => w.lead === "a");
  check(mine && mine.cards.join(",") === "a,a-kid" && /2 sessions: /.test(mine.headline), `desktop: Work shows a with a-kid under it (${JSON.stringify(board)})`);
  check(board.filter((w) => w.lead === "a" || w.lead === "b").length === 2, `desktop: two workstreams, a's and b's (${board.length})`);
  await page.screenshot({ path: path.join(out, "desktop-work.png") });
  await page.locator("#fl-work .fl-card", { hasText: "a-kid" }).click();
  await until("Work opens the session", async () => page.evaluate((id) => location.hash.includes(id), kid.id), 10000);
  check(true, "desktop: a card opens its session");

  const mapRepo = path.join(tmp, "map-repo");
  const files = {
    "Cargo.toml": '[package]\nname = "tool"\n',
    "src/main.rs": "mod a;\nmod b;\nuse crate::{\n    a::run,\n    b::B,\n};\nfn main() {}\n",
    "src/a.rs": "use super::b::B;\npub fn run() {}\n",
    "src/b.rs": "use crate::a::run;\npub struct B;\n",
  };
  for (const [f, text] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(mapRepo, f)), { recursive: true });
    fs.writeFileSync(path.join(mapRepo, f), text);
  }
  const git = (...args) => new Promise((resolve, reject) => {
    const p = spawn("git", ["-C", mapRepo, "-c", "user.name=e2e", "-c", "user.email=e2e@localhost", ...args], { stdio: "ignore" });
    p.on("exit", (code) => (code === 0 ? resolve() : reject(new Error(`git ${args[0]}: ${code}`))));
  });
  await git("init", "-q", "-b", "main");
  await git("add", ".");
  await git("commit", "-q", "-m", "feat: the tool");
  const mapWs = await api("POST", "/api/workspaces", { name: "map", folders: [mapRepo] });
  await page.locator('.rail-tool[data-action="fleet"]').click();
  await page.locator("#fl-views .rv-tab", { hasText: "Map" }).click();
  await until("the new workspace offered", async () => page.locator(`#fl-map .fl-map-ws option[value="${mapWs.id}"]`).count());
  await page.locator("#fl-map .fl-map-ws").selectOption(mapWs.id);
  await page.waitForSelector("#fl-map .fl-map-grid", { timeout: 15000 }).catch(() => {});
  const map = await page.evaluate(() => ({
    names: [...document.querySelectorAll("#fl-map .fl-map-name")].map((n) => n.textContent),
    notes: [...document.querySelectorAll("#fl-map .fl-map-note")].map((n) => n.textContent),
  }));
  check(["(root)", "a", "b"].every((n) => map.names.includes(n)), `desktop: Map lists the repo's modules (${JSON.stringify(map.names)})`);
  check(map.notes.some((n) => /Import cycle: \(root\)\/a <-> \(root\)\/b/.test(n)), `desktop: Map notes the a <-> b cycle (${JSON.stringify(map.notes)})`);
  await page.screenshot({ path: path.join(out, "desktop-map.png") });
  await api("POST", "/api/sessions", { workspace_id: mapWs.id, kind: "claude", name: "spender", prompt: "SPEND", cols: 100, rows: 30 });
  await until("spend recorded", async () => (await api("GET", `/api/velocity?workspace=${mapWs.id}&folder=0&days=30`)).spend?.total_usd >= 1, 20000).catch(() => {});
  await page.locator("#fl-views .rv-tab", { hasText: "Velocity" }).click();
  await page.waitForSelector("#fl-velocity .fl-ins-table", { timeout: 15000 }).catch(() => {});
  const velocity = await page.evaluate(() => ({
    heads: [...document.querySelectorAll("#fl-velocity .fl-lane-head")].map((h) => h.textContent),
    shipping: [...document.querySelectorAll("#fl-velocity .fl-ins-table")][0]?.querySelector("tbody tr")?.textContent,
    pressed: document.querySelector('#fl-velocity .fl-chip[aria-pressed="true"]')?.textContent,
    rules: document.querySelector("#fl-velocity svg[aria-label^='Enforced rules'] path")?.getAttribute("d"),
    tables: Object.fromEntries([...document.querySelectorAll("#fl-velocity section.fl-ins")].map((s) => [s.querySelector(".fl-lane-head").textContent, [...s.querySelectorAll("tbody tr")].map((tr) => [...tr.children].map((td) => td.textContent))])),
    weekHead: [...document.querySelectorAll("#fl-velocity section.fl-ins")].find((s) => s.querySelector(".fl-lane-head").textContent === "By week")?.querySelector("thead")?.textContent,
    chips: [...document.querySelectorAll("#fl-velocity .fl-ins-table .chip")].map((c) => `${c.className}:${c.textContent}`),
    stray: [...document.querySelector("#fl-velocity").childNodes].filter((n) => n.nodeType === 3).map((n) => n.textContent),
  }));
  check(!velocity.stray.length, `desktop: Velocity leaves no stray text where a section is empty (${JSON.stringify(velocity.stray)})`);
  const score = velocity.tables.Scorecard || [];
  check(JSON.stringify(velocity.tables.Verifying?.[0]?.slice(0, 3)) === JSON.stringify(["50%", "$0.50", "$1.00"]) && /verifying/.test(velocity.weekHead || ""), `desktop: Velocity shows the verifying spend share, per week too (${JSON.stringify(velocity.tables.Verifying)} ${velocity.weekHead})`);
  check(score.map((r) => r[0]).join("|") === "landings|escaped fixes|gate median (min)|wait median (s)|review pass (%)|cost/landing ($)" && score[0][1] === "1" && score[0][2] === "0" && score[2][1] === "-" && score[5][1] === "1 n=1", `desktop: Velocity scores the last 7 days against the 7 before, with sample sizes (${JSON.stringify(score)})`);
  check(JSON.stringify(velocity.chips) === "[]", `desktop: the scorecard gives no verdict on one landing (${JSON.stringify(velocity.chips)})`);
  check(velocity.heads.includes("Enforced rules") && /^M0 [\d.]+ H31$/.test(velocity.rules || ""), `desktop: Velocity draws the enforced-rule staircase (${JSON.stringify(velocity)})`);
  check(velocity.heads.includes("Shipping") && velocity.heads.includes("By week") && velocity.shipping === "1100" && velocity.pressed === "30 days", `desktop: Velocity counts the feat landing over 30 days (${JSON.stringify(velocity)})`);
  await page.screenshot({ path: path.join(out, "desktop-velocity.png") });
  await page.keyboard.press("Escape");

  await api("POST", "/api/loops", {
    name: "research", goal: "Find three tools worth copying.", workspace_id: mapWs.id,
    checks: [
      { id: "D-1", command: "test -f found.md" },
      { id: "D-2", command: "grep -q three found.md", held_out: true },
      { id: "F-1", kind: "form", command: "true" },
    ],
  });
  await page.locator('.rail-tool[data-action="loops"]').click();
  await page.locator("#dlg-loops .lp-row", { hasText: "research" }).click();
  await page.waitForSelector("#dlg-loops .lp-track", { timeout: 10000 }).catch(() => {});
  const drawn = await page.evaluate(() => ({
    hero: document.querySelector("#dlg-loops .lp-hero")?.textContent,
    cells: document.querySelectorAll("#dlg-loops .lp-cell").length,
    held: [...document.querySelectorAll("#dlg-loops .lp-sub")].some((p) => /1 held-out check you can see/.test(p.textContent)),
    start: [...document.querySelectorAll("#dlg-loops .lp-actions button")].map((b) => b.textContent),
  }));
  check(drawn.hero === "0 of 2" && drawn.cells === 12 && drawn.held, `desktop: the loop drawer shows deliverables, the 12-cell track, held-out count (${JSON.stringify(drawn)})`);
  check(drawn.start.includes("Start") && drawn.start.includes("Stop"), `desktop: a draft loop offers Start and Stop (${drawn.start})`);
  await page.screenshot({ path: path.join(out, "desktop-loop.png") });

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
fs.rmSync(state, { recursive: true, force: true });
