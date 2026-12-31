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
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-holds-e2e-"));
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
const raws = path.join(tmp, "raw");
fs.mkdirSync(raws);
const trustScreen = path.join(tmp, "trust.txt");
fs.writeFileSync(trustScreen, fs.readFileSync(path.join(root, "crates/flywheel-hub/detect/fixtures/claude-trust-narrow.txt"), "utf8").replace(/\n/g, "\r\n"));
fs.writeFileSync(
  path.join(bin, "claude"),
  `#!/bin/sh
case "$*" in
*trust-*)
  name=$(printf '%s' "$*" | grep -o 'trust-[0-9]*')
  cat "$TRUST_SCREEN"
  stty raw -echo
  exec cat > "$RAWS/$name.raw";;
esac
echo 'fake claude'
printf '> '
exec cat >/dev/null
`,
  { mode: 0o755 },
);
const screenOf = (name) => fs.readFileSync(path.join(root, `crates/flywheel-hub/detect/fixtures/${name}.txt`), "utf8").replace(/\n/g, "\r\n");
const menuScreen = path.join(tmp, "menu.txt");
fs.writeFileSync(menuScreen, screenOf("codex-rate-limit-switch"));
fs.writeFileSync(
  path.join(bin, "codex"),
  `#!/bin/sh
cat "$MENU_SCREEN"
stty raw -echo
dd bs=1 count=1 of="$RAWS/menu.raw" 2>/dev/null
printf '\\033[2J\\033[H\\342\\200\\272 \\r\\n\\r\\n  ? for shortcuts\\r\\n'
exec cat >> "$RAWS/menu.raw"
`,
  { mode: 0o755 },
);
const repo = path.join(tmp, "repo");
fs.mkdirSync(path.join(repo, ".git"), { recursive: true });
const state = path.join(tmp, "state");
const port = process.env.PORT ? Number(process.env.PORT) : 0;
let base = "";
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", String(port), "--no-flywheel"], {
  env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", CLAUDE_CONFIG_DIR: claudeConfig, FW_BIN: fw, RAWS: raws, TRUST_SCREEN: trustScreen, MENU_SCREEN: menuScreen },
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
  const lead = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "lead", cols: 100, rows: 30 });
  await api("PUT", `/api/sessions/${lead.id}/start-policy`, { policy: "ask" });
  for (const n of [1, 2, 3]) {
    const waiting = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: `w${n}`, prompt: `task ${n}`, opened_by: lead.id, cols: 100, rows: 30 });
    check(!!waiting.waiting, `start ${n} waits on the operator`);
  }

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);
  const desk = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await desk.newPage();
  await page.goto(`${base}/login?token=${token}`);
  await page.waitForURL(`${base}/`);
  await page.waitForSelector("#attention .attn-group", { timeout: 15000 }).catch(() => {});
  const shape = () =>
    page.evaluate(() => {
      const group = document.querySelector("#dlg-needs .attn-group");
      return {
        groups: document.querySelectorAll("#dlg-needs .attn-group").length,
        cause: group ? group.querySelector(".attn-name").textContent : null,
        kind: group ? group.querySelector(".attn-status").textContent : null,
        members: group ? group.querySelectorAll(".attn-members li").length : 0,
        startRows: document.querySelectorAll("#dlg-needs li[data-start]").length,
        count: document.querySelector("#dlg-needs .attn-count")?.textContent || "",
        buttons: group ? [...group.querySelectorAll(".attn-group-answer")].map((b) => b.textContent) : [],
      };
    });
  const folded = await page.evaluate(() => {
    const group = document.querySelector("#attention .attn-group");
    return group ? { members: group.querySelectorAll(".attn-members li").length, detail: group.querySelector(".attn-detail").textContent, height: group.getBoundingClientRect().height } : null;
  });
  check(folded && folded.members === 0 && folded.detail === "w1, w2, w3" && folded.height < 60, `desktop: the group is one folded row naming who (${JSON.stringify(folded)})`);
  await page.locator("#attention .attn-row.group").click();
  await page.waitForSelector("#dlg-needs[open] .attn-group", { timeout: 5000 }).catch(() => {});
  let s = await shape();
  check(s.groups === 1, "desktop: the folded row opens the Needs-you sheet on the group");
  check(s.groups === 1 && s.members === 3, `desktop: one group of 3 (${JSON.stringify(s)})`);
  check(s.cause === "start_session from lead" && s.kind === "approval", `desktop: the group names its cause and kind (${s.cause}, ${s.kind})`);
  check(s.startRows === 0, `desktop: grouped starts step aside (${s.startRows} rows)`);
  check(/3 in 1 group/.test(s.count), `desktop: the count says grouped (${s.count})`);
  check(s.buttons.join(",") === "Decline all,Approve all", `desktop: approve and decline all (${s.buttons})`);
  await page.screenshot({ path: path.join(out, "desktop-hold-group.png") });

  await page.locator("#dlg-needs .attn-members li", { hasText: "w3" }).locator("input[type=checkbox]").uncheck();
  check(await page.locator("#dlg-needs .attn-members li.out").count() === 1, "desktop: a member left out is struck through");
  await page.locator("#dlg-needs .attn-group-answer", { hasText: "Approve all" }).click();
  await page.waitForFunction(() => !document.querySelector("#dlg-needs .attn-group") && document.querySelectorAll("#dlg-needs li[data-start]").length === 1, null, { timeout: 15000 }).catch(() => {});
  s = await shape();
  check(s.groups === 0 && s.startRows === 1, `desktop: answered; the one left out is its own row (${JSON.stringify(s)})`);
  const listed = (await api("GET", "/api/sessions")).sessions.map((x) => x.name);
  check(listed.includes("w1") && listed.includes("w2") && !listed.includes("w3"), `w1 and w2 started, w3 not (${listed})`);
  const kept = (await api("GET", "/api/decisions?kind=awaiting_approval")).decisions;
  check(kept.length === 2 && kept.every((d) => d.answer === "approved" && d.batch && d.batch === kept[0].batch && d.by === "operator"),
    `decision record: 2 approved in one batch (${JSON.stringify(kept.map((d) => [d.answer, d.batch, d.by]))})`);
  await page.screenshot({ path: path.join(out, "desktop-hold-group-answered.png") });

  const lazyBefore = await page.evaluate(() => !!document.querySelector('script[src*="/assets/needs-flow.js"]'));
  const w3 = page.locator("#dlg-needs li[data-start]");
  await w3.locator(".attn-review").click();
  await page.waitForSelector("#dlg-successor[open]", { timeout: 10000 }).catch(() => {});
  const sheetShown = await page.evaluate(() => ({ open: document.querySelector("#dlg-successor").open, title: document.querySelector("#sc-title").textContent, from: document.querySelector("#sc-from").textContent }));
  check(!lazyBefore && sheetShown.open && sheetShown.title === "Start the requested session" && /asks to start a claude session/.test(sheetShown.from), `Review opens the start sheet from the lazily loaded module (${JSON.stringify(sheetShown)})`);
  await page.evaluate(() => document.querySelector("#dlg-successor").close());
  const byLogin = await page.evaluate(async () => {
    const asked = [];
    const answer = async (method, url) => {
      const query = new URL(url, location.origin).searchParams;
      if (url.startsWith("/api/models")) {
        asked.push(query.get("account"));
        const id = `opus-of-${query.get("account")}`;
        return { agents: [{ kind: "claude", models: [{ id, label: id }], refreshing: false }] };
      }
      const accounts = ["work", "home"].map((name) => ({ name, signed_in: true }));
      return { agents: [{ kind: "claude", supported: true, accounts }], accounts };
    };
    const ctx = { $: (at) => document.querySelector(at), api: answer, machinePrefix: () => "" };
    const settled = async (ready) => {
      for (let i = 0; i < 100 && !ready(); i++) await new Promise((r) => setTimeout(r, 50));
    };
    const models = () => [...ctx.$("#sc-model").options].map((o) => o.value).filter((id) => id && id !== "...");
    const flow = window.FwHubNeedsFlow({ el, ctx });
    flow.review({ id: "s", name: "old", kind: "claude", account: "work" }, { id: "h", prompt: "go on" }, false);
    const login = ctx.$("#sc-account");
    await settled(() => !login.disabled && models().includes("opus-of-work"));
    const before = models();
    login.value = "home";
    login.dispatchEvent(new Event("change"));
    await settled(() => models().includes("opus-of-home"));
    const after = models();
    ctx.$("#dlg-successor").close();
    return { asked, before, after };
  });
  check(byLogin.before.join() === "opus-of-work" && byLogin.after.join() === "opus-of-home", `handoff sheet: another login lists its own models (${JSON.stringify(byLogin)})`);
  const cold = await desk.newPage();
  const deletes = [];
  cold.on("request", (r) => {
    if (r.method() === "DELETE" && /\/starts\//.test(r.url())) deletes.push(r.url());
  });
  await cold.route(/\/assets\/needs-flow\./, async (route) => {
    await sleep(1500);
    await route.continue();
  });
  await cold.goto(`${base}/`);
  await cold.waitForSelector("#attention .attn-row", { timeout: 15000 }).catch(() => {});
  await cold.evaluate(() => attention.openQueue());
  const coldW3 = cold.locator("#dlg-needs li[data-start] .attn-dismiss");
  await coldW3.waitFor({ timeout: 10000 }).catch(() => {});
  await coldW3.dblclick();
  const busy = await cold.evaluate(() => ({ disabled: document.querySelector("#dlg-needs li[data-start] .attn-dismiss")?.disabled, loaded: !!window.FwHubNeedsFlow }));
  await cold.waitForSelector("#dlg-confirm[open]", { timeout: 10000 }).catch(() => {});
  await cold.locator("#confirm-ok").click();
  await until("the decline request is sent", () => deletes.length >= 1, 15000).catch(() => {});
  await cold.waitForFunction(() => !document.querySelector("#dlg-needs li[data-start]"), null, { timeout: 15000 }).catch(() => {});
  check(busy.disabled && !busy.loaded && deletes.length === 1, `a double click on Decline during a cold module load sends one request (${JSON.stringify({ ...busy, deletes: deletes.length })})`);
  await cold.close();
  const declined = await page.waitForFunction(() => !document.querySelector("#dlg-needs li[data-start]"), null, { timeout: 15000 }).then(() => true, () => false);
  const after = (await api("GET", "/api/sessions")).sessions.map((x) => x.name);
  check(declined && !after.includes("w3"), `Decline asks, then drops the start request (${after})`);

  for (const n of [4, 5, 6]) {
    await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: `w${n}`, prompt: `task ${n}`, opened_by: lead.id, cols: 100, rows: 30 });
  }
  const phone = await browser.newContext({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });
  const pp = await phone.newPage();
  await pp.goto(`${base}/login?token=${token}`);
  await pp.waitForURL(`${base}/`);
  await pp.waitForSelector("#empty-attention .attn-group, #attention .attn-group", { timeout: 15000 }).catch(() => {});
  const fit = await pp.evaluate(() => {
    const group = [...document.querySelectorAll(".attn-group")].find((g) => {
      const r = g.getBoundingClientRect();
      return r.width > 0 && r.left >= 0 && r.top < window.innerHeight;
    });
    if (!group) return null;
    const r = group.getBoundingClientRect();
    const over = [...group.querySelectorAll("*")].filter((n) => n.getBoundingClientRect().right > window.innerWidth + 1).length;
    const buttons = [...group.querySelectorAll(".attn-group-answer")].map((b) => b.getBoundingClientRect().height);
    const texts = [...group.querySelectorAll(".attn-member")].map((m) => m.textContent);
    return { members: group.querySelectorAll(".attn-members li").length, right: r.right, over, buttons, texts };
  });
  check(fit && fit.members === 3 && fit.over === 0 && fit.right <= 391, `phone: the group of 3 fits the screen (${JSON.stringify(fit)})`);
  check(fit && fit.buttons.every((h) => h >= 44), `phone: group buttons are tap-sized (${fit && fit.buttons})`);
  check(fit && fit.texts.every((t) => /^"w\d": task \d$/.test(t)), `phone: members say what each starts, once (${fit && JSON.stringify(fit.texts)})`);
  await pp.screenshot({ path: path.join(out, "phone-hold-group.png") });

  for (const n of [1, 2]) {
    await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: `t${n}`, prompt: `trust-${n}`, cols: 100, rows: 30 });
  }
  const yesAll = "#dlg-needs .attn-group-answer:text('Yes to all (once)')";
  await page.evaluate(() => attention.openQueue());
  const offered = await page.waitForSelector(yesAll, { timeout: 20000 }).then(() => true, () => false);
  if (offered) await page.locator(yesAll).click();
  const raw = (n) => {
    try {
      return fs.readFileSync(path.join(raws, `trust-${n}.raw`), "utf8");
    } catch {
      return "";
    }
  };
  const typed = [];
  await until("both prompts are typed", () => raw(1) && raw(2)).catch(() => {});
  typed.push(raw(1), raw(2));
  const trusted = (await api("GET", "/api/decisions?kind=permission")).decisions;
  check(
    offered && typed.every((t) => t === "\x1b[B\r") && trusted.length === 2 && trusted.every((d) => d.answer === "yes (once)" && d.batch && d.batch === trusted[0].batch),
    `Yes to all (once) moves every grouped folder-trust prompt from No to Yes and confirms (${JSON.stringify({ offered, typed, decisions: trusted.map((d) => [d.answer, d.batch]) })})`,
  );

  const menu = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "codex", name: "m1", cols: 100, rows: 30 });
  await page.evaluate(() => attention.openQueue());
  const card = (root) => `${root} li:has(.attn-menu-asks)`;
  await page.waitForSelector(card("#dlg-needs"), { timeout: 20000 }).catch(() => {});
  const asked = await page.locator(card("#dlg-needs")).first().evaluate((li) => ({
    asks: li.querySelector(".attn-menu-asks").textContent,
    options: [...li.querySelectorAll(".attn-option")].map((b) => b.textContent),
  })).catch(() => null);
  check(
    asked && /Approaching rate limits/.test(asked.asks) && asked.options.join("|") === "Switch to gpt-6-luna|Keep current model|Keep current model (never show again)",
    `a menu Codex opened by itself asks in Needs you with its own choices (${JSON.stringify(asked)})`,
  );
  await page.screenshot({ path: path.join(out, "desktop-menu.png") });
  const chosen = pp.locator(".attn-menu-asks + .attn-options .attn-option:visible", { hasText: /^Keep current model$/ }).first();
  await chosen.waitFor({ timeout: 15000 }).catch(() => {});
  const phoneCard = await chosen.evaluate((b) => {
    const li = b.closest("li");
    const over = [...li.querySelectorAll("*")].filter((n) => n.getBoundingClientRect().right > window.innerWidth + 1).length;
    return { heights: [...li.querySelectorAll(".attn-option")].map((x) => x.getBoundingClientRect().height), over };
  }).catch(() => null);
  check(phoneCard && phoneCard.over === 0 && phoneCard.heights.every((h) => h >= 44), `phone: the choices fit and are tap-sized (${JSON.stringify(phoneCard)})`);
  await pp.screenshot({ path: path.join(out, "phone-menu.png") });
  await chosen.tap({ timeout: 5000 }).catch(() => {});
  const menuRaw = () => {
    try {
      return fs.readFileSync(path.join(raws, "menu.raw"), "utf8");
    } catch {
      return "";
    }
  };
  await until("the choice is typed", () => menuRaw()).catch(() => {});
  const gone = await page.waitForFunction(() => !document.querySelector("#dlg-needs .attn-menu-asks"), null, { timeout: 15000 }).then(() => true, () => false);
  check(menuRaw() === "2" && gone, `a tap on a choice types only its number and the card goes (${JSON.stringify({ typed: menuRaw(), gone })})`);
  await api("DELETE", `/api/sessions/${menu.id}`).catch(() => {});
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
