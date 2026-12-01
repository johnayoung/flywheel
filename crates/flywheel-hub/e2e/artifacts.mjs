// End-to-end check of a session's artifacts and saved state in the
// inspector: an agent's files in its artifacts dir (outside the repo) are
// listed newest first and open in the file viewer; its saved state shows
// with a history tab holding every save.
// Opt-in, like layout.mjs:
//
//   node crates/flywheel-hub/e2e/artifacts.mjs [OUT_DIR]
//
// Env: FW (default target/debug/fw), PLAYWRIGHT, CHROMIUM, PORT (as
// layout.mjs). Runs a hub on a temp state dir with a fake `claude` first
// on PATH; never touches the default state dir or port 7420.
import { execFileSync, spawn } from "node:child_process";
import { createRequire } from "node:module";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT || "playwright");

const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../../..");
const fw = process.env.FW || path.join(root, "target/debug/fw");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-artifacts-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
    server.on("error", reject);
  });
}

const bin = path.join(tmp, "bin");
fs.mkdirSync(bin);
const claudeConfig = path.join(tmp, "claude-config");
fs.mkdirSync(claudeConfig);
const envDump = path.join(tmp, "claude.env");
// A fake agent that leaves its environment where the script reads it.
fs.writeFileSync(path.join(bin, "claude"), `#!/bin/sh\nenv > '${envDump}'\necho 'fake claude'\nprintf '> '\nexec cat >/dev/null\n`, { mode: 0o755 });
const repo = path.join(tmp, "repo");
fs.mkdirSync(repo);
execFileSync("git", ["-C", repo, "init", "-q", "-b", "main"]);
const state = path.join(tmp, "state");
const port = process.env.PORT ? Number(process.env.PORT) : await freePort();
const base = `http://127.0.0.1:${port}`;
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", String(port), "--no-flywheel"], {
  // HOME: an empty one, so the login shell's PATH (put first by `fw hub
  // serve`) cannot find a real `claude` ahead of the fake.
  env: { ...process.env, HOME: tmp, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", CLAUDE_CONFIG_DIR: claudeConfig, FW_BIN: fw },
  stdio: ["ignore", "ignore", "inherit"],
});

let browser;
try {
  for (let i = 0; !fs.existsSync(path.join(state, "server.json")); i++) {
    if (i > 300) throw new Error("hub did not start");
    await sleep(100);
  }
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
  const lead = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "lead", cols: 100, rows: 30 });
  for (let i = 0; !fs.existsSync(envDump) || !/FLYWHEEL_HUB_REPORT_SECRET=/.test(fs.readFileSync(envDump, "utf8")); i++) {
    if (i > 300) {
      const view = await api("GET", `/api/sessions/${lead.id}/screen`).catch((e) => String(e));
      const info = await api("GET", `/api/sessions/${lead.id}`);
      throw new Error(`the fake agent never started: ${JSON.stringify(view).slice(0, 400)} ${JSON.stringify({ state: info.state, command: info.command, agent: info.agent })}`);
    }
    await sleep(100);
  }
  const env = Object.fromEntries(fs.readFileSync(envDump, "utf8").split("\n").filter((l) => l.includes("=")).map((l) => [l.slice(0, l.indexOf("=")), l.slice(l.indexOf("=") + 1)]));
  const dir = env.FLYWHEEL_ARTIFACTS;
  check(dir && dir.startsWith(state) && !dir.startsWith(repo), `the agent has an artifacts dir outside the repo (${dir})`);

  // Its files: a review, then a newer note.
  fs.mkdirSync(path.join(dir, "notes"), { recursive: true });
  fs.writeFileSync(path.join(dir, "review-abc.md"), "# Review of abc\nREADY\n");
  await sleep(20);
  fs.writeFileSync(path.join(dir, "notes", "log.txt"), "step 1 done\n");

  // Two saves, as its agent makes them.
  const mcp = async (args) => {
    const response = await fetch(`${base}/api/telemetry/mcp`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "application/json, text/event-stream",
        "x-flywheel-session": env.FLYWHEEL_HUB_SESSION,
        "x-flywheel-secret": env.FLYWHEEL_HUB_REPORT_SECRET,
      },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "save_state", arguments: args } }),
    });
    return response.json();
  };
  await mcp({ text: "Decided: v1 schema.\nNext: migrate." });
  await mcp({ text: "Decided: v2 schema (v1 lost rows).\nNext: land." });

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  const desk = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await desk.newPage();
  await page.goto(`${base}/login?token=${token}`);
  await page.waitForURL(`${base}/`);
  await page.waitForFunction((id) => typeof inspector === "object" && state.sessions.some((s) => s.id === id && s.work_state), lead.id, { timeout: 15000 });

  await page.evaluate((id) => inspector.toggle(id), lead.id);
  await page.waitForFunction(() => /2 files/.test(document.querySelector("#inspector [data-wk=artifacts]")?.textContent || ""), null, { timeout: 15000 })
    .then(() => check(true, "the inspector lists its artifacts"))
    .catch(async () => check(false, `the inspector lists its artifacts (${await page.locator("#inspector").textContent()})`));
  const names = await page.locator("#inspector .insp-artifact").allTextContents();
  check(names.join(",") === "notes/log.txt,review-abc.md", `newest first (${names})`);
  const stateRow = await page.locator("#inspector [data-wk=state]").textContent();
  check(/by lead/.test(stateRow) && /Decided: v2 schema/.test(stateRow) && !/v1 schema/.test(stateRow), `the state row shows the newest save (${stateRow})`);
  const history = await page.locator("#inspector [data-wk=state] a").getAttribute("href");
  await page.screenshot({ path: path.join(out, "inspector-artifacts.png") });

  // A name opens the file viewer on it.
  await page.locator("#inspector .insp-artifact", { hasText: "review-abc.md" }).click();
  await page.waitForFunction(() => /Review of abc/.test(document.body.innerText), null, { timeout: 10000 })
    .then(() => check(true, "an artifact opens in the file viewer"))
    .catch(() => check(false, "an artifact opens in the file viewer"));
  await page.screenshot({ path: path.join(out, "artifact-viewer.png") });

  // The history tab: both saves, newest first.
  const text = await (await desk.request.get(base + history)).text();
  const v2 = text.indexOf("Decided: v2"), v1 = text.indexOf("Decided: v1");
  check(v2 >= 0 && v1 > v2 && /by lead ---/.test(text), `the history holds every save, newest first (${JSON.stringify(text.slice(0, 160))})`);
} catch (err) {
  failures.push(String(err && err.stack || err));
  console.log(`FAIL ${err && err.stack || err}`);
} finally {
  if (browser) await browser.close();
  hub.kill("SIGTERM");
}
console.log(failures.length ? `\n${failures.length} failed; shots in ${out}` : `\nall passed; shots in ${out}`);
process.exit(failures.length ? 1 : 0);
