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
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-dialog-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}

const QUESTIONS = [
  { question: "Which drink should the office order?", options: ["Tea", "Coffee"], is_multi_select: false },
  { question: "Which snacks?", options: ["Nuts", "Cake", "Fruit"], is_multi_select: true },
];

const bin = path.join(tmp, "bin");
const said = path.join(tmp, "said");
fs.mkdirSync(bin);
fs.mkdirSync(said);
fs.writeFileSync(
  path.join(bin, "agy"),
  `#!${process.execPath}
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const questions = ${JSON.stringify(QUESTIONS)};
const id = require("node:crypto").randomUUID();
const report = (event, extra) => spawnSync(process.env.FW_BIN, ["hub", "report", "--source", "gemini", "--event", event, "--stdin"], {
  input: JSON.stringify({ conversationId: id, rootConversationId: id, modelName: "gemini-4-hydrogen-low", ...extra }),
});
const rule = "\\u2500".repeat(40);
const answers = questions.map(() => ({ ticks: new Set(), text: null }));
let at = 0;
let writing = null;
const show = (rows) => process.stdout.write("\\x1b[2J\\x1b[H" + rows.join("\\r\\n"));
const draw = () => {
  if (at >= questions.length) return show([rule, "> ", rule, "Gemini Hydrogen (Low)"]);
  const q = questions[at];
  const tick = (o) => (q.is_multi_select ? "[" + (answers[at].ticks.has(o) ? "x" : " ") + "] " : "");
  const rows = q.options.map((label, o) => (o === 0 && writing === null ? "> " : "  ") + (o + 1) + ". " + tick(o) + label);
  rows.push((writing === null ? "  " : "> ") + (q.options.length + 1) + ". Write-in...");
  const foot = writing === null ? ["  \\u2191/\\u2193 Navigate \\u00b7 enter Select \\u00b7 esc Skip"] : ["  Your answer:", "  " + writing, "", "  enter Submit \\u00b7 esc Back"];
  show(["Question", rule, "", "Question " + (at + 1) + "/" + questions.length + ": " + q.question, "", ...rows, "", ...foot]);
};
const next = () => {
  at += 1;
  writing = null;
  draw();
  if (at < questions.length) return;
  fs.writeFileSync(process.env.SAID + "/" + process.env.FLYWHEEL_HUB_SESSION, JSON.stringify(answers.map((a, i) => [...[...a.ticks].sort().map((o) => questions[i].options[o]), ...(a.text ? [a.text] : [])])));
  report("PostToolUse", { toolCall: call, result: "answered" });
  report("Stop", {});
};
const key = (k) => {
  const q = questions[at];
  if (!q) return;
  if (writing !== null) {
    if (k === "\\r") { answers[at].text = writing; next(); return; }
    writing += k.replace(/\\x1b\\[20[01]~/g, "");
    return draw();
  }
  const n = Number(k) - 1;
  if (k === "\\r" && q.is_multi_select) next();
  else if (n === q.options.length) { writing = ""; draw(); }
  else if (n >= 0 && n < q.options.length) {
    const t = answers[at].ticks;
    if (t.has(n)) t.delete(n); else t.add(n);
    if (q.is_multi_select) draw(); else next();
  }
};
process.stdin.setRawMode(true);
process.stdin.on("data", (d) => key(d.toString()));
process.stdout.write("\\x1b[?2004h");
const call = { id: "q1", name: "ask_question", args: { questions } };
report("SessionStart", {});
report("PreInvocation", { invocationNum: 0, lastUserInput: "ask me" });
draw();
report("PreToolUse", { toolCall: call });
`,
  { mode: 0o755 },
);

const repo = path.join(tmp, "repo");
fs.mkdirSync(path.join(repo, ".git"), { recursive: true });
const state = path.join(tmp, "state");
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", process.env.PORT || "0", "--no-flywheel"], {
  env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, HOME: tmp, SHELL: "/bin/sh", FW_BIN: fw, SAID: said },
  stdio: ["ignore", "ignore", "inherit"],
});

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
  const ws = await api("POST", "/api/workspaces", { name: "e2e", folders: [repo] });
  const asking = async (name) => {
    const s = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "gemini", name, prompt: "ask me", cols: 100, rows: 30 });
    await until(`${name} asks`, async () => (await api("GET", `/api/sessions/${s.id}`)).agent?.status === "blocked", 20000);
    return s;
  };
  const answered = (id) => until("the agent has the answers", () => {
    try {
      return JSON.parse(fs.readFileSync(path.join(said, id), "utf8"));
    } catch {
      return null;
    }
  }, 15000).catch(() => null);

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);

  for (const [device, options] of [
    ["desktop", { viewport: { width: 1440, height: 900 } }],
    ["phone", { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true }],
  ]) {
    const session = await asking(`asker-${device}`);
    const context = await browser.newContext(options);
    const page = await context.newPage();
    const sent = [];
    page.on("request", (r) => {
      if (r.method() === "POST" && /\/(answer|broadcast)$/.test(r.url())) sent.push(new URL(r.url()).pathname);
    });
    await page.goto(`${base}/login?token=${token}`);
    await page.waitForURL(`${base}/`);
    const row = page.locator(`#empty-attention li:has(.attn-row[data-id="${session.id}"])`);
    await row.locator(".attn-flow").waitFor({ timeout: 20000 });
    const text = await row.locator(".attn-question").textContent();
    check(/Gemini asks 2 questions/.test(text), `${device}: the card shows Gemini's own question (${text})`);
    await page.screenshot({ path: path.join(out, `${device}-dialog-card.png`) });
    await row.locator(".attn-choice", { hasText: "Coffee" }).click();
    if (/Question 1/.test(await row.locator(".sp-pcount").textContent())) await row.locator(".attn-step-next").click();
    await row.locator(".attn-choice", { hasText: "Nuts" }).click();
    await row.locator(".attn-choice", { hasText: "Fruit" }).click();
    await row.locator(".sp-owntext").fill("none of those");
    await row.locator(".attn-step-next").click();
    await page.screenshot({ path: path.join(out, `${device}-dialog-review.png`) });
    await row.locator(".attn-send").click();
    const got = await answered(session.id);
    check(JSON.stringify(got) === JSON.stringify([["Coffee"], ["Nuts", "Fruit", "none of those"]]), `${device}: the agent's dialog gets each answer (${JSON.stringify(got)})`);
    check(sent.length === 1 && sent[0] === `/api/sessions/${session.id}/answer`, `${device}: one answer, no message sent (${JSON.stringify(sent)})`);
    await row.locator(".attn-flow").waitFor({ state: "detached", timeout: 10000 }).catch(() => {});
    check(await row.locator(".attn-flow").count() === 0, `${device}: the card leaves once it is answered`);
    await page.screenshot({ path: path.join(out, `${device}-dialog-answered.png`) });
    await context.close();
  }
} catch (error) {
  check(false, `suite error: ${error.stack}`);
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
