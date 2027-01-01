import { spawn } from "node:child_process";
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
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-needs-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}

const HEADLINE =
  "For the v2.4 CLI release plan, please answer three things in one reply: which version bump, which storage engine for the release index, and which region the download mirror should live in, so I can write the plan without guessing at any of it.";
const CONTEXT = [
  "The release removes **one deprecated flag**, so under semver this is a breaking change.",
  "",
  "What each answer changes:",
  "- `2.4.0` keeps the minor line; users read it as safe.",
  "- `3.0.0` signals the break; the changelog gets a *migration* section.",
  "  - nested: the docs site needs a new version switcher.",
  "",
  "1. Storage decides the index format.",
  "2. Region decides latency for most users.",
  "",
  "```",
  "fw release plan --dry-run",
  "  bump: ?",
  "```",
  "",
  "See [the semver spec](https://semver.org) for the rule. <b>not bold</b>",
  "",
  ...Array.from({ length: 12 }, (_, i) => `Filler line ${i + 1} that makes the context long enough to fold at the end.`),
  "THE-LAST-LINE",
].join("\n");

const asks = {
  GATE: {
    kind: "decide",
    hold: "awaiting_approval",
    text: "Approve the nightly prune?",
    options: ["Approve", "Reject"],
    recommendation: "Approve: the disk is at 91%.",
    context: "The prune deletes build caches older than 30 days; the disk is at 91% and fills by Thursday without it.",
  },
  TWINA: { kind: "answer", text: "Rotate the staging key tonight?", context: "It expires tomorrow." },
  TWINB: { kind: "answer", text: "Rotate the staging key tonight?", context: "It expires tomorrow." },
  CHAT: { kind: "answer", text: "How should we roll this out?", context: "…excerpt from old notes" },
  STEP: {
    kind: "answer",
    text: HEADLINE,
    context: CONTEXT,
    questions: [
      { theme: "Bump", text: "Which version bump?", why: "Removing a flag breaks scripts.", options: [{ label: "2.4.0", detail: "minor" }, { label: "3.0.0", detail: "major" }], recommended: 1 },
      { theme: "Storage", text: "Which storage engine for the index?", options: [{ label: "SQLite" }, { label: "Postgres" }, { label: "Flat files" }], recommended: 0 },
      { text: "Where does the mirror live?", options: [{ label: "eu-west" }, { label: "us-east" }], recommended: 0 },
    ],
  },
  TYPED: {
    kind: "answer",
    text: "Four facts for the on-call config.",
    context: "I will not guess any of these.",
    questions: [
      { theme: "Email", text: "Which email gets non-urgent alerts?", type: "text", format: "email", placeholder: "you@example.com" },
      { theme: "Targets", text: "Which targets ship?", type: "multi", options: [{ label: "linux musl" }, { label: "linux gnu" }, { label: "macOS aarch64" }, { label: "windows x86_64" }], recommended: [0, 2] },
      { theme: "Quiet hours", text: "Keep quiet hours at night?", type: "confirm", recommended: "yes" },
      { theme: "sw_vers output", text: "Paste what this prints.", type: "output", command: "sw_vers" },
      { theme: "Pages per hour", text: "How many pages an hour at most?", type: "text", format: "number" },
    ],
  },
  ONE: {
    kind: "answer",
    text: "One pick before I start.",
    questions: [{ theme: "Shell", text: "Which shell do you use?", options: [{ label: "bash" }, { label: "fish" }, { label: "zsh" }], recommended: 1 }],
  },
  PASTE: {
    kind: "run",
    text: "Run this on your Mac and paste the output.",
    command: "sw_vers",
    context: "I need the exact macOS version.",
  },
  SPEND: {
    kind: "decide",
    hold: "awaiting_approval",
    text: "Approve about $9.30 of API spend for the backfill?",
    options: ["Approve up to $10", "Reject"],
    recommendation: "Approve up to $10: the dashboard stays empty otherwise.",
    context: "The backfill reads 31 days of events at about $0.30 a day; rejecting it leaves the dashboard empty.",
  },
  DECIDE: {
    kind: "decide",
    text: "Keep the build cache?",
    options: ["Keep the cache", "Drop it"],
    recommendation: "Keeping it saves two minutes a build.",
    context: "The cache saves two minutes per build but has held stale artifacts twice this month.",
  },
};

asks.MOBILE = { ...asks.TYPED, text: "The same four facts, answered from a phone." };
asks.NAME = {
  kind: "answer",
  text: "Which editor should the profile set?",
  questions: [{ theme: "Editor", text: "Which editor?", options: [{ label: "vim" }, { label: "helix" }], recommended: 0 }],
};
asks.AGAIN = {
  kind: "answer",
  text: "Which branch first?",
  questions: [{ theme: "Branch", text: "Which branch first?", options: [{ label: "main" }, { label: "next" }], recommended: 0 }],
};
asks.FALLBACK = {
  kind: "answer",
  text: "Two facts for the fallback card.",
  questions: [
    { theme: "Region", text: "Which region?", options: [{ label: "eu-west" }, { label: "us-east" }], recommended: 0 },
    { theme: "Owner", text: "Who owns it?", type: "text" },
  ],
};
const later = {
  NAME: { kind: "answer", text: "One name for the commit author.", questions: [{ theme: "Name", text: "Which author name?", type: "text", default: "Jordan Lee" }] },
  AGAIN: { kind: "answer", text: "One more: which tag?", questions: [{ theme: "Tag", text: "Which tag?", options: [{ label: "v1" }, { label: "v2" }], recommended: 0 }] },
};

const sq = (s) => `'${s.replace(/'/g, `'\\''`)}'`;
const bin = path.join(tmp, "bin");
fs.mkdirSync(bin);
const raws = path.join(tmp, "raw");
fs.mkdirSync(raws);
const claudeConfig = path.join(tmp, "claude-config");
fs.mkdirSync(claudeConfig);
const cases = Object.entries(asks)
  .map(([word, input]) => {
    const ask = (id, body) => {
      const call = JSON.stringify({ tool_name: "mcp__flywheel__ask_operator", tool_use_id: id, tool_input: body });
      return `rep UserPromptSubmit '{"prompt":"go"}'
  rep PreToolUse ${sq(call)}
  rep PostToolUse ${sq(call)}
  rep Stop '{"last_assistant_message":"Asked ${id}."}'`;
    };
    const second = later[word] ? `\n  ( while [ ! -e "$RAWS/${word}.go" ]; do sleep 0.1; done; ${ask(`${word}2`, later[word])} ) &` : "";
    return `*${word}*) name=${word}
  ${ask(word, input)}${second};;`;
  })
  .join("\n");
fs.writeFileSync(
  path.join(bin, "claude"),
  `#!/bin/sh
