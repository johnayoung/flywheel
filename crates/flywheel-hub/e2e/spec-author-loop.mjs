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
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", "0", "--no-flywheel"], {
  env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", CLAUDE_CONFIG_DIR: claudeConfig, FW_BIN: fw, LAUNCHES: launches },
  stdio: ["ignore", "ignore", "inherit"],
});

const FOUND = "there is no such module";
const part = (name, criteria) => ({ name, what: `build ${name}`, criteria, interfaces: { provides: [`${name} api`], uses: [] } });
const draft = {
  name: "Staged",
  size: "M",
  outcome: "it is staged",
  scope_in: ["a"],
  scope_out: ["b"],
  criteria: [
    { id: "C1", text: "one", visibility: "visible", check: { kind: "command", how: "cargo test one" } },
    { id: "C2", text: "two", visibility: "held-out", check: { kind: "command", how: "cargo test two" } },
  ],
  decisions: [{ text: "d", source: "operator, q1" }],
  milestones: [{ name: "M1 First", what: "first", parts: [part("Alpha", ["C1"]), part("Beta", ["C2"])] }],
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
    return { args, env, headers: mcp.mcpServers.flywheel.headers };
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
  const waitReview = (id, version, wanted) =>
    until(`review v${version} of ${id} is ${wanted}`, async () => {
      const view = await api("GET", `/api/specs/${id}`);
      return (view.draft_reviews || []).some((r) => r.version === version && r.state === wanted);
    }, 60000);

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
    const reviewer = await launch();
    await waitReview(id, 1, "reviewing");
    return { id, session: started.session, author, reviewer };
  };

  const first = await writtenSpec("revisable");
  let reviewer = first.reviewer;
  for (const version of [1, 2]) {
    await tool(reviewer, "spec_review", { verdict: "findings", findings: [{ kind: "wrong_fact", criterion: "C1", text: FOUND, evidence: "ran it" }] });
    await waitReview(first.id, version, "done");
    await tool(first.author, "spec_draft", { draft });
    reviewer = await launch();
    await waitReview(first.id, version + 1, "reviewing");
  }
  await api("DELETE", `/api/sessions/${first.session}?force=true`);
  await tool(reviewer, "spec_review", { verdict: "findings", findings: [{ kind: "wrong_fact", criterion: "C1", text: FOUND, evidence: "ran it" }] });
  await waitReview(first.id, 3, "done");

  const second = await writtenSpec("withdrawable");
  await tool(second.reviewer, "spec_review", { verdict: "no_findings" });
  await waitReview(second.id, 1, "done");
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
  check(labels.join(",") === "Revise,Withdraw", `a ready spec with no author offers Revise and Withdraw (${labels})`);
  await page.screenshot({ path: path.join(out, "revise-withdraw.png") });

  await trouble.locator("[data-sp-resume]").click();
  const reviser = await launch().catch(() => null);
  check(!!reviser && reviser.args.includes(FOUND) && reviser.args.includes("build revisable"), "Revise starts a session whose first prompt carries the review's findings");
  const revised = await api("GET", `/api/specs/${first.id}`);
  check(revised.spec.session_id && revised.spec.session_id !== first.session, "the new session is bound to the spec");

  await page.locator(`[data-sp-pick="${second.id}"]`).click();
  const drop = page.locator(".sp-trouble [data-sp-withdraw]");
  await drop.waitFor({ timeout: 15000 }).catch(() => {});
  await drop.click();
  await page.locator("#confirm-ok").click();
  await until("the second spec is withdrawn", async () => (await api("GET", `/api/specs/${second.id}`)).spec.state === "withdrawn", 30000).catch(() => {});
  const gone = await api("GET", `/api/specs/${second.id}`);
  check(gone.spec.state === "withdrawn", "Withdraw withdraws the spec");
  const shown = await page.waitForFunction(
    (id) => !!document.querySelector(`[data-sp-pick="${id}"]`)?.closest("ul")?.previousElementSibling?.textContent?.includes("Withdrawn"),
    second.id,
    { timeout: 15000 },
  ).then(() => true, () => false);
  check(shown, "the card shows the spec under Withdrawn");
  await page.screenshot({ path: path.join(out, "withdrawn.png") });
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
