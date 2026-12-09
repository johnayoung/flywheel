import { execFileSync, spawn } from "node:child_process";
import { createRequire } from "node:module";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { guardPages } from "./lib/guard.mjs";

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
fs.writeFileSync(path.join(bin, "claude"), `#!/bin/sh\nenv > '${envDump}'\necho 'fake claude'\nprintf '> '\nexec cat >/dev/null\n`, { mode: 0o755 });
const repo = path.join(tmp, "repo");
fs.mkdirSync(repo);
execFileSync("git", ["-C", repo, "init", "-q", "-b", "main"]);
const state = path.join(tmp, "state");
const port = process.env.PORT ? Number(process.env.PORT) : await freePort();
const base = `http://127.0.0.1:${port}`;
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", String(port), "--no-flywheel"], {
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

  fs.mkdirSync(path.join(dir, "notes"), { recursive: true });
  fs.writeFileSync(path.join(dir, "review-abc.md"), "# Review of abc\nREADY\n");
  await sleep(20);
  fs.writeFileSync(path.join(dir, "notes", "log.txt"), "step 1 done\n");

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
  guardPages(browser, check);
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

  await page.locator("#inspector .insp-artifact", { hasText: "review-abc.md" }).click();
  await page.waitForFunction(() => /Review of abc/.test(document.body.innerText), null, { timeout: 10000 })
    .then(() => check(true, "an artifact opens in the file viewer"))
    .catch(() => check(false, "an artifact opens in the file viewer"));
  await page.screenshot({ path: path.join(out, "artifact-viewer.png") });

  const text = await (await desk.request.get(base + history)).text();
  const v2 = text.indexOf("Decided: v2"), v1 = text.indexOf("Decided: v1");
  check(v2 >= 0 && v1 > v2 && /by lead ---/.test(text), `the history holds every save, newest first (${JSON.stringify(text.slice(0, 160))})`);

  const scratch = env.FLYWHEEL_SCRATCH;
  check(scratch === path.join(dir, "scratch") && fs.statSync(scratch).isDirectory(), `the agent has a scratch dir inside its artifacts (${scratch})`);
  fs.mkdirSync(path.join(scratch, "db"), { recursive: true });
  fs.writeFileSync(path.join(scratch, "db", "part.bin"), Buffer.alloc(300000));
  const dirs = await api("GET", "/api/artifacts");
  const row = dirs.dirs.find((d) => d.id === lead.id);
  check(row && row.held === "live" && row.name === "lead" && row.scratch_bytes >= 300000, `the artifacts list measures its scratch (${JSON.stringify(row)})`);
  await page.keyboard.press("Escape");
  await page.evaluate((id) => inspector.toggle(id), lead.id);
  await page.waitForFunction(() => /scratch 29\d\.\d KiB/.test(document.querySelector("#inspector [data-wk=artifacts]")?.textContent || ""), null, { timeout: 15000 })
    .then(() => check(true, "the inspector shows the dir's size and its scratch share"))
    .catch(async () => check(false, `the inspector shows the dir's size and its scratch share (${await page.locator("#inspector").textContent()})`));
  await page.screenshot({ path: path.join(out, "inspector-size.png") });
  await page.evaluate(() => inspector.close && inspector.close());
  await page.evaluate(() => fleet.open());
  const opener = page.locator("#fl-budget .fl-art-open");
  await opener.waitFor({ timeout: 15000 })
    .then(() => check(true, "the fleet header shows the artifacts total"))
    .catch(async () => check(false, `the fleet header shows the artifacts total (${await page.locator("#fl-budget").textContent()})`));
  const orphanId = "b71c2e32b71c2e32b71c2e32b71c2e32";
  const orphan = path.join(path.dirname(dir), orphanId);
  fs.mkdirSync(path.join(orphan, "tape", "day1"), { recursive: true });
  fs.writeFileSync(path.join(orphan, "tape", "day1", "a.bin"), Buffer.alloc(200000));
  fs.writeFileSync(path.join(orphan, "RESULT-1.txt"), "READY\n");
  await opener.click();
  const artRow = page.locator("#art-list li", { hasText: "lead" });
  await artRow.waitFor({ timeout: 10000 });
  check(await artRow.locator("button", { hasText: /^Delete$/ }).count() === 0, "a live session's dir offers no full delete");
  await page.screenshot({ path: path.join(out, "artifacts-dialog.png") });
  await artRow.locator("button", { hasText: "Delete scratch" }).click();
  await page.locator("#confirm-ok").click();
  const emptied = () => fs.existsSync(scratch) && fs.readdirSync(scratch).length === 0;
  for (let i = 0; !emptied() && i < 100; i++) await sleep(100);
  check(emptied() && fs.existsSync(path.join(dir, "review-abc.md")), "Delete scratch empties only the scratch");
  await page.waitForFunction(() => !/Delete scratch/.test(document.querySelector("#art-list")?.textContent || ""), null, { timeout: 10000 })
    .then(() => check(true, "the list redraws without the scratch"))
    .catch(async () => check(false, `the list redraws without the scratch (${await page.locator("#art-list").textContent()})`));

  const orphanRow = page.locator("#art-list > li", { hasText: "b71c2e32" });
  await orphanRow.locator("button", { hasText: "Contents" }).click();
  const tapeRow = orphanRow.locator(".art-entry", { hasText: "tape/" });
  await tapeRow.waitFor({ timeout: 10000 })
    .then(() => check(true, "Contents lists an ended dir's entries"))
    .catch(async () => check(false, `Contents lists an ended dir's entries (${await orphanRow.textContent()})`));
  check(await orphanRow.locator(".art-entry", { hasText: "RESULT-1.txt" }).count() === 1, "its paperwork is listed beside the data");
  await page.screenshot({ path: path.join(out, "artifacts-contents.png") });
  await tapeRow.locator("button", { hasText: "Delete" }).click();
  await page.locator("#confirm-ok").click();
  for (let i = 0; fs.existsSync(path.join(orphan, "tape")) && i < 100; i++) await sleep(100);
  check(!fs.existsSync(path.join(orphan, "tape")) && fs.existsSync(path.join(orphan, "RESULT-1.txt")), "Delete on an entry removes only it");
  await page.waitForFunction(() => {
    const row = [...document.querySelectorAll("#art-list > li")].find((li) => /b71c2e32/.test(li.textContent));
    return row && !/tape\//.test(row.textContent) && /RESULT-1\.txt/.test(row.textContent);
  }, null, { timeout: 10000 })
    .then(() => check(true, "the contents redraw without it, still open"))
    .catch(async () => check(false, `the contents redraw without it, still open (${await page.locator("#art-list").textContent()})`));
  await page.screenshot({ path: path.join(out, "artifacts-contents-after.png") });
} catch (err) {
  failures.push(String(err && err.stack || err));
  console.log(`FAIL ${err && err.stack || err}`);
} finally {
  if (browser) await browser.close();
  hub.kill("SIGTERM");
}
console.log(failures.length ? `\n${failures.length} failed; shots in ${out}` : `\nall passed; shots in ${out}`);
process.exit(failures.length ? 1 : 0);