rep() { printf '%s' "$2" | "$FW_BIN" hub report --source claude --event "$1" --stdin; }
name=none
case "$*" in
*ENDER*) name=ENDER; printf '%s %s' "$FLYWHEEL_HUB_SESSION" "$FLYWHEEL_HUB_REPORT_SECRET" > "$RAWS/ENDER.id";;
*VICTIM*) name=VICTIM;;
${cases}
esac
printf '\\033[?2004h> '
stty raw -echo
exec cat > "$RAWS/$name.raw"
`,
  { mode: 0o755 },
);

const repo = path.join(tmp, "repo");
fs.mkdirSync(path.join(repo, ".git"), { recursive: true });
const state = path.join(tmp, "state");
const port = process.env.PORT ? Number(process.env.PORT) : 0;
let base = "";
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", String(port), "--no-flywheel"], {
  env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", CLAUDE_CONFIG_DIR: claudeConfig, FW_BIN: fw, RAWS: raws },
  stdio: ["ignore", "ignore", "inherit"],
});

const received = (word) => {
  try {
    return fs.readFileSync(path.join(raws, `${word}.raw`), "utf8");
  } catch {
    return "";
  }
};
const pasted = (text) => text.split("\n").map((line) => (line ? `\x1b[200~${line}\x1b[201~` : "")).join("\n");
async function arrives(word, text) {
  const want = pasted(text);
  const got = await until(`${word} reply`, () => (received(word).includes(want) ? want : null), 10000).catch(() => null);
  return { ok: !!got, raw: JSON.stringify(received(word)) };
}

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
  const start = async (word) => {
    const s = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: word.toLowerCase(), prompt: word, cols: 100, rows: 30 });
    await until(`${word} asks`, () => fs.existsSync(path.join(raws, `${word}.raw`)), 15000);
    return s;
  };
  const sessions = {};
  for (const word of Object.keys(asks).filter((w) => !w.startsWith("TWIN"))) sessions[word] = await start(word);
  for (const word of ["ENDER", "VICTIM"]) sessions[word] = await start(word);
  const tool = async (word, name, args) => {
    const [sid, secret] = fs.readFileSync(path.join(raws, `${word}.id`), "utf8").split(" ");
    const response = await fetch(`${base}/api/telemetry/mcp`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-flywheel-session": sid, "x-flywheel-secret": secret },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } }),
    });
    const answer = await response.json();
    return answer.result && answer.result.content ? answer.result.content[0].text : JSON.stringify(answer);
  };

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);
  const desk = await browser.newContext({ viewport: { width: 1500, height: 950 } });
  const page = await desk.newPage();
  const lazyLoads = [];
  page.on("request", (r) => {
    if (/\/assets\/needs-flow\.(js|css)/.test(r.url())) lazyLoads.push(new URL(r.url()).pathname);
  });
  await page.goto(`${base}/login?token=${token}#session=${sessions.STEP.id}`);
  await page.waitForSelector("#decide:not([hidden]) .attn-flow", { timeout: 20000 }).catch(() => {});
  const dock = "#decide";

  const head = await page.evaluate(() => {
    const h = document.querySelector("#decide .attn-question");
    if (!h) return null;
    const cs = getComputedStyle(h);
    return { text: h.textContent, clipped: h.scrollHeight > h.clientHeight + 1, clamp: cs.webkitLineClamp, overflow: cs.textOverflow };
  });
  check(head && head.text === HEADLINE && !head.clipped && (head.clamp === "none" || !head.clamp) && head.overflow !== "ellipsis", `the headline is whole, never clamped (${JSON.stringify(head)})`);

  for (const width of [1500, 900]) {
    await page.setViewportSize({ width, height: 950 });
    const layout = await page.evaluate(() => {
      const rect = (id) => document.querySelector(id).getBoundingClientRect();
      const term = rect("#terminal");
      const panel = rect("#decide");
      return { side: term.right <= panel.left + 1, below: term.bottom <= panel.top + 1, height: term.height, width: panel.width };
    });
    check(layout.height > 200 && layout.width > 250 && (width === 1500 ? layout.side : layout.below), `question panel leaves the terminal visible at ${width}px (${JSON.stringify(layout)})`);
  }
  await page.setViewportSize({ width: 1500, height: 950 });
  check(await page.locator("#decide .attn-context").isHidden(), "long background stays folded until requested");
  await page.locator("#decide .attn-more").click();
  check(await page.locator("#decide .attn-context").isVisible(), "the full background can be read on demand");
  const context = await page.evaluate(() => {
    const c = document.querySelector("#decide .attn-context");
    if (!c) return null;
    return {
      bullets: c.querySelectorAll(":scope > ul > li").length,
      nested: c.querySelectorAll(":scope > ul > li > ul > li").length,
      numbered: c.querySelectorAll(":scope > ol > li").length,
      bold: [...c.querySelectorAll("strong")].map((n) => n.textContent),
      italic: [...c.querySelectorAll("em")].map((n) => n.textContent),
      code: [...c.querySelectorAll(":not(pre) > code")].map((n) => n.textContent),
      pre: c.querySelector("pre code")?.textContent,
      link: c.querySelector("a")?.getAttribute("href"),
      injected: c.querySelectorAll("b").length,
      first: c.textContent.trim().slice(0, 30),
    };
  });
  check(
    context && context.bullets === 2 && context.nested === 1 && context.numbered === 2 && context.bold.includes("one deprecated flag") && context.italic.includes("migration") && context.code.includes("2.4.0") && context.pre === "fw release plan --dry-run\n  bump: ?" && context.link === "https://semver.org" && context.injected === 0,
    `context renders as markdown with DOM nodes, no raw HTML (${JSON.stringify(context)})`,
  );
  await page.locator("#decide .attn-more").click();

  const stepState = () =>
    page.evaluate(() => {
      const f = document.querySelector("#decide .attn-flow");
      return {
        count: f.querySelector(".sp-pcount")?.textContent,
        segs: f.querySelectorAll(".sp-seg").length,
        theme: f.querySelector(".attn-q-head b")?.textContent,
        picked: [...f.querySelectorAll(".attn-choice input:checked")].map((i) => i.closest("label").querySelector(".sp-opt b")?.firstChild?.textContent),
        rec: [...f.querySelectorAll(".attn-choice .sp-rec")].map((r) => r.closest("label").querySelector(".sp-opt b").firstChild.textContent),
        back: !!f.querySelector(".attn-back"),
        next: f.querySelector(".attn-step-next, .attn-send")?.textContent,
        take: !!f.querySelector(".attn-take"),
      };
    });
  let s = await stepState();
  check(s.count === "Question 1 of 3" && s.segs === 4 && s.theme === "Bump" && s.picked.join() === "3.0.0" && s.rec.join() === "3.0.0" && !s.back && s.next === "Next" && s.take, `stepper opens on question 1, recommended pre-picked (${JSON.stringify(s)})`);
  check(await page.locator("#decide .attn-flow .sp-own .sp-owntext").count() === 1, "a choice question offers Something else");
  await page.setViewportSize({ width: 667, height: 320 });
  await page.locator("#decide .attn-choice", { hasText: "2.4.0" }).click();
  check((await stepState()).picked.join() === "2.4.0", "landscape allows selecting a nonrecommended choice");
  await page.locator("#decide .attn-step-next").click();
  check((await stepState()).theme === "Storage", "landscape Next advances past the selected choice");
  await page.locator("#decide .attn-back").click();
  await page.locator("#decide .attn-choice", { hasText: "3.0.0" }).click();
  await page.setViewportSize({ width: 1500, height: 950 });
  await page.locator("#decide .attn-flow").focus();
  await page.keyboard.press("1");
  s = await stepState();
  check(s.count === "Question 2 of 3" && s.theme === "Storage" && s.picked.join() === "SQLite" && s.back, `key 1 picks and advances (${JSON.stringify(s)})`);
  await page.keyboard.press("Shift+Tab");
  s = await stepState();
  check(s.count === "Question 1 of 3" && s.picked.join() === "2.4.0", `Shift+Tab goes back, the pick kept (${JSON.stringify(s)})`);
  await page.keyboard.press("Enter");
  await page.keyboard.press("b");
  s = await stepState();
  check(s.count === "Question 3 of 3" && s.theme === "Where does the mirror live?", `letter b picks option 2 and advances (${JSON.stringify(s)})`);
  await page.locator("#decide .attn-flow .sp-owntext").fill("ap-south");
  await page.keyboard.press("Enter");
  const review = await page.evaluate(() => [...document.querySelectorAll("#decide .attn-review-row")].map((r) => r.textContent));
  check(review.length === 3 && /Bump2\.4\.0/.test(review[0]) && /StoragePostgres/.test(review[1]) && /Where does the mirror live\?ap-south/.test(review[2]), `the review step lists every answer (${JSON.stringify(review)})`);
  s = await stepState();
  check(s.next === "Send answers" && !s.take, `the review ends on one Send, without Take all recommended (${JSON.stringify(s)})`);
  await page.screenshot({ path: path.join(out, "desk-stepper-review.png") });
  await page.locator("#decide .attn-review-row").nth(1).click();
  s = await stepState();
  check(s.count === "Question 2 of 3" && s.picked.join() === "Postgres", `a review row opens its question to edit (${JSON.stringify(s)})`);
  await page.locator("#decide .attn-flow .attn-choice", { hasText: "Flat files" }).click();
  await page.locator("#decide .sp-seg.attn-seg-review").click();
  await page.locator("#decide .attn-note textarea").fill("Ship it Friday");
  await page.locator("#decide .attn-flow .attn-send").click();
  let got = await arrives("STEP", "1. Bump: 2.4.0\n2. Storage: Flat files\n3. Where does the mirror live: ap-south\nNote: Ship it Friday");
  check(got.ok, `the stepper reply arrives in the contract format, a theme-less label without its '?' (${got.raw})`);
  const moved = await until(
    "the pane moves to the next card",
    () => page.evaluate((from) => (state.attached && state.attached !== from && document.querySelector("#decide:not([hidden]) .attn-ask") ? state.attached : null), sessions.STEP.id),
    10000,
  ).catch(() => null);
  check(!!moved, `after Send the Needs-you pane opens the next waiting card (${moved})`);
  const visit = async (id) => {
    await page.goto("about:blank");
    await page.goto(`${base}/#session=${id}`);
  };
  const shows = (id) => until(`the page shows ${id}`, () => page.evaluate((id) => {
    const s = state.sessions.find((x) => x.id === id);
    return state.attached === id && s && document.querySelector("#decide-title")?.textContent === s.name ? true : null;
  }, id), 5000).catch(() => {});

  check(
    lazyLoads.filter((u) => u.endsWith(".js")).length === 1 && lazyLoads.filter((u) => u.endsWith(".css")).length === 1,
    `a fresh page with a waiting ask fetches the Needs-you module once (${JSON.stringify(lazyLoads)})`,
  );

  const cut = await browser.newContext({ viewport: { width: 1500, height: 950 } });
  await cut.route(/\/assets\/needs-flow\./, (route) => route.abort());
  const bare = await cut.newPage();
  await bare.goto(`${base}/login?token=${token}#session=${sessions.FALLBACK.id}`);
  await bare.waitForSelector("#decide:not([hidden]) .attn-reply-input", { timeout: 20000 }).catch(() => {});
  const fallback = await bare.evaluate(() => ({
    questions: [...document.querySelectorAll("#decide .attn-plain-qs li")].map((li) => li.textContent),
    box: document.querySelector("#decide .attn-reply-input")?.tagName,
    flow: !!document.querySelector("#decide .attn-flow"),
  }));
  check(
    fallback.box === "TEXTAREA" && !fallback.flow && fallback.questions.join("|") === "Region: Which region?|Owner: Who owns it?",
    `a failed module fetch leaves the questions as text and a plain reply box (${JSON.stringify(fallback)})`,
  );
  await bare.locator("#decide .attn-reply-input").fill("1. eu-west\n2. Sam");
  await bare.keyboard.press("Enter");
  got = await arrives("FALLBACK", "1. eu-west\n2. Sam");
  check(got.ok, `the plain reply box still answers (${got.raw})`);
  await cut.unroute(/\/assets\/needs-flow\./);
  await bare.evaluate(() => state.events.close());
  await bare.waitForSelector("#decide:not([hidden]) .attn-flow", { timeout: 15000 }).catch(() => {});
  check(await bare.locator("#decide .attn-flow").count() === 1, "when the hub connection comes back, the card retries the module and shows the stepper");
  await cut.close();

  const liteCtx = await browser.newContext({ viewport: { width: 1500, height: 950 } });
  const litePage = await liteCtx.newPage();
  await litePage.goto(`${base}/login?token=${token}`);
  await litePage.waitForURL(`${base}/`);
  await litePage.evaluate(() => settings.set("terminal.lite", "on", { device: true }));
  await litePage.goto(`${base}/#session=${sessions.MOBILE.id}`);
  await litePage.reload();
  await litePage.waitForSelector("#decide:not([hidden]) .attn-flow .attn-field", { timeout: 20000 }).catch(() => {});
  const liteFlow = await litePage.evaluate(() => ({ lite: net.lite(), loaded: !!document.querySelector('script[src*="/assets/needs-flow.js"]'), flow: !!document.querySelector("#decide .attn-flow .attn-field") }));
  check(liteFlow.lite && liteFlow.loaded && liteFlow.flow, `in lite mode the module still loads and the stepper renders (${JSON.stringify(liteFlow)})`);
  await liteCtx.close();

  await visit(sessions.CHAT.id);
  const chat = page.locator("#decide .attn-chat textarea");
  await page.locator("#decide .attn-discuss button", { hasText: "Ask for options" }).click();
  check((await chat.inputValue()).includes("3-5") && !received("CHAT"), "requesting options prepares an editable question without sending");
  await page.locator("#decide .attn-discuss button", { hasText: "Cancel chat" }).click();
  await page.locator("#decide .attn-discuss button", { hasText: "Chat about this" }).click();
  for (const [width, height] of [[667, 320], [844, 390]]) {
    await page.setViewportSize({ width, height });
    const visible = await chat.evaluate((input) => {
      const drawer = document.querySelector("#decide");
      const body = document.querySelector("#decide-body");
      return [input, input.form.querySelector("button"), drawer.querySelector("#decide-next button")].every((node) => {
        node.scrollIntoView({ block: "center" });
        const box = node.getBoundingClientRect();
        const bounds = (node.closest("#decide-body") && getComputedStyle(body).overflowY === "auto" ? body : drawer).getBoundingClientRect();
        return box.height > 0 && box.top >= bounds.top && box.bottom <= bounds.bottom;
      });
    });
    check(visible, `landscape controls scroll fully into view at ${width}x${height}`);
  }
  await page.setViewportSize({ width: 1500, height: 950 });
  const own = page.locator("#decide .attn-ask > form textarea");
  await own.fill("Keep my answer");
  let requests = 0;
  let release;
  const waiting = new Promise((resolve) => { release = resolve; });
  const queue = async (route) => {
    requests++;
    await waiting;
    await route.fulfill({ json: { results: [{ result: "queued" }] } });
  };
  await page.route("**/api/broadcast", queue);
  await chat.fill("What is the risk?");
  await chat.press("Enter");
  await until("pending discussion", () => requests, 5000);
  await page.locator("#decide .attn-more").click();
  await chat.evaluate((input) => input.form.requestSubmit());
  check(await page.locator("#decide .attn-chat button").isDisabled(), "redraw keeps the pending discussion locked");
  release();
  await page.locator("#decide").waitFor({ state: "hidden" });
  await page.unroute("**/api/broadcast", queue);
  await page.locator("#decide-toggle").click();
  check(requests === 1 && (await own.inputValue()) === "Keep my answer" && !(await chat.count()), "queued discussion submits once and clears only its own draft");
  await page.locator("#decide .attn-discuss button", { hasText: "Chat about this" }).click();
  await chat.fill("What could break?");
  await chat.press("Enter");
  const discussion = await until("discussion arrives", () => received("CHAT").includes("What could break?") && received("CHAT"), 5000).catch(() => "");
  check(discussion.includes(asks.CHAT.text) && discussion.includes("not decided or approved"), "discussion includes the original question and withholds approval");

  await visit(sessions.ONE.id);
  await page.waitForSelector("#decide:not([hidden]) .attn-flow", { timeout: 15000 }).catch(() => {});
  const one = await page.evaluate(() => {
    const f = document.querySelector("#decide .attn-flow");
    return f ? { single: f.classList.contains("single"), progress: !!f.querySelector(".sp-progress"), back: !!f.querySelector(".attn-back"), send: f.querySelector(".attn-send")?.textContent } : null;
  });
  check(one && one.single && !one.progress && !one.back && one.send === "Send", `one question renders inline, no stepper chrome (${JSON.stringify(one)})`);
  await page.locator("#decide .attn-flow .attn-send").click();
  got = await arrives("ONE", "1. Shell: fish (recommended)");
  check(got.ok, `a recommended answer is marked (recommended) (${got.raw})`);

  await visit(sessions.PASTE.id);
  await page.waitForSelector("#decide:not([hidden]) .attn-reply-input", { timeout: 15000 }).catch(() => {});
  const field = page.locator("#decide .attn-reply-input");
  check((await field.evaluate((n) => n.tagName)) === "TEXTAREA", "the reply box is a textarea");
  await field.click();
  await page.keyboard.type("ProductName:\tmacOS");
  await page.keyboard.press("Shift+Enter");
  await page.keyboard.type("ProductVersion:\t15.2");
  const lines = await field.evaluate((n) => n.value);
  check(lines === "ProductName:\tmacOS\nProductVersion:\t15.2", `Shift+Enter adds a line (${JSON.stringify(lines)})`);
  await page.keyboard.press("Enter");
  got = await arrives("PASTE", "ProductName:\tmacOS\nProductVersion:\t15.2");
  check(got.ok, `Enter sends, and the agent gets both lines (${got.raw})`);

  await visit(sessions.SPEND.id);
  await page.waitForSelector("#decide:not([hidden]) .attn-approve", { timeout: 15000 }).catch(() => {});
  await page.screenshot({ path: path.join(out, "desk-approval.png") });
  const approve = await page.evaluate(() => {
    const row = document.querySelector("#decide .attn-approve");
    if (!row) return null;
    const buttons = [...row.querySelectorAll(".attn-big")];
    const later = document.querySelector("#decide .attn-later");
    return {
      labels: buttons.map((b) => b.querySelector("b").textContent),
      primary: buttons.map((b) => !b.classList.contains("ghost")),
      height: Math.round(buttons[0].getBoundingClientRect().height),
      laterApart: !!later && !row.contains(later),
    };
  });
  check(approve && approve.labels.join("|") === "Approve up to $10|Reject" && approve.primary.join() === "true,false" && approve.height >= 44 && approve.laterApart, `approval shows large Approve/Reject, the one the recommendation starts with filled, Later apart (${JSON.stringify(approve)})`);
  await page.locator("#decide .attn-approve .attn-big", { hasText: "Approve up to $10" }).click();
  got = await arrives("SPEND", "Approve up to $10");
  check(got.ok, `Approve replies with its option (${got.raw})`);

  await visit(sessions.TYPED.id);
  await page.waitForSelector("#decide:not([hidden]) .attn-flow", { timeout: 15000 }).catch(() => {});
  const typedInput = await page.evaluate(() => {
    const i = document.querySelector("#decide .attn-flow .attn-field");
    return i ? { tag: i.tagName, type: i.type, placeholder: i.placeholder } : null;
  });
  check(typedInput && typedInput.tag === "INPUT" && typedInput.type === "email" && typedInput.placeholder === "you@example.com", `a text question with format email is an email input (${JSON.stringify(typedInput)})`);
  await page.screenshot({ path: path.join(out, "desk-typed-text.png") });
  const claimedField = await until("the text step's input takes focus", () => page.evaluate(() => (document.activeElement?.matches("#decide .attn-flow .attn-field") ? true : null)), 5000).catch(() => false);
  check(claimedField, "a pane opening on a text ask puts focus in the step's input, not the card");
  await page.keyboard.type("jordan-at-example");
  await page.keyboard.press("Enter");
  const invalid = await page.evaluate(() => ({ err: document.querySelector("#decide .attn-step-err")?.textContent, count: document.querySelector("#decide .sp-pcount")?.textContent, value: document.querySelector("#decide .attn-field")?.value }));
  check(invalid.err && /email/.test(invalid.err) && invalid.count === "Question 1 of 5" && invalid.value === "jordan-at-example", `typed keys land in question 1 without a click, and a bad email stops Next with an inline message (${JSON.stringify(invalid)})`);
  await page.locator("#decide .attn-flow .attn-field").fill("");
  await page.locator("#decide .attn-flow").focus();
  await page.keyboard.type("jordan@example.com");
  const forwarded = await page.evaluate(() => document.querySelector("#decide .attn-field")?.value);
  check(forwarded === "jordan@example.com", `keys typed while the card itself has focus go into the text step's input (${JSON.stringify(forwarded)})`);
  await page.keyboard.press("Enter");
  const multi = await page.evaluate(() => [...document.querySelectorAll("#decide .attn-flow .attn-choice input[type=checkbox]")].map((i) => i.checked));
  check(multi.join() === "true,false,true,false,false", `a multi question is checkboxes, the recommended set checked (${multi})`);
  await page.locator("#decide .attn-flow").focus();
  await page.keyboard.press("4");
  await page.keyboard.press("2");
  await page.keyboard.press("2");
  await page.keyboard.press("Enter");
  const yn = await page.evaluate(() => [...document.querySelectorAll("#decide .attn-flow .attn-big")].map((b) => ({ t: b.querySelector("b").textContent, on: b.getAttribute("aria-checked"), h: Math.round(b.getBoundingClientRect().height) })));
  check(yn.length === 2 && yn[0].t === "Yes" && yn[0].on === "true" && yn[1].t === "No" && yn.every((b) => b.h >= 44), `a confirm question is two large Yes/No buttons, the recommended one picked (${JSON.stringify(yn)})`);
  await page.keyboard.press("n");
  const paste = await page.evaluate(() => ({ cmd: document.querySelector("#decide .attn-flow .attn-cmd pre")?.textContent, copy: !!document.querySelector("#decide .attn-flow .attn-copy"), box: document.querySelector("#decide .attn-flow textarea.attn-paste") ? "textarea" : null }));
  check(paste.cmd === "sw_vers" && paste.copy && paste.box === "textarea", `an output question shows the command with Copy, then a paste box (${JSON.stringify(paste)})`);
  const stopped = () =>
    page.evaluate(() => ({
      count: document.querySelector("#decide .sp-pcount")?.textContent,
      err: document.querySelector("#decide .attn-step-err")?.textContent,
      skip: !!document.querySelector("#decide .attn-flow .attn-skip"),
      focus: !!document.activeElement?.closest("#decide .attn-flow"),
    }));
  await page.locator("#decide .attn-flow .attn-step-next").click();
  let stop = await stopped();
  check(stop.count === "Question 4 of 5" && stop.err === "Answer this, or Skip." && stop.skip, `Next on an empty answer stays and says Answer this, or Skip (${JSON.stringify(stop)})`);
  await page.locator("#decide .sp-seg.attn-seg-review").click();
  const flagged = await page.evaluate(() => ({
    rows: [...document.querySelectorAll("#decide .attn-review-row")].map((r) => (r.classList.contains("missing") ? `${r.querySelector(".attn-review-said").textContent}!` : "")),
    take: !!document.querySelector("#decide .attn-take"),
  }));
  check(flagged.rows.join("|") === "|||(no answer)needs an answer!|(no answer)needs an answer!" && !flagged.take, `the review flags unanswered rows (${JSON.stringify(flagged)})`);
  await page.keyboard.press("Enter");
  stop = await stopped();
  check(stop.count === "Question 4 of 5" && stop.err === "Answer this, or Skip." && stop.focus && received("TYPED") === "", `Enter on a review with an unanswered row sends nothing and goes to it (${JSON.stringify(stop)})`);
  await page.locator("#decide .attn-flow .attn-paste").fill("ProductName:\tmacOS\nProductVersion:\t15.2\n");
  await page.locator("#decide .attn-flow .attn-step-next").click();
  await page.keyboard.type("ab");
  const letters = await page.evaluate(() => ({ err: document.querySelector("#decide .attn-step-err")?.textContent, value: document.querySelector("#decide .attn-field")?.value, count: document.querySelector("#decide .sp-pcount")?.textContent }));
  check(letters.count === "Question 5 of 5" && /not a number/.test(letters.err || "") && letters.value === "", `letters in a number field say so inline (${JSON.stringify(letters)})`);
  await page.keyboard.press("Enter");
  stop = await stopped();
  check(stop.count === "Question 5 of 5" && stop.err === "Answer this, or Skip.", `Enter on an empty number stays (${JSON.stringify(stop)})`);
  await page.locator("#decide .attn-flow .attn-skip").click();
  const skipped = await page.evaluate(() => [...document.querySelectorAll("#decide .attn-review-said")].map((n) => n.textContent).at(-1));
  check(skipped === "(skipped)", `Skip records (skipped) and goes on (${skipped})`);
  await page.screenshot({ path: path.join(out, "desk-typed-review.png") });
  await page.locator("#decide .attn-flow").focus();
  await page.keyboard.press("Enter");
  got = await arrives(
    "TYPED",
    "1. Email: jordan@example.com\n2. Targets: linux musl, macOS aarch64, windows x86_64\n3. Quiet hours: No\n4. sw_vers output:\n```\nProductName:\tmacOS\nProductVersion:\t15.2\n```\n5. Pages per hour: (skipped)",
  );
  check(got.ok, `Enter on a complete review sends the typed reply in the contract format (${got.raw})`);

  await until("Send moves the pane on", () => page.evaluate((from) => (state.attached && state.attached !== from ? true : null), sessions.TYPED.id), 10000).catch(() => {});
  await shows(await page.evaluate(() => state.attached));
  await page.evaluate(() => attention.openQueue());
  const mobileCard = `#dlg-needs li:has(> .attn-row[data-id="${sessions.MOBILE.id}"])`;
  await page.waitForSelector(`${mobileCard} .attn-flow`, { timeout: 15000 }).catch(() => {});
  const attachedBefore = await page.evaluate(() => state.attached);
  await page.locator(`${mobileCard} > .attn-row`).click();
  const heldNow = () => page.evaluate((card) => ({ open: document.querySelector("#dlg-needs").open, attached: state.attached, focus: !!document.activeElement?.closest(`${card} .attn-flow`) }), mobileCard);
  const held = await until("the clicked card takes focus", async () => {
    const h = await heldNow();
    return h.focus ? h : null;
  }, 5000).catch(heldNow);
  check(held.open && held.attached === attachedBefore && held.focus, `clicking a card header with an open stepper keeps the sheet and focuses the card (${JSON.stringify(held)})`);
  await page.keyboard.type("bb");
  const decideCard = `#dlg-needs li:has(> .attn-row[data-id="${sessions.DECIDE.id}"])`;
  const decide = await page.evaluate((card) => [...document.querySelectorAll(`${card} .attn-approve .attn-big`)].map((b) => `${b.querySelector("b").textContent}:${!b.classList.contains("ghost")}`), decideCard);
  check(decide.join("|") === "Keep the cache:true|Drop it:false", `a recommendation matching no option fills the first option (${JSON.stringify(decide)})`);
  await page.locator(`${decideCard} .attn-approve .attn-big`, { hasText: "Keep the cache" }).click();
  got = await arrives("DECIDE", "Keep the cache");
  const afterNow = () => page.evaluate((card) => {
    const li = document.activeElement?.closest("#dlg-needs .attn-list > li");
    return { open: document.querySelector("#dlg-needs").open, moved: !!li && !li.matches(card) && !!li.querySelector(".attn-ask") };
  }, decideCard);
  const after = await until("focus moves to the next waiting card", async () => {
    const a = await afterNow();
    return a.moved ? a : null;
  }, 5000).catch(afterNow);
  check(got.ok && after.open && after.moved, `after Send in the sheet, focus moves to the next waiting card (${JSON.stringify(after)})`);
  await page.locator(`${mobileCard} .attn-open-session`).click();
  const opened2 = await until(
    "Open session opens the session",
    () => page.evaluate((id) => (state.attached === id && !document.querySelector("#dlg-needs").open && document.activeElement?.closest("#decide .attn-flow") ? true : null), sessions.MOBILE.id),
    10000,
  ).catch(() => false);
  check(opened2, "Open session closes the sheet, opens the session and its card takes focus");
  await sleep(800);
  await page.keyboard.type("zz");
  await sleep(500);
  check(received("MOBILE") === "", `keys pressed on a visible card never reach the session terminal (${JSON.stringify(received("MOBILE"))})`);

  await visit(sessions.NAME.id);
  await page.waitForSelector("#decide:not([hidden]) .attn-note textarea", { timeout: 15000 }).catch(() => {});
  await page.locator("#decide .attn-note textarea").fill("STALE-NOTE");
  await page.evaluate(() => document.activeElement.blur());
  fs.writeFileSync(path.join(raws, "NAME.go"), "");
  await page.waitForSelector("#decide:not([hidden]) .attn-flow .attn-field", { timeout: 15000 }).catch(() => {});
  const named = await page.evaluate(() => ({ value: document.querySelector("#decide .attn-field")?.value, note: !!document.querySelector("#decide .attn-note") }));
  check(named.value === "Jordan Lee" && !named.note, `a later text ask on the same session shows its default and no note box (${JSON.stringify(named)})`);
  await page.locator("#decide .attn-flow .attn-send").click();
  got = await arrives("NAME", "1. Name: Jordan Lee (recommended)");
  check(got.ok && !received("NAME").includes("STALE-NOTE"), `an unchanged text default is marked (recommended) and an earlier ask's unsent note is not sent (${got.raw})`);

  const onCard = () => page.evaluate(() => {
    const a = document.activeElement;
    return { attached: state.attached, card: !!a?.closest("#decide .attn-ask"), body: a === document.body, tag: a ? a.tagName : null };
  });
  const endsVictim = async (label) => {
    const said = await tool("ENDER", "replace_session", { to: "victim", name: `victim-${label.toLowerCase()}`, prompt: "Goal: carry on.", final_prompt: "Stop." });
    await visit(sessions.ENDER.id);
    await page.waitForSelector("#decide:not([hidden]) li[data-end] .attn-dismiss", { timeout: 15000 }).catch(() => {});
    await page.locator(`#decide li[data-end] ${label === "Approve" ? ".attn-start" : ".attn-dismiss"}`).click({ timeout: 5000 }).catch(() => {});
    const moved = await until(
      `${label} moves the pane on`,
      () => page.evaluate((from) => (state.attached && state.attached !== from && document.activeElement?.closest("#decide .attn-ask") ? true : null), sessions.ENDER.id),
      10000,
    ).catch(() => false);
    return { said, moved, at: await onCard() };
  };
  await api("PUT", `/api/sessions/${sessions.ENDER.id}/start-policy`, { policy: "ask" });
  const declined = await endsVictim("Decline");
  check(declined.moved && declined.at.card, `Decline on a replace request moves the pane to the next card and focuses it (${JSON.stringify(declined)})`);
  const approved = await endsVictim("Approve");
  check(approved.moved && approved.at.card, `Approve on a replace request moves the pane to the next card and focuses it (${JSON.stringify(approved)})`);

  await visit(sessions.ENDER.id);
  const sideRow = await until(
    "a sidebar Needs-you row for another session",
    () => page.evaluate((skip) => {
      const row = [...document.querySelectorAll("#attention .attn-row.asking[data-id]")].find((r) => r.offsetParent && !skip.includes(r.dataset.id));
      return row ? row.dataset.id : null;
    }, [sessions.ENDER.id, sessions.AGAIN.id, sessions.GATE.id, sessions.NAME.id]),
    10000,
  ).catch(() => null);
  const sideWord = Object.keys(sessions).find((w) => sessions[w].id === sideRow);
  const typedBefore = received(sideWord || "none");
  await page.locator(`#attention .attn-row[data-id="${sideRow}"]`).click();
  const sideFocus = await until(
    "the clicked row's card takes focus",
    () => page.evaluate((id) => (state.attached === id && document.activeElement?.closest("#decide .attn-ask") ? true : null), sideRow),
    10000,
  ).catch(() => onCard());
  await page.keyboard.type("zz");
  await sleep(500);
  check(sideRow && sideFocus === true && received(sideWord || "none") === typedBefore, `clicking a sidebar Needs-you row opens its card with focus in it, and keys never reach the terminal (${JSON.stringify({ sideWord, sideFocus })})`);

  await visit(sessions.AGAIN.id);
  await page.waitForSelector("#decide:not([hidden]) .attn-flow .attn-send", { timeout: 15000 }).catch(() => {});
  await page.evaluate(() => {
    const real = Date.now;
    Date.now = () => real() + 600000;
  });
  await page.locator("#decide .attn-flow .attn-send").click();
  got = await arrives("AGAIN", "1. Branch: main (recommended)");
  await until("the next card opens", () => page.evaluate((from) => (state.attached && state.attached !== from ? true : null), sessions.AGAIN.id), 10000).catch(() => {});
  const gateFocus = await until(
    "the approval card takes focus",
    () => page.evaluate((id) => {
      const a = document.activeElement;
      return state.attached === id && a && a.matches("#decide .attn-ask .attn-approve .attn-big.picked") ? a.textContent : null;
    }, sessions.GATE.id),
    5000,
  ).catch(() => page.evaluate(() => `${state.attached} ${document.activeElement?.outerHTML.slice(0, 200)}`));
  await page.keyboard.type("qq");
  await sleep(500);
  const gateKeys = await page.evaluate(() => ({ inCard: !!document.activeElement?.closest("#decide .attn-ask"), xterm: !!document.activeElement?.closest(".xterm") }));
  check(/^Approve/.test(gateFocus) && gateKeys.inCard && !gateKeys.xterm && received("GATE") === "", `after Send moves to an approval card, its recommended button has focus and typed keys never reach the session (${JSON.stringify({ gateFocus, gateKeys, raw: received("GATE") })})`);
  const waitingCount = () => page.evaluate(() => Number((document.querySelector("#decide-next:not([hidden]) .text-btn")?.textContent || "").replace(/\D/g, "")) || 0);
  const before = await waitingCount();
  fs.writeFileSync(path.join(raws, "AGAIN.go"), "");
  const offered = await until("the re-asking session is offered next", async () => ((await waitingCount()) === before + 1 ? before + 1 : null), 15000).catch(() => waitingCount());
  check(got.ok && before > 1 && offered === before + 1, `a session that asks again right after its answer is offered next, even with the browser clock ahead of the hub (${got.raw}, all ${before} -> ${offered})`);

  const skipFrom = async () => {
    const prior = `#dlg-needs li:has(> .attn-row[data-id="${sessions.NAME.id}"])`;
    await page.evaluate(() => attention.openQueue());
    await page.waitForSelector(`${prior} .attn-flow .attn-send`, { timeout: 10000 }).catch(() => {});
    const order = await page.evaluate(() => [...document.querySelectorAll("#dlg-needs .attn-list > li")].filter((li) => li.querySelector(".attn-ask")).map((li) => li.querySelector(".attn-row")?.dataset.id));
    await page.locator(`${prior} .attn-flow .attn-send`).click();
    const landed = await until(
      "Send on the card before AGAIN moves focus to another card",
      () => page.evaluate((prior) => {
        const li = document.activeElement?.closest("#dlg-needs .attn-list > li");
        return li && !li.matches(prior) ? li.querySelector(".attn-row")?.dataset.id || "?" : null;
      }, prior),
      5000,
    ).catch(() => null);
    await page.evaluate(() => document.querySelector("#dlg-needs").close());
    const at = order.indexOf(sessions.AGAIN.id);
    const names = Object.fromEntries(Object.entries(sessions).map(([w, x]) => [x.id, w]));
    return { landed: names[landed] || landed, again: landed === sessions.AGAIN.id, follows: at > 0 && order[at - 1] === sessions.NAME.id, order: order.map((id) => names[id] || id) };
  };
  const shiftClock = () => page.evaluate(() => {
    const real = performance.now.bind(performance);
    performance.now = () => real() + 61000;
  });
  const tagCard = async () => {
    await page.evaluate((id) => (location.hash = `#session=${id}`), sessions.AGAIN.id);
    await until("the re-ask card shows", () => page.evaluate(() => (document.querySelector("#decide:not([hidden]) .attn-flow .attn-send") && /tag/i.test(document.querySelector("#decide .attn-flow").textContent) ? true : null)), 15000).catch(() => {});
  };
  const pendingOn = (want) => until(`the page sees AGAIN's queue ${want ? "pending" : "empty"}`, () => page.evaluate(([id, want]) => (!!state.sessions.find((s) => s.id === id)?.queue?.pending === want ? true : null), [sessions.AGAIN.id, want]), 15000).catch(() => {});

  await tagCard();
  await api("POST", `/api/sessions/${sessions.AGAIN.id}/queue/pause`);
  await page.locator("#decide .attn-flow .attn-send").click();
  const away = await until("the next card opens", () => page.evaluate((from) => (state.attached && state.attached !== from ? state.attached : null), sessions.AGAIN.id), 10000).catch(() => null);
  await pendingOn(true);
  await sleep(500);
  const heldArrived = received("AGAIN").includes(pasted("1. Tag: v1 (recommended)"));
  const sentCount = await waitingCount();
  const quietNote = await page.evaluate(() => !!document.querySelector(".attn-unarrived"));
  await shiftClock();
  await page.evaluate((id) => (location.hash = `#session=${id}`), sessions.AGAIN.id);
  await shows(sessions.AGAIN.id);
  const heldNote = await page.evaluate(() => !!document.querySelector(".attn-unarrived"));
  await page.evaluate((id) => (location.hash = `#session=${id}`), away);
  await shows(away);
  const heldCount = await until("the waiting count settles", async () => ((await waitingCount()) === sentCount ? sentCount : null), 5000).catch(waitingCount);
  const heldSkip = await skipFrom();
  check(
    away && !heldArrived && !quietNote && !heldNote && heldCount === sentCount && heldSkip.follows && heldSkip.landed && !heldSkip.again,
    `a reply queued behind a paused queue, still held a minute later: no "did not arrive" note, not offered again, and Send on the card before it skips it (${JSON.stringify({ heldArrived, quietNote, heldNote, heldCount, sentCount, heldSkip })})`,
  );

  await sleep(1000);
  const lostBase = await waitingCount();
  await api("POST", `/api/sessions/${sessions.AGAIN.id}/queue/clear`, { all: true });
  await api("POST", `/api/sessions/${sessions.AGAIN.id}/queue/resume`);
  await pendingOn(false);
  await page.evaluate((id) => (location.hash = `#session=${id}`), sessions.AGAIN.id);
  const note = await until("the unanswered card returns with a note", () => page.evaluate(() => document.querySelector("#decide:not([hidden]) .attn-unarrived")?.textContent || null), 10000).catch(() => null);
  await page.evaluate((id) => (location.hash = `#session=${id}`), away);
  const backCount = await until("the unanswered ask is offered again", async () => ((await waitingCount()) === lostBase + 1 ? lostBase + 1 : null), 10000).catch(() => waitingCount());
  check(
    /did not seem to arrive/.test(note || "") && backCount === lostBase + 1,
    `a queued reply dropped from the queue comes back with a note that it did not arrive and is offered again (${JSON.stringify({ note, lostBase, backCount })})`,
  );

  await tagCard();
  await page.locator("#decide .attn-flow .attn-send").click();
  got = await arrives("AGAIN", "1. Tag: v1 (recommended)");
  await until("the next card opens", () => page.evaluate((from) => (state.attached && state.attached !== from ? true : null), sessions.AGAIN.id), 10000).catch(() => {});
  await sleep(500);
  const sentNoteEarly = await page.evaluate(() => !!document.querySelector(".attn-unarrived"));
  await api("POST", `/api/sessions/${sessions.AGAIN.id}/queue/pause`);
  await api("POST", `/api/sessions/${sessions.AGAIN.id}/queue`, { text: "held behind the operator" });
  await pendingOn(true);
  await shiftClock();
  await page.evaluate((id) => (location.hash = `#session=${id}`), sessions.AGAIN.id);
  const sentNote = await until("the sent reply's card returns with a note", () => page.evaluate(() => document.querySelector("#decide:not([hidden]) .attn-unarrived")?.textContent || null), 10000).catch(() => null);
  await page.evaluate((id) => (location.hash = `#session=${id}`), away);
  await shows(away);
  const sentSkip = await skipFrom();
  await api("POST", `/api/sessions/${sessions.AGAIN.id}/queue/clear`, { all: true });
  await api("POST", `/api/sessions/${sessions.AGAIN.id}/queue/resume`);
  await pendingOn(false);
  check(
    got.ok && !sentNoteEarly && /did not seem to arrive/.test(sentNote || "") && sentSkip.follows && sentSkip.again,
    `a reply sent straight to the session and still asked a minute later gets the "did not arrive" note and is not skipped, even with an unrelated item waiting in its queue (${JSON.stringify({ raw: got.raw, sentNoteEarly, sentNote, sentSkip })})`,
  );

  const phone = await browser.newContext({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });
  const pp = await phone.newPage();
  await pp.goto(`${base}/login?token=${token}`);
  await pp.waitForURL(`${base}/`);
  const phoneFlow = `#empty-attention li:has(.attn-row[data-id="${sessions.MOBILE.id}"]) .attn-flow`;
  await pp.waitForSelector(phoneFlow, { timeout: 20000 }).catch(() => {});
  const fits = [];
  const fields = [];
  for (let i = 0; i < 6; i++) {
    const card = pp.locator(phoneFlow);
    if (!(await card.count())) break;
    await card.evaluate((n) => n.scrollIntoView({ block: "start" }));
    const where = await card.evaluate((n) => {
      const b = n.querySelector(".attn-step-next, .attn-send").getBoundingClientRect();
      return { step: n.querySelector(".sp-pcount").textContent, top: Math.round(b.top), bottom: Math.round(b.bottom), right: Math.round(b.right) };
    });
    fits.push(where);
    await pp.screenshot({ path: path.join(out, `phone-step-${i + 1}.png`) });
    if (/Review/.test(where.step)) break;
    if (await card.locator(".attn-field").count()) {
      const measure = (n) => {
        const f = n.querySelector(".attn-field").getBoundingClientRect();
        return { field: Math.round(f.bottom), bar: Math.round(n.querySelector(".attn-flow-nav").getBoundingClientRect().top) };
      };
      await card.evaluate((n) => n.querySelector(".attn-field").scrollIntoView({ block: "end" }));
      const covered = await card.evaluate(measure);
      await card.evaluate((n) => n.querySelector(".attn-field").focus());
      const shown = await until("the focused field scrolls above the bar", async () => {
        const m = await card.evaluate(measure);
        return m.field <= m.bar ? m : null;
      }, 5000).catch(() => card.evaluate(measure));
      fields.push({ step: where.step, covered, shown });
      await pp.screenshot({ path: path.join(out, `phone-field-${i + 1}.png`) });
      await card.locator(".attn-field").fill(i === 0 ? "sam@example.com" : i === 4 ? "3" : "ProductVersion: 15.2");
    }
    await card.locator(".attn-step-next").tap();
  }
  check(fits.length === 6 && fits.every((w) => w.bottom <= 844 && w.top >= 0 && w.right <= 390), `phone: every step keeps Next/Send on screen (${JSON.stringify(fits)})`);
  await pp.goto(`${base}/#session=${sessions.CHAT.id}`);
  const openedFor = (name) => until(`the pane shows ${name}`, () => pp.evaluate((n) => !document.querySelector("#decide").hidden && document.querySelector("#decide-title").textContent === n, name), 10000).then(() => true, () => false);
  const first = await openedFor(sessions.CHAT.name);
  await pp.locator("#decide .attn-ask > form textarea").tap();
  await pp.evaluate((id) => { location.hash = `#session=${id}`; }, sessions.MOBILE.id);
  check(first && (await openedFor(sessions.MOBILE.name)), "phone: changing session with a reply field focused shows the new session's ask, not the old one");
  for (const [width, height] of [[390, 844], [360, 560]]) {
    await pp.setViewportSize({ width, height });
    await pp.goto(`${base}/#session=${sessions.MOBILE.id}`);
    await pp.waitForSelector("#decide .attn-flow", { timeout: 20000 });
    const look = () => pp.evaluate(() => {
      const box = (s) => document.querySelector(s).getBoundingClientRect();
      const d = box("#decide");
      const at = (s) => {
        const b = box(s);
        const hit = document.elementFromPoint(b.left + b.width / 2, b.top + Math.min(b.height / 2, 12));
        return b.top >= 0 && b.top < innerHeight && !!hit && !!hit.closest(s);
      };
      return { fills: d.top <= 1 && d.bottom >= innerHeight - 1 && d.width >= innerWidth - 1, question: at("#decide .attn-question"), send: at("#decide .attn-step-next, #decide .attn-send"), font: parseFloat(getComputedStyle(document.querySelector("#decide .attn-question p")).fontSize), wide: document.querySelector("#decide").scrollWidth <= innerWidth };
    });
    const good = (p) => p.fills && p.question && p.send && p.wide && p.font >= 16;
    const pane = await until("the pane settles", async () => {
      const p = await look();
      return good(p) ? p : null;
    }, 5000).catch(look);
    check(good(pane), `phone ${width}x${height}: a session's ask fills the screen, its question and Next in view (${JSON.stringify(pane)})`);
    await pp.screenshot({ path: path.join(out, `phone-pane-${width}x${height}.png`) });
    await pp.locator("#decide .decide-close").tap();
    const closed = await pp.evaluate(() => ({ hidden: document.querySelector("#decide").hidden, pill: !document.querySelector("#decide-toggle").hidden, term: document.querySelector("#terminal").getBoundingClientRect().height }));
    check(closed.hidden && closed.pill && closed.term > 150, `phone ${width}x${height}: Terminal closes the ask and the needs-you pill stays (${JSON.stringify(closed)})`);
    await pp.locator("#decide-toggle").tap();
    check(await pp.locator("#decide .attn-flow").isVisible(), `phone ${width}x${height}: the pill brings the ask back`);
  }
  for (const word of ["TWINA", "TWINB"]) sessions[word] = await start(word);
  for (const [width, height, word] of [[390, 844, "TWINA"], [844, 390, "TWINB"]]) {
    await pp.setViewportSize({ width, height });
    await pp.goto(`${base}/`);
    await pp.evaluate((id) => { document.body.classList.add("composing"); location.hash = `#session=${id}`; }, sessions[word].id);
    const waits = await until("the pill shows", () => pp.evaluate((id) => state.attached === id && !document.querySelector("#decide-toggle").hidden, sessions[word].id), 10000).catch(() => false);
    const covered = await pp.evaluate(() => !document.querySelector("#decide").hidden);
    await pp.evaluate(() => document.body.classList.remove("composing"));
    const opens = await until("the pane opens", () => pp.evaluate(() => !document.querySelector("#decide").hidden), 3000).then(() => true, () => false);
    check(waits && !covered && opens, `phone ${width}x${height}: an ask waits behind its pill while you write, then opens (${JSON.stringify({ waits, covered, opens })})`);
  }
  await pp.setViewportSize({ width: 390, height: 844 });
  await pp.goto(`${base}/`);
  const grouped = await until("the twins group", () => pp.evaluate(() => document.querySelectorAll("#empty-attention .attn-group .attn-members li").length === 2), 20000).catch(() => false);
  check(grouped, "two sessions asking the same thing make one group card");
  await pp.goto(`${base}/#session=${sessions.TWINA.id}`);
  check(await openedFor(sessions.TWINA.name), "a grouped ask still shows in its own session's pane");
  await pp.locator("#decide .attn-ask > form textarea").fill("Rotate it");
  await pp.locator("#decide .attn-ask > form .attn-send").tap();
  await until("TWINA reply", () => received("TWINA").includes("Rotate it"), 10000).catch(() => {});
  await pp.evaluate(() => { location.hash = ""; });
  await pp.goto(`${base}/#session=${sessions.VICTIM.id}`);
  await pp.evaluate(() => attention.openQueue());
  const left = await until("only the unanswered twin is left", () => pp.evaluate(() => {
    const group = document.querySelector("#dlg-needs .attn-group");
    return group && group.querySelectorAll(".attn-members li").length === 1 ? group.querySelector(".attn-detail").textContent : null;
  }), 10000).catch(() => null);
  check(left === "twinb", `a twin answered in its pane leaves the group card (${JSON.stringify(left)})`);
  await pp.evaluate(() => document.querySelector("#dlg-needs").close());
  check(fields.length === 3 && fields.some((f) => f.covered.field > f.covered.bar) && fields.every((f) => f.shown.field <= f.shown.bar), `phone: a focused field scrolls above the sticky Next bar (${JSON.stringify(fields)})`);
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
