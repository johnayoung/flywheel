import { execFileSync, spawn } from "node:child_process";
import { createRequire } from "node:module";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { guardPages } from "./lib/guard.mjs";
import { booted, hubListening, screenShows } from "./lib/hub.mjs";
import { until } from "./lib/wait.mjs";

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT || "playwright");

const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../../..");
const fw = process.env.FW || path.join(root, "target/debug/fw");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}


const SETTLE_MS = 60000;

const GLYPHS = fs.readFileSync(path.join(root, "crates/flywheel-hub/tests/fixtures/claude-glyphs.txt"), "utf8")
  .split("\n").filter((l) => l.startsWith("U+")).map((l) => parseInt(l.slice(2).split(" ")[0], 16))
  .filter((cp) => cp !== 0xa0);
const ABSENT = [0x4e2d, 0x1f916, 0x0436];
async function glyphChecks(page, label) {
  const { stack, vendored, missing, caught, probes } = await page.evaluate(async ({ cps, absent }) => {
    const rows = document.querySelector(".xterm-rows");
    const stack = getComputedStyle(rows).fontFamily;
    const vendored = stack.split(",").map((f) => f.trim()).filter((f) => /^"?FW /.test(f)).join(", ");
    const live = [...new Set(rows.textContent)].filter((ch) => ch.codePointAt(0) > 0x7f && ch !== "\u00a0");
    const probes = [...new Set([...cps.map((cp) => String.fromCodePoint(cp)), ...live])];
    const all = probes.join("") + absent.map((cp) => String.fromCodePoint(cp)).join("");
    await document.fonts.load(`24px ${vendored}`, all);
    await document.fonts.ready;
    const canvas = document.createElement("canvas");
    canvas.width = 48;
    canvas.height = 40;
    const g = canvas.getContext("2d", { willReadFrequently: true });
    const draw = (font, ch) => {
      g.font = `24px ${font}`;
      g.clearRect(0, 0, 48, 40);
      g.fillText(ch, 4, 30);
      return g.getImageData(0, 0, 48, 40).data.join(",");
    };
    const notdef = draw(vendored, "\u0378");
    const lacks = (ch) =>
      draw(vendored, ch) === notdef ||
      ["serif", "monospace"].every((ref) => draw(`${vendored}, ${ref}`, ch) === draw(ref, ch));
    const hex = (ch) => `U+${ch.codePointAt(0).toString(16).toUpperCase()}`;
    return {
      stack,
      vendored,
      missing: probes.filter(lacks).map(hex),
      caught: absent.map((cp) => String.fromCodePoint(cp)).filter(lacks).length,
      probes: probes.length,
    };
  }, { cps: GLYPHS, absent: ABSENT });
  check(stack.includes('"FW Symbols"'), `${label}: the terminal falls back to the vendored symbols (${stack})`);
  check(caught === ABSENT.length, `${label}: the glyph check sees a character no vendored font has (${caught}/${ABSENT.length})`);
  check(!missing.length, `${label}: all ${probes} characters (${GLYPHS.length} Claude Code + live rows) drawn by ${vendored} (missing ${JSON.stringify(missing)})`);
}

async function listHeadClear(page) {
  return page.evaluate(() => {
    const bad = [];
    const head = document.querySelector(".list-head");
    if (!head || head.offsetParent === null) return bad;
    const tools = [...head.querySelectorAll("#list-tools button, #list-new")]
      .filter((b) => getComputedStyle(b.closest("#list-tools") || b).opacity !== "0")
      .map((b) => b.getBoundingClientRect());
    for (const sel of [".ws-count", "#list-title"]) {
      const n = head.querySelector(sel);
      if (!n || n.offsetParent === null) continue;
      const r = n.getBoundingClientRect();
      if (sel === ".ws-count" && n.scrollWidth > n.clientWidth + 1) bad.push(`${sel} clipped`);
      for (const t of tools) {
        if (t.left < r.right - 0.5 && t.right > r.left + 0.5 && t.top < r.bottom - 0.5 && t.bottom > r.top + 0.5) bad.push(`${sel} "${n.textContent}" under a tool`);
      }
    }
    return bad;
  });
}

async function exactTextChecks(page, label, selectors) {
  const styles = await page.evaluate((sels) => sels.map((sel) => {
    const node = document.querySelector(sel);
    if (!node) return [sel, null];
    const cs = getComputedStyle(node);
    return [sel, `${cs.fontVariantLigatures} ${cs.fontFeatureSettings}`];
  }), selectors);
  const loose = styles.filter(([, style]) => !style || !/^none\b/.test(style) || !/"calt" 0/.test(style) || !/"liga" 0/.test(style));
  check(!loose.length, `${label}: no ligatures or contextual forms in ${selectors.join(" ")} (${JSON.stringify(loose)})`);
  if (!selectors.includes(".xterm-rows")) return;
  const probe = async (features) => {
    await page.evaluate((f) => {
      const cs = getComputedStyle(document.querySelector(".xterm-rows"));
      const span = document.createElement("span");
      span.id = "e2e-ticks";
      span.textContent = "x```-> != y";
      span.style.cssText = `position:fixed;left:0;top:0;z-index:2147483647;display:inline-block;line-height:1.2;padding:4px;background:#000;color:#fff;font-size:28px;font-family:${cs.fontFamily}`;
      span.style.fontVariantLigatures = f ? "normal" : cs.fontVariantLigatures;
      span.style.fontFeatureSettings = f || cs.fontFeatureSettings;
      document.body.append(span);
    }, features);
    const shot = await page.locator("#e2e-ticks").screenshot();
    await page.evaluate(() => document.getElementById("e2e-ticks").remove());
    return shot.toString("base64");
  };
  const shown = await probe(null);
  const off = await probe('"calt" 0, "liga" 0');
  const on = await probe('"calt" 1, "liga" 1');
  check(on !== off, `${label}: JetBrains Mono's ligatures change "->" (the check can see them)`);
  check(shown === off, `${label}: the terminal draws "\`\`\`-> !=" character by character`);
}

async function drawerChecks(page, label, phone) {
  const boxes = {};
  for (const which of ["commands", "review", "queue", "flywheel"]) {
    await page.evaluate((w) => {
      if (w === "commands") commands.toggle(true);
      if (w === "review") review.open(state.attached);
      if (w === "queue") promptQueue.open(state.attached);
      if (w === "flywheel") {
        const s = sessionById(state.attached);
        flywheel.open(s.cwd || "/", s.workspace_id);
      }
    }, which);
    await page.waitForSelector(`#${which}:not([hidden])`, { timeout: 5000 }).catch(() => {});
    await page.waitForTimeout(600);
    const before = await page.evaluate((w) => {
      const r = document.getElementById(w).getBoundingClientRect();
      return [r.left, r.top, r.right, r.bottom].map(Math.round);
    }, which);
    await page.evaluate(() => {
      for (let i = 0; i < 2; i++) commands.toast(`drawer toast ${i}, long enough to wrap on a phone`, { timeout: 0 });
    });
    await page.waitForTimeout(400);
    const r = await page.evaluate(({ w, phone }) => {
      const d = document.getElementById(w);
      if (d.hidden) return { open: false, bad: ["did not open"] };
      const box = d.getBoundingClientRect();
      const toasts = [...document.querySelectorAll(".toast")].map((t) => t.getBoundingClientRect()).filter((t) => t.width);
      const bad = [];
      if (!toasts.length) bad.push("no toast shown");
      for (const t of toasts) {
        const hit = document.elementFromPoint(t.left + t.width / 2, t.top + t.height / 2);
        if (!hit || !hit.closest(".toast")) bad.push(`toast under ${hit ? hit.id || hit.className : "nothing"}`);
      }
      for (const part of d.children) {
        const p = part.getBoundingClientRect();
        if (!p.width || !p.height) continue;
        for (const t of toasts) {
          if (p.left < t.right && p.right > t.left && p.top < t.bottom && p.bottom > t.top + 1) bad.push(`${part.id || part.className} under a toast`);
        }
      }
      if (phone) {
        if (Math.round(box.left) !== 0 || Math.round(box.top) !== 0 || Math.round(box.right) !== innerWidth || Math.round(box.bottom) !== innerHeight) {
          bad.push(`not full screen ${JSON.stringify([box.left, box.top, box.right, box.bottom].map(Math.round))}`);
        }
        let peeks = 0;
        for (let y = 0; y < innerHeight; y += 3) for (let x = 0; x < innerWidth; x += 3) {
          const e = document.elementFromPoint(x, y);
          if (e && e.closest("#terminal, #keybar, #term-header")) peeks += 1;
        }
        if (peeks) bad.push(`terminal or key bar shows at ${peeks} points`);
      }
      return { open: true, box: [box.left, box.top, box.right, box.bottom].map(Math.round), bad };
    }, { w: which, phone });
    await page.screenshot({ path: path.join(out, `${label}-drawer-${which}-toast.png`) });
    if (which === "commands") {
      const fit = await page.evaluate(() => [...document.querySelectorAll("#commands .cmd-field select")].map((select) => {
        const cs = getComputedStyle(select);
        const g = document.createElement("canvas").getContext("2d");
        g.font = `${cs.fontWeight} ${cs.fontSize} ${cs.fontFamily}`;
        const text = select.selectedOptions[0] ? select.selectedOptions[0].textContent : "";
        const room = select.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight) - 20;
        return { id: select.id, text, fits: g.measureText(text).width <= room };
      }));
      const target = fit.find((f) => f.id === "cmd-target");
      check(target && target.fits, `${label}: the commands drawer's send-to choice is shown whole (${JSON.stringify(target)})`);
      if (phone) {
        const hint = await page.evaluate(() => document.querySelector("#commands").textContent);
        check(!/\bAlt\b|Ctrl|⌘/.test(hint), `${label}: the commands drawer names no keyboard shortcut on a phone`);
      }
    }
    const after = await page.evaluate(async (w) => {
      for (const n of [...document.querySelectorAll("#toasts .toast")]) n.remove();
      await new Promise((res) => setTimeout(res, 300));
      const d = document.getElementById(w);
      return { pad: getComputedStyle(d).paddingBottom, docked: d.classList.contains("toast-docked") };
    }, which);
    const kept = JSON.stringify(before) === JSON.stringify(r.box);
    check(r.open && r.bad.length === 0 && kept && !after.docked, `${label}: a toast over the ${which} drawer is on top and covers none of it; the drawer keeps its box (${JSON.stringify({ ...r, before, after })})`);
    boxes[which] = r.box;
    await page.evaluate(() => closeOverlays(""));
    await page.waitForTimeout(300);
  }
  if (!phone) {
    const all = Object.values(boxes).map((b) => JSON.stringify(b));
    check(all.every((b) => b === all[0]), `desktop: every drawer has one width and one edge (${JSON.stringify(boxes)})`);
  }
}

const bin = path.join(tmp, "bin");
fs.mkdirSync(bin);
const claudeConfig = path.join(tmp, "claude-config");
fs.mkdirSync(path.join(claudeConfig, "projects", "e2e"), { recursive: true });
fs.writeFileSync(path.join(bin, "claude"), `#!/bin/sh
prompt=""
for a in "$@"; do prompt="$a"; done
case "$prompt" in
*polish*)
  id=""
  for a in "$@"; do [ "$prev" = "--session-id" ] && id="$a"; prev="$a"; done
  printf '%s\\n' '{"type":"assistant","uuid":"u1","timestamp":"2026-11-03T10:00:00.000Z","message":{"id":"m1","model":"claude-sonnet-5-5","role":"assistant","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":40000}}}' > "$CLAUDE_CONFIG_DIR/projects/e2e/$id.jsonl"
  "$FW_BIN" hub report --source claude --event Notification --detail permission_prompt </dev/null >/dev/null 2>&1
  ;;
*"do it"*)
  "$FW_BIN" hub report --source claude --event Stop </dev/null >/dev/null 2>&1
  ;;
esac
echo 'fake claude'
printf '> '
# Typed "e2e-go" / "e2e-stop": a turn starts / finishes (seen-on-view);
# "e2e-bg": a turn ends leaving a subagent running, "e2e-bgend" ends it;
# "e2e-give TO OWNER": its give_session tool call; "e2e-mcp TOOL {ARGS}": any.
while IFS= read -r line; do
  case "$line" in
  *e2e-mcp*)
    set -- $line
    args=$(printf '%s' "$line" | sed 's/^[^{]*//')
    hub=$(sed -n 's/.*"listen": *"\\([^"]*\\)".*/\\1/p' "$FW_E2E_STATE/server.json")
    curl -s -o /dev/null "http://$hub/api/telemetry/mcp" -H "x-flywheel-session: $FLYWHEEL_HUB_SESSION" \
      -H "x-flywheel-secret: $FLYWHEEL_HUB_REPORT_SECRET" -H 'content-type: application/json' \
      -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"'"$2"'","arguments":'"$args"'}}' ;;
  *e2e-give*)
    set -- $line
    hub=$(sed -n 's/.*"listen": *"\\([^"]*\\)".*/\\1/p' "$FW_E2E_STATE/server.json")
    curl -s -o /dev/null "http://$hub/api/telemetry/mcp" -H "x-flywheel-session: $FLYWHEEL_HUB_SESSION" \
      -H "x-flywheel-secret: $FLYWHEEL_HUB_REPORT_SECRET" -H 'content-type: application/json' \
      -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"give_session","arguments":{"to":"'"$2"'","owner":"'"$3"'"}}}' ;;
  *e2e-bgend*) printf '{"agent_id":"ag-e2e"}' | "$FW_BIN" hub report --source claude --event SubagentStop --stdin >/dev/null 2>&1 ;;
  *e2e-bg*)
    "$FW_BIN" hub report --source claude --event UserPromptSubmit </dev/null >/dev/null 2>&1
    printf '{"agent_id":"ag-e2e","agent_type":"general-purpose"}' | "$FW_BIN" hub report --source claude --event SubagentStart --stdin >/dev/null 2>&1
    "$FW_BIN" hub report --source claude --event Stop </dev/null >/dev/null 2>&1 ;;
  *e2e-go*) "$FW_BIN" hub report --source claude --event UserPromptSubmit </dev/null >/dev/null 2>&1 ;;
  *e2e-stop*) "$FW_BIN" hub report --source claude --event Stop </dev/null >/dev/null 2>&1 ;;
  esac
  printf '%s\n' "$line"
done
`, { mode: 0o755 });
const repo = path.join(tmp, "repo");
fs.mkdirSync(path.join(repo, ".git"), { recursive: true });
const state = path.join(tmp, "state");

const port = process.env.PORT ? Number(process.env.PORT) : 0;
let base = "";
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", String(port), "--no-flywheel"], {
  env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", CLAUDE_CONFIG_DIR: claudeConfig, FW_BIN: fw, FW_E2E_STATE: state },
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
  const sids = [];
  for (const kind of ["claude", "shell", "shell"]) {
    const s = await api("POST", "/api/sessions", { workspace_id: ws.id, kind, cols: 100, rows: 30 });
    sids.push(s.id);
  }
  const pane = (id, session) => ({ type: "pane", id, session });
  const split = (dir, ratio, a, b) => ({ type: "split", dir, ratio, a, b });
  await api("PUT", `/api/workspaces/${ws.id}/layout`, {
    rev: 0,
    tabs: [
      { id: "t1", name: "agents", root: split("right", 0.5, pane("p1", sids[0]), split("down", 0.6, pane("p2", sids[1]), pane("p3", sids[2]))) },
      { id: "t2", name: "logs", root: pane("p4", sids[0]) },
    ],
  });

  const repo2 = path.join(tmp, "repo2");
  fs.mkdirSync(path.join(repo2, ".git"), { recursive: true });
  const ws2 = await api("POST", "/api/workspaces", { name: "e2e-two", folders: [repo2] });
  const other = await api("POST", "/api/sessions", { workspace_id: ws2.id, kind: "shell", cols: 100, rows: 30 });
  await api("PUT", `/api/workspaces/${ws2.id}/layout`, { rev: 0, tabs: [{ id: "w1", name: "main", root: pane("q1", other.id) }] });

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);

  const desk = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await desk.newPage();
  await page.goto(`${base}/login?token=${token}`);
  await page.waitForURL(`${base}/`);
  await page.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  const stage = () => page.evaluate(() => {
    const host = document.querySelector("#terminal");
    const panes = [...host.querySelectorAll(".pane")];
    return {
      panes: panes.length,
      terms: host.querySelectorAll(".pane .xterm").length,
      tabs: document.querySelectorAll(".tab-list [role=tab]").length,
      floored: host.querySelectorAll(".pane-term.floored").length,
      empty: !document.querySelector("#empty").hidden,
    };
  });
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane .xterm").length === 3, null, { timeout: SETTLE_MS });
  let s = await stage();
  check(s.panes === 3 && s.terms === 3, `desktop: 3 live panes (${s.panes}/${s.terms})`);
  check(s.tabs === 2, `desktop: 2 tabs (${s.tabs})`);
  check(!s.empty, "desktop: no empty hero with a saved layout");
  check(s.floored === 0, "desktop: no pane held at the phone row floor");
  await glyphChecks(page, "desktop");
  await exactTextChecks(page, "desktop", [".xterm-rows", "#cmd-list", "#tx-body", "#ho-text"]);
  const nameFaces = await page.evaluate(() => ["#rail-tiles .rail-initials", ".session-name", ".crumb-session", ".crumb-ws", ".pane-name", ".tab-list [role=tab]", "#rv-title", "#q-title", "#tx-title"]
    .map((sel) => [sel, document.querySelector(sel) && getComputedStyle(document.querySelector(sel)).fontFamily]));
  const displayed = nameFaces.filter(([, face]) => !face || !/^"FW (Mono|Term)"/.test(face));
  check(!displayed.length, `desktop: names in the UI mono (${JSON.stringify(displayed)})`);
  await page.waitForTimeout(800);
  const prompts = await page.evaluate(() => [...document.querySelectorAll("#terminal .pane-term")].map((host) => {
    const xt = host.querySelector(".xterm");
    const a = host.getBoundingClientRect();
    const b = xt.getBoundingClientRect();
    return b.top >= a.top - 1;
  }));
  check(prompts.every(Boolean), `desktop: every terminal's top row is inside its pane (${prompts})`);
  const ring = await page.evaluate(() => {
    const dots = [...document.querySelectorAll(".pane-head .dot")];
    return Math.max(0, ...dots.map((d) => parseFloat(getComputedStyle(d, "::after").width) || 0));
  });
  check(ring < 20, `desktop: status ring stays dot-sized (${ring}px)`);
  await page.screenshot({ path: path.join(out, "desktop-3-panes.png") });

  await page.locator('#terminal .pane[data-pane="p2"] .xterm').click();
  const tabsBefore = await page.evaluate(() => document.querySelectorAll(".tab-list [role=tab]").length);
  await page.keyboard.press("Alt+\\");
  await page.waitForTimeout(1500);
  let narrow = await page.evaluate(() => ({
    tabs: document.querySelectorAll(".tab-list [role=tab]").length,
    toast: [...document.querySelectorAll(".toast")].map((t) => t.textContent).join(" "),
  }));
  check(narrow.tabs === tabsBefore + 1 && /No room to split/.test(narrow.toast), `desktop: no split below the minimum pane size (${JSON.stringify(narrow)})`);
  const extra = await page.evaluate(() => /#session=([0-9a-f]+)/.exec(location.hash)?.[1]);
  await page.keyboard.press("Alt+x");
  await page.waitForTimeout(800);
  if (extra && !sids.includes(extra)) await api("DELETE", `/api/sessions/${extra}`);
  await page.locator(".tab-list [role=tab]", { hasText: "agents" }).click();
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane").length === 3);

  await page.locator('#terminal .pane[data-pane="p1"] .xterm').click();
  await page.keyboard.press("Alt+z");
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane").length === 1);
  const parkedOnStage = await page.evaluate(() => document.querySelector("#pane-park").children.length);
  check(parkedOnStage === 2, `desktop: zoom parks the other 2 panes (${parkedOnStage})`);
  await page.keyboard.press("Alt+z");
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane").length === 3);

  const header = () => page.evaluate(() => ({
    crumb: document.querySelector("#crumb-session").textContent,
    ws: document.querySelector("#crumb-workspace").textContent,
    panes: document.querySelectorAll("#terminal .pane .xterm").length,
  }));
  const jumps = [];
  for (const key of ["Alt+4", "Alt+1", "Alt+4", "Alt+2", "Alt+4", "Alt+1"]) {
    await page.keyboard.press(key);
    await page.waitForTimeout(600);
    const h = await header();
    const want = key === "Alt+4" ? h.ws === "e2e-two" && h.panes === 1 : h.ws === "e2e" && h.panes === 3;
    if (!want || /Empty pane/.test(h.crumb)) jumps.push(`${key}: ${JSON.stringify(h)}`);
  }
  await page.locator(`#rail-tiles .rail-tile[data-id="${ws2.id}"]`).click();
  await page.locator(`#workspaces .session[data-id="${other.id}"]`).click();
  await page.waitForTimeout(600);
  const clicked = await header();
  if (clicked.ws !== "e2e-two" || clicked.panes !== 1) jumps.push(`sidebar: ${JSON.stringify(clicked)}`);
  check(jumps.length === 0, `desktop: jumping between workspaces shows their panes (${jumps.join("; ")})`);
  await page.keyboard.press("Alt+1");
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane .xterm").length === 3, null, { timeout: SETTLE_MS });

  await page.reload();
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane .xterm").length === 3, null, { timeout: SETTLE_MS });
  s = await stage();
  check(s.panes === 3 && s.tabs === 2, `desktop: reload restores 3 panes + 2 tabs (${s.panes}/${s.tabs})`);
  await page.locator(".tab-list [role=tab]", { hasText: "logs" }).click();
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane").length === 1);
  check(true, "desktop: switching to tab 'logs' shows its 1 pane");
  await page.screenshot({ path: path.join(out, "desktop-tab-logs.png") });
  await page.locator(".tab-list [role=tab]", { hasText: "agents" }).click();
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane").length === 3);

  await page.locator('#terminal .pane[data-pane="p2"] .xterm').click();
  await page.keyboard.press("Alt+z");
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane").length === 1);
  const small = await browser.newContext({ viewport: { width: 1100, height: 700 } });
  const sp = await small.newPage();
  await sp.goto(`${base}/login?token=${token}#session=${sids[0]}`);
  await sp.waitForFunction(() => document.querySelectorAll("#terminal .pane .xterm").length === 3, null, { timeout: SETTLE_MS });
  await sp.waitForFunction(() => !!document.querySelector('#terminal .pane[data-pane="p2"] .pane-term.following'), null, { timeout: SETTLE_MS })
    .then(() => check(true, "second browser: sh 2 follows the other viewer's size"), () => check(false, "second browser: sh 2 follows the other viewer's size"));
  await sp.waitForTimeout(500);
  const follow = await sp.evaluate(() => {
    const host = document.querySelector('#terminal .pane[data-pane="p2"] .pane-term');
    const cursor = host.querySelector(".xterm-helper-textarea").getBoundingClientRect();
    const box = host.getBoundingClientRect();
    return { inView: cursor.top >= box.top - 1 && cursor.top < box.bottom, cls: host.className };
  });
  check(follow.inView, `second browser: the following pane's cursor row is in view (${follow.cls})`);
  const heads = await sp.evaluate(() => [...document.querySelectorAll("#terminal .pane")].map((p) => {
    const name = p.querySelector(".pane-name");
    const tools = p.querySelector(".pane-tools");
    const box = p.getBoundingClientRect();
    return { name: name ? name.getBoundingClientRect().width : 0, toolsIn: tools ? tools.getBoundingClientRect().right <= box.right + 1 : true };
  }));
  check(heads.every((h) => h.name >= 20 && h.toolsIn), `second browser: title bars keep names and tools inside (${JSON.stringify(heads)})`);
  await sp.screenshot({ path: path.join(out, "desktop-second-viewer.png") });
  await small.close();
  await page.keyboard.press("Alt+z");
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane").length === 3);

  await page.keyboard.press("Alt+t");
  await page.waitForFunction(() => document.querySelectorAll(".tab-list [role=tab]").length === 3, null, { timeout: SETTLE_MS });
  await page.waitForFunction(() => document.querySelector("#empty-title").textContent === "Empty pane.", null, { timeout: SETTLE_MS })
    .then(() => check(true, "desktop: a new tab offers this workspace's sessions"), () => check(false, "desktop: a new tab offers this workspace's sessions"));
  const offered = await page.locator("#empty-actions button").count();
  check(offered === 4, `desktop: New shell + 3 sessions offered (${offered})`);
  const lastShell = (await api("GET", `/api/sessions/${sids[2]}`)).name;
  await page.locator("#empty-actions button", { hasText: lastShell }).click();
  await page.waitForFunction(() => document.querySelectorAll("#terminal .pane .xterm").length === 1 && document.querySelector("#empty").hidden, null, { timeout: SETTLE_MS })
    .then(() => check(true, "desktop: picking one shows it in the new tab"), () => check(false, "desktop: picking one shows it in the new tab"));
  await page.screenshot({ path: path.join(out, "desktop-new-tab.png") });

  await page.setViewportSize({ width: 390, height: 844 });
  await page.waitForTimeout(500);
  const narrowed = await page.evaluate(() => ({
    empty: !document.querySelector("#empty").hidden,
    panes: document.querySelectorAll("#terminal .pane .xterm").length,
  }));
  check(!narrowed.empty && narrowed.panes === 1, `desktop -> phone width keeps a session on screen (${JSON.stringify(narrowed)})`);
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.waitForTimeout(500);
  const widened = await page.evaluate(() => document.querySelectorAll("#terminal .pane .xterm").length);
  check(widened >= 1, `phone -> desktop width restores the layout (${widened} panes)`);
  await desk.close();

  const repo3 = path.join(tmp, "code", "a-really-quite-long-repository-directory-name-to-see-truncation");
  fs.mkdirSync(repo3, { recursive: true });
  const git = (...args) => execFileSync("git", ["-C", repo3, ...args], {
    stdio: "ignore",
    env: { ...process.env, GIT_AUTHOR_NAME: "e2e", GIT_AUTHOR_EMAIL: "e2e@example.invalid", GIT_COMMITTER_NAME: "e2e", GIT_COMMITTER_EMAIL: "e2e@example.invalid" },
  });
  git("init", "-q", "-b", "main");
  fs.writeFileSync(path.join(repo3, "README"), "e2e\n");
  git("add", "README");
  git("commit", "-qm", "init");
  const ws3 = await api("POST", "/api/workspaces", { name: "polish", folders: [repo3] });
  const task = "another-deliberately-long-task-name-for-the-path-check";
  const agent = await api("POST", "/api/sessions", { workspace_id: ws3.id, kind: "claude", prompt: "polish", worktree: { task }, cols: 100, rows: 30 });
  const repo4 = path.join(tmp, "code", "fanned");
  fs.mkdirSync(repo4, { recursive: true });
  for (const args of [["init", "-q", "-b", "main"], ["commit", "-q", "--allow-empty", "-m", "init"]]) {
    execFileSync("git", ["-C", repo4, ...args], {
      stdio: "ignore",
      env: { ...process.env, GIT_AUTHOR_NAME: "e2e", GIT_AUTHOR_EMAIL: "e2e@example.invalid", GIT_COMMITTER_NAME: "e2e", GIT_COMMITTER_EMAIL: "e2e@example.invalid" },
    });
  }
  const ws4 = await api("POST", "/api/workspaces", { name: "fanned", folders: [repo4] });
  const fo = await api("POST", "/api/fanouts", { workspace_id: ws4.id, prompt: "do it", candidates: [{ kind: "claude" }, { kind: "claude" }], graders: ["true"] });
  const pol = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const pp = await pol.newPage();
  await pp.goto(`${base}/login?token=${token}#session=${agent.id}`);
  await pp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  await pp.waitForFunction(() => !document.querySelector("#crumb-why").hidden && !document.querySelector("#meter-usage").hidden, null, { timeout: SETTLE_MS })
    .catch(() => {});
  const candidates = new Set(fo.candidates.map((c) => c.session_id));
  await until("the fanout is graded", async () => {
    const f = (await api("GET", "/api/fanouts")).fanouts.find((x) => x.id === fo.id);
    return f && f.graded_at && f.candidates.every((c) => c.verdict && c.verdict !== "ungraded");
  }, 20000, 200).catch(() => {});
  await pp.waitForFunction((ids) => ids.every((id) => {
    const s = state.sessions.find((x) => x.id === id);
    return s && agentStatus(s)?.status === "done";
  }), [...candidates], { timeout: 15000 }).catch(() => {});
  await pp.waitForFunction((ws) => [...document.querySelectorAll("#attention .attn-row.fo .attn-ws")].some((n) => n.textContent === ws), "fanned", { timeout: 10000 }).catch(() => {});
  const agree = await pp.evaluate(({ ws, ids }) => {
    const rows = [...document.querySelectorAll("#attention .attn-row")];
    const here = rows.filter((r) => r.querySelector(".attn-ws")?.textContent === ws);
    const tile = document.querySelector(`#rail-tiles .rail-tile[data-id="${state.workspaces.find((w) => w.name === ws).id}"]`);
    const chip = tile && tile.querySelector(".rail-pip.done") ? "done" : null;
    return {
      done: ids.map((id) => agentStatus(state.sessions.find((x) => x.id === id))?.status),
      listed: here.length,
      fanoutRow: here.some((r) => r.classList.contains("fo")),
      candidateRows: rows.filter((r) => ids.includes(r.dataset.id)).length,
      chip,
      server: state.rollup[state.workspaces.find((w) => w.name === ws).id] || null,
    };
  }, { ws: "fanned", ids: [...candidates] });
  check(
    agree.done.every((s) => s === "done") && agree.fanoutRow && agree.candidateRows === 0 && agree.listed === 1 &&
      agree.chip === "done" && agree.server === "done",
    `desktop: Needs you, the rail tile and the hub's rollup count a fan-out's finished candidates as its one done (${JSON.stringify(agree)})`,
  );
  await pp.locator("#attention .attn-row.fo").first().click();
  await pp.waitForSelector("#dlg-fanout[open]", { timeout: 10000 }).catch(() => {});
  await pp.keyboard.press("Escape");
  await pp.waitForSelector("#dlg-fanout[open]", { state: "detached", timeout: 5000 }).catch(() => {});
  const fannedId = await pp.evaluate((ws) => state.workspaces.find((w) => w.name === ws).id, "fanned");
  await pp.waitForFunction((id) => state.rollup[id] !== "done", fannedId, { timeout: 10000 }).catch(() => {});
  const looked = await pp.evaluate((id) => ({
    rows: [...document.querySelectorAll("#attention .attn-row.fo")].length,
    chip: document.querySelector(`#rail-tiles .rail-tile[data-id="${id}"] .rail-pip.done, #rail-tiles .rail-tile[data-id="${id}"] .rail-badge`) ? "marked" : null,
    server: state.rollup[id] || null,
  }), fannedId);
  const listedAfter = (await api("GET", "/api/fanouts")).fanouts.find((x) => x.id === fo.id);
  check(
    looked.rows === 0 && looked.chip === null && looked.server !== "done" && listedAfter && listedAfter.needs_you === false,
    `desktop: opening the fan-out's board clears it from Needs you, the rail tile and the hub's rollup (${JSON.stringify({ ...looked, needs_you: listedAfter?.needs_you })})`,
  );
  const rectOf = (sel) => pp.evaluate((sel) => {
    const n = document.querySelector(sel);
    if (!n || n.hidden) return null;
    const r = n.getBoundingClientRect();
    return { left: r.left, top: r.top, right: r.right, bottom: r.bottom, width: r.width, height: r.height };
  }, sel);
  const rail = await pp.evaluate(() => {
    const bad = [];
    for (const n of document.querySelectorAll(".rail-tool, .rail-tile")) {
      const r = n.getBoundingClientRect();
      const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      if (!hit || !n.contains(hit)) bad.push(`${n.id || n.dataset.action || n.dataset.id} covered`);
      if (r.bottom > innerHeight || r.right > document.querySelector("#rail").getBoundingClientRect().right) bad.push(`${n.id || n.dataset.action || n.dataset.id} cut off`);
      if (!(n.getAttribute("aria-label") || "").trim()) bad.push(`${n.id || n.dataset.action || n.dataset.id} has no name`);
    }
    return bad;
  });
  check(rail.length === 0, `desktop: every rail tile and tool whole, uncovered and named (${rail.join(", ")})`);
  await pp.locator("#side-more-toggle").click();
  await pp.waitForTimeout(250);
  const deskMore = await pp.evaluate(() => {
    const bad = [];
    const chips = [...document.querySelectorAll("#side-more .chip")].filter((n) => !n.hidden);
    for (const n of chips) {
      const r = n.getBoundingClientRect();
      const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      if (!hit || !n.contains(hit)) bad.push(`${n.id || n.dataset.action} covered`);
      if (r.top < 0 || r.bottom > innerHeight) bad.push(`${n.id || n.dataset.action} cut off`);
      if (!n.textContent.trim()) bad.push(`${n.id || n.dataset.action} has no name`);
    }
    return { shown: chips.length, bad, expanded: document.querySelector("#side-more-toggle").getAttribute("aria-expanded") };
  });
  await pp.keyboard.press("Escape");
  await pp.waitForTimeout(200);
  const deskShut = await pp.evaluate(() => document.querySelector("#side-more-toggle").getAttribute("aria-expanded"));
  check(deskMore.shown >= 7 && deskMore.bad.length === 0 && deskMore.expanded === "true" && deskShut === "false", `desktop: More opens every utility whole and on top, Escape shuts it (${JSON.stringify({ ...deskMore, deskShut })})`);
  const allListed = await pp.evaluate((id) => ({
    needs: !!document.querySelector(`#attention .attn-row[data-id="${id}"]`),
    again: !!document.querySelector(`#workspaces .session[data-id="${id}"]`),
  }), agent.id);
  await pp.locator(`#rail-tiles .rail-tile[data-id="${ws3.id}"]`).click();
  await pp.waitForTimeout(250);
  const wsListed = await pp.evaluate((id) => ({
    listed: !!document.querySelector(`#workspaces .session[data-id="${id}"]`),
    needsHidden: getComputedStyle(document.querySelector("#attention")).display === "none",
  }), agent.id);
  check(allListed.needs && !allListed.again && wsListed.listed && wsListed.needsHidden, `desktop: a blocked agent is listed once in Everything, and in its workspace's list (${JSON.stringify({ allListed, wsListed })})`);
  const meters = await pp.evaluate(() => ["#meter-cwd", "#meter-usage", ".crumb-session"].map((sel) => {
    const n = document.querySelector(sel);
    return { sel, hidden: !n || n.hidden, width: n ? Math.round(n.getBoundingClientRect().width) : 0 };
  }));
  check(meters.every((m) => !m.hidden && m.width >= 80), `desktop: a long session name leaves the path and usage readable (${JSON.stringify(meters)})`);
  const folder = await pp.evaluate(() => {
    const side = document.querySelector("#sidebar").getBoundingClientRect();
    const n = [...document.querySelectorAll(".ws-repos span.git")].find((x) => x.textContent.startsWith("a-really"));
    if (!n) return { ok: false, why: "missing" };
    const r = n.getBoundingClientRect();
    const cs = getComputedStyle(n);
    return { ok: r.right <= side.right && cs.textOverflow === "ellipsis" && n.scrollWidth > n.clientWidth, right: r.right, side: side.right };
  });
  check(folder.ok, `desktop: a long sidebar folder name is ellipsized inside the sidebar (${JSON.stringify(folder)})`);
  const anchored = async (trigger, pop) => {
    await pp.locator(trigger).click();
    await pp.waitForTimeout(400);
    const t = await rectOf(trigger);
    const p = await rectOf(pop);
    await pp.keyboard.press("Escape");
    await pp.waitForTimeout(200);
    const ok = !!(t && p) && p.top >= t.bottom && p.top - t.bottom <= 12 && p.left <= t.left + t.width / 2 && p.right >= t.left + t.width / 2 && p.right <= 1440;
    return { ok, t, p };
  };
  for (const [trigger, pop] of [["#crumb-why", "#why-pop"], ["#meter-usage", "#usage-pop"]]) {
    const a = await anchored(trigger, pop);
    check(a.ok, `desktop: ${pop} opens anchored under ${trigger} (${JSON.stringify(a)})`);
  }
  const tail = (sel) => pp.evaluate(({ sel, task }) => {
    const n = document.querySelector(sel);
    if (!n) return { ok: false, why: "missing" };
    const text = n.firstChild;
    const range = document.createRange();
    const box = n.getBoundingClientRect();
    const at = (i) => { range.setStart(text, i); range.setEnd(text, i + 1); return range.getBoundingClientRect(); };
    const end = text.data.lastIndexOf(task.slice(-1));
    const first = at(1);
    const last = at(end);
    return {
      ok: !/[\u200e\u200f]/.test(n.textContent) && n.scrollWidth > n.clientWidth && getComputedStyle(n).textOverflow === "ellipsis" && last.right <= box.right + 1 && last.left >= box.left && first.left < box.left,
      text: text.data.trim().slice(-30),
    };
  }, { sel, task });
  const meterTail = await tail("#meter-cwd");
  check(meterTail.ok, `desktop: the header's worktree path is cut from its start (${JSON.stringify(meterTail)})`);
  await pp.locator(`.session[data-id="${agent.id}"] .session-name`).hover();
  await pp.waitForSelector("#inspector:not([hidden])", { timeout: 3000 }).catch(() => {});
  await pp.locator('#inspector [aria-label="Close session"]').click();
  await pp.waitForSelector("#dlg-close[open] #cl-list .path-tail", { timeout: SETTLE_MS });
  await pp.waitForTimeout(300);
  const dialogTail = await tail("#cl-list .path-tail");
  check(dialogTail.ok, `desktop: the close dialog's worktree path is cut from its start (${JSON.stringify(dialogTail)})`);
  await pp.screenshot({ path: path.join(out, "desktop-close-worktree.png") });
  await pp.keyboard.press("Escape");
  await pp.waitForTimeout(300);
  await pp.locator("#side-more-toggle").click();
  await pp.locator('#side-more [data-action="fanouts"]').click();
  await pp.waitForSelector("#dlg-fanout[open] .fo-card, #dlg-fanout[open] button", { timeout: SETTLE_MS });
  await pp.locator("#dlg-fanout button", { hasText: "Re-grade" }).first().click();
  await pp.waitForSelector(".toast", { timeout: SETTLE_MS });
  await pp.waitForTimeout(400);
  const overBoard = async (dialog) => pp.evaluate((dialog) => {
    const d = document.querySelector(dialog).getBoundingClientRect();
    const bad = [];
    for (const t of document.querySelectorAll(".toast")) {
      const r = t.getBoundingClientRect();
      const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      if (!hit || !t.contains(hit)) bad.push(`under ${hit ? hit.tagName + "." + hit.className : "nothing"}`);
      if (r.left < d.right && r.right > d.left && r.top < d.bottom && r.bottom > d.top) bad.push("overlaps the dialog");
    }
    return { toasts: document.querySelectorAll(".toast").length, bad };
  }, dialog);
  const board = await overBoard("#dlg-fanout");
  check(board.toasts > 0 && board.bad.length === 0, `desktop: a toast over the fan-out board is on top, clickable, never over it (${JSON.stringify(board)})`);
  await pp.screenshot({ path: path.join(out, "desktop-board-toast.png") });
  await pp.keyboard.press("Escape");
  await pp.waitForTimeout(300);
  await pp.locator("#list-new").click();
  await pp.waitForSelector("#dlg-session[open]");
  await pp.waitForTimeout(300);
  const sheet = await overBoard("#dlg-session");
  check(sheet.toasts > 0 && sheet.bad.length === 0, `desktop: a toast stays on top of a dialog opened after it, never over it (${JSON.stringify(sheet)})`);
  const still = await pp.evaluate(async () => {
    const d = document.querySelector("#dlg-session");
    const before = d.getBoundingClientRect();
    const root = document.querySelector("#toasts");
    for (const n of [...root.children]) n.remove();
    await new Promise((r) => setTimeout(r, 200));
    const empty = d.getBoundingClientRect();
    for (let i = 0; i < 3; i++) commands.toast(`side toast ${i}`, { timeout: 0 });
    await new Promise((r) => setTimeout(r, 300));
    const after = d.getBoundingClientRect();
    const sideways = [...root.children].every((t) => t.getBoundingClientRect().left >= after.right);
    for (const n of [...root.children]) n.remove();
    return { sideways, before: [before.top, before.bottom], empty: [empty.top, empty.bottom], after: [after.top, after.bottom] };
  });
  check(still.sideways && (still.after[0] === still.empty[0] && still.after[1] === still.empty[1]), `desktop: toasts beside a dialog do not move it (${JSON.stringify(still)})`);
  await pp.keyboard.press("Escape");
  await pp.waitForTimeout(300);
  await drawerChecks(pp, "desktop", false);
  await pol.close();
  const wsSeen = await api("POST", "/api/workspaces", { name: "seen", folders: [repo3] });
  const finished = await api("POST", "/api/sessions", { workspace_id: wsSeen.id, kind: "claude", prompt: "do it" });
  await until("the finished session is done", async () => (await api("GET", `/api/sessions/${finished.id}`)).agent?.status === "done").catch(() => {});
  const away = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const ap = await away.newPage();
  await ap.clock.install();
  await ap.goto(`${base}/login?token=${token}#session=${agent.id}`);
  await ap.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  const unseen = (await api("GET", `/api/sessions/${finished.id}`)).agent?.status;
  await ap.clock.fastForward("06:00");
  await ap.evaluate((id) => { location.hash = `#session=${id}`; }, finished.id);
  const statusNow = async () => (await api("GET", `/api/sessions/${finished.id}`)).agent?.status;
  const seenAs = unseen === "done" ? await until("the opened done turn is seen", async () => {
    const now = await statusNow();
    return now !== "done" ? now : null;
  }).catch(statusNow) : unseen;
  check(unseen === "done" && seenAs === "idle", `desktop: a done turn opened by link after 6 idle minutes is seen (${unseen} -> ${seenAs})`);
  await away.close();

  const race = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const rp = await race.newPage();
  await rp.goto(`${base}/login?token=${token}#session=${agent.id}`);
  await rp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  await rp.waitForSelector(".rail-tile.on", { timeout: SETTLE_MS });
  await rp.waitForFunction(() => state.sessions.length > 0, null, { timeout: SETTLE_MS });
  if (!(await rp.evaluate(() => document.querySelector("#rail-all").classList.contains("on")))) await rp.click("#rail-all");
  const raceFold = rp.locator(".list-group.fold:not(.open)");
  if (await raceFold.count()) await raceFold.first().click();
  await rp.waitForSelector(`.session[data-id="${sids[0]}"]`, { timeout: SETTLE_MS });
  const burst = await rp.evaluate(async () => {
    let release;
    const held = new Promise((resolve) => { release = resolve; });
    let loads = 0;
    const relist = coalesceBackground(async () => {
      loads++;
      await held;
    });
    const first = relist();
    for (let i = 0; i < 100; i++) relist();
    const pending = loads;
    release();
    await first;
    return { pending, loads };
  });
  check(burst.pending === 1 && burst.loads === 2, "desktop: a burst during a slow refresh schedules one follow-up");
  await rp.waitForFunction(() => state.events?.readyState === WebSocket.OPEN);
  await rp.evaluate(() => {
    const original = window.fetch;
    const held = new Set(["/api/sessions", "/api/workspaces", "/api/machines"]);
    const stalled = window.stalled = { socket: state.events, held, aborted: [], retried: [] };
    window.fetch = (path, init) => {
      if (init?.signal && held.delete(path)) {
        stalled.seq = state.refreshSeq;
        return new Promise((_, reject) => {
          init.signal.addEventListener("abort", () => {
            stalled.aborted.push(path);
            reject(init.signal.reason);
          }, { once: true });
        });
      }
      if (stalled.aborted.includes(path)) stalled.retried.push(path);
      return original(path, init);
    };
    stalled.restore = () => { window.fetch = original; };
    refreshBackground();
    syncMachines();
  });
  await rp.waitForFunction(() => stalled.held.size === 0);
  await rp.evaluate(() => {
    syncMachines();
    state.events.close();
  });
  await rp.waitForFunction(() => state.events !== stalled.socket && state.events?.readyState === WebSocket.OPEN
    && stalled.aborted.length === 3 && new Set(stalled.retried).size === 3 && state.refreshApplied > stalled.seq,
    null, { timeout: SETTLE_MS });
  await rp.evaluate(() => { stalled.restore(); delete window.stalled; });
  check(true, "desktop: a reconnect recovers the lists while the original background requests are stalled");
  let releaseList;
  const listHeld = new Promise((r) => { releaseList = r; });
  let listAsked;
  const listWaiting = new Promise((r) => { listAsked = r; });
  await rp.route((url) => url.pathname === "/api/sessions", async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    listAsked();
    await listHeld;
    await route.continue();
  });
  const late = await api("POST", "/api/sessions", { workspace_id: wsSeen.id, kind: "shell", name: "late-link" });
  const settledAt = await rp.evaluate(() => state.hashSettled);
  await rp.evaluate((id) => new Promise((r) => {
    addEventListener("hashchange", () => r(), { once: true });
    location.hash = `#session=${id}`;
  }), late.id);
  await listWaiting;
  await rp.locator(`.session[data-id="${sids[0]}"] .session-name`).click();
  await rp.waitForFunction((id) => state.attached === id, sids[0], { timeout: SETTLE_MS });
  releaseList();
  await rp.waitForFunction((n) => state.hashSettled > n, settledAt, { timeout: SETTLE_MS });
  const raced = await rp.evaluate(() => ({ attached: state.attached, hash: location.hash }));
  check(raced.attached === sids[0] && raced.hash === `#session=${sids[0]}`,
    `desktop: a session clicked while an older link still loads stays open (${JSON.stringify(raced)}, clicked ${sids[0]}, link ${late.id})`);
  await race.close();

  const shutWs = (await api("GET", `/api/sessions/${sids[0]}`)).workspace_id;
  const keptLayout = await api("GET", `/api/workspaces/${shutWs}/layout`);
  const hex = () => Array.from({ length: 12 }, () => "0123456789abcdef"[Math.floor(Math.random() * 16)]).join("");
  const leaf = (session) => ({ type: "pane", id: `p${hex()}`, session });
  const putShut = async (tabs) => {
    const rev = (await api("GET", `/api/workspaces/${shutWs}/layout`)).rev;
    await api("PUT", `/api/workspaces/${shutWs}/layout`, { rev, tabs });
  };
  const linkRace = async (what, tabs, act) => {
    await putShut(tabs);
    const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const xp = await ctx.newPage();
    await xp.goto(`${base}/login?token=${token}#session=${sids[0]}`);
    await xp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
    await xp.waitForFunction((id) => state.attached === id && location.hash === `#session=${id}`, sids[0], { timeout: SETTLE_MS });
    let release;
    const held = new Promise((r) => { release = r; });
    let asked;
    const waiting = new Promise((r) => { asked = r; });
    await xp.route((url) => url.pathname === "/api/sessions", async (route) => {
      if (route.request().method() !== "GET") return route.continue();
      asked();
      await held;
      await route.continue();
    });
    const link = await api("POST", "/api/sessions", { workspace_id: wsSeen.id, kind: "shell", name: "later-link" });
    const at = await xp.evaluate(() => state.hashSettled);
    await xp.evaluate((id) => new Promise((r) => {
      addEventListener("hashchange", () => r(), { once: true });
      location.hash = `#session=${id}`;
    }), link.id);
    await waiting;
    await act(xp, tabs);
    await xp.waitForFunction(() => !state.attached && !location.hash, null, { timeout: SETTLE_MS });
    release();
    await xp.waitForFunction((n) => state.hashSettled > n, at, { timeout: SETTLE_MS });
    const seen = await xp.evaluate(() => ({ attached: state.attached, hash: location.hash }));
    check(!seen.attached && !seen.hash,
      `desktop: ${what} while an older link still loads leaves the link unopened (${JSON.stringify(seen)}, link ${link.id})`);
    await ctx.close();
    await api("DELETE", `/api/sessions/${link.id}`);
  };
  const one = () => [{ id: `t${hex()}`, name: "main", root: leaf(sids[0]) }];
  const two = () => [...one(), { id: `t${hex()}`, name: "empty", root: leaf(null) }];
  await linkRace("closing the last pane", one(), (xp) =>
    xp.locator('#terminal .pane.focused .pane-tools button[aria-label^="Close pane"]').first().click());
  await linkRace("closing the open tab", two(), (xp, tabs) =>
    xp.locator(`.tab[data-tab="${tabs[0].id}"] button[aria-label^="Close tab"]`).click());
  await linkRace("palette Detach", one(), async (xp) => {
    await xp.evaluate(() => openPalette("Detach"));
    await xp.locator("#palette-list .palette-item").filter({ has: xp.locator(".label", { hasText: /^Detach$/ }) }).click();
  });
  await linkRace("switching to an empty tab", two(), (xp, tabs) =>
    xp.locator(`.tab[data-tab="${tabs[1].id}"] .tab-pick`).click());
  await linkRace("opening a new tab", one(), (xp) =>
    xp.locator('#tabs button[aria-label^="New tab"]').click());
  await putShut(keptLayout.tabs);
  await api("DELETE", `/api/sessions/${late.id}`);

  const doomedDir = path.join(tmp, "code", "doomed");
  fs.mkdirSync(path.join(doomedDir, ".git"), { recursive: true });
  const doomedWs = await api("POST", "/api/workspaces", { name: "doomed", folders: [doomedDir] });
  const doomed = await api("POST", "/api/sessions", { workspace_id: doomedWs.id, kind: "shell", name: "doomed" });
  const gctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const gp = await gctx.newPage();
  await gp.goto(`${base}/login?token=${token}#session=${doomed.id}`);
  await gp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  await gp.waitForFunction((id) => state.attached === id && location.hash === `#session=${id}`, doomed.id, { timeout: SETTLE_MS });
  let releaseDoomed;
  const doomedHeld = new Promise((r) => { releaseDoomed = r; });
  let doomedAsked;
  const doomedWaiting = new Promise((r) => { doomedAsked = r; });
  await gp.route((url) => url.pathname === "/api/sessions", async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    doomedAsked();
    await doomedHeld;
    await route.continue();
  });
  const doomedLink = await api("POST", "/api/sessions", { workspace_id: wsSeen.id, kind: "shell", name: "doomed-link" });
  const doomedAt = await gp.evaluate(() => state.hashSettled);
  await gp.evaluate((id) => new Promise((r) => {
    addEventListener("hashchange", () => r(), { once: true });
    location.hash = `#session=${id}`;
  }), doomedLink.id);
  await doomedWaiting;
  await gp.evaluate((id) => { deleteWorkspace(state.workspaces.find((w) => w.id === id)); }, doomedWs.id);
  await gp.locator("#confirm-ok").click();
  await gp.waitForFunction(() => !state.attached && !location.hash, null, { timeout: SETTLE_MS });
  releaseDoomed();
  await gp.waitForFunction((n) => state.hashSettled > n, doomedAt, { timeout: SETTLE_MS });
  const afterDelete = await gp.evaluate(() => ({ attached: state.attached, hash: location.hash }));
  check(!afterDelete.attached && !afterDelete.hash,
    `desktop: deleting the workspace on screen while an older link still loads leaves the link unopened (${JSON.stringify(afterDelete)}, link ${doomedLink.id})`);
  await gctx.close();
  await api("DELETE", `/api/sessions/${doomedLink.id}`);

  await api("PATCH", `/api/sessions/${sids[0]}/labels`, { labels: { team: "web", area: "db", tier: "a-long-label-value-to-truncate" } });
  await api("PATCH", `/api/sessions/${sids[1]}/labels`, { labels: { team: "api" } });
  const lab = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const lp = await lab.newPage();
  await lp.goto(`${base}/login?token=${token}`);
  await lp.waitForSelector(".rail-tile.on", { timeout: SETTLE_MS });
  await lp.waitForFunction(() => state.sessions.length > 0, null, { timeout: SETTLE_MS });
  if (!(await lp.evaluate(() => document.querySelector("#rail-all").classList.contains("on")))) await lp.click("#rail-all");
  const fold = lp.locator(".list-group.fold:not(.open)");
  if (await fold.count()) await fold.first().click();
  await lp.waitForSelector(`.session[data-id="${sids[0]}"]`, { timeout: SETTLE_MS });
  await lp.locator(`.session[data-id="${sids[0]}"] .session-name`).hover();
  await lp.waitForSelector("#inspector:not([hidden])", { timeout: 3000 }).catch(() => {});
  const chips = await lp.evaluate((id) => ({
    onRow: document.querySelectorAll(`.session[data-id="${id}"] .label-chip, .session[data-id="${id}"] .insp-label`).length,
    all: [...document.querySelectorAll("#inspector .insp-label")].map((c) => c.textContent),
  }), sids[0]);
  await lp.keyboard.press("Escape");
  check(!chips.onRow && chips.all.includes("area=db") && chips.all.includes("team=web") && chips.all.some((c) => c.startsWith("tier=")),
    `labels: a row's labels are in its inspector, not on the row (${JSON.stringify(chips)})`);
  const groupBy = lp.locator("#list-sub select.group-by");
  check(await groupBy.count() === 1, "labels: Everything offers a group-by picker");
  await groupBy.selectOption("team");
  await lp.waitForSelector("#list-sub select.group-by.on", { timeout: SETTLE_MS });
  const groups = await lp.evaluate(() => [...document.querySelectorAll(".side-scroll .list-group .list-group-name")].map((n) => n.textContent));
  check(groups.includes("team=web") && groups.includes("team=api") && groups.includes("no team"),
    `labels: grouped by team, one group per value and one for the rest (${JSON.stringify(groups)})`);
  await lp.screenshot({ path: path.join(out, "desktop-labels-grouped.png") });
  await groupBy.selectOption("");
  const back = await lp.evaluate(() => [...document.querySelectorAll(".side-scroll .list-group .list-group-name")].map((n) => n.textContent));
  check(!back.some((g) => g.startsWith("team=")), `labels: picking state puts the list back by state (${JSON.stringify(back)})`);
  await lp.fill("#list-filter", "label:team=web");
  await lp.waitForTimeout(300);
  const byLabel = await lp.evaluate(() => [...document.querySelectorAll("#workspaces li.session")].map((r) => r.dataset.id));
  await lp.fill("#list-filter", "");
  check(byLabel.length === 1 && byLabel[0] === sids[0], `labels: the filter's label:team=web finds the one session (${JSON.stringify(byLabel)})`);
  await lab.close();

  const armed = await api("POST", "/api/watches", { owner: agent.id, filter: "state=done|blocked team=web", prompt: "check" });
  const wa = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const wp = await wa.newPage();
  await wp.goto(`${base}/login?token=${token}#session=${agent.id}`);
  await wp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  await wp.evaluate(() => promptQueue.open(state.attached));
  await wp.waitForSelector("#q-watches:not([hidden]) .q-watch", { timeout: SETTLE_MS });
  const watchRow = await wp.evaluate(() => {
    const row = document.querySelector(".q-watch");
    const drawer = document.querySelector("#queue").getBoundingClientRect();
    const r = row.getBoundingClientRect();
    return { text: row.querySelector(".q-watch-filter").textContent, n: row.querySelector(".q-watch-n").textContent, fits: r.left >= drawer.left && r.right <= drawer.right + 1 };
  });
  check(watchRow.text === "state=done|blocked team=web" && watchRow.n.startsWith("0 fired") && watchRow.fits,
    `watches: the Queue drawer lists an armed watch with its filter and count, within the drawer (${JSON.stringify(watchRow)})`);
  await wp.screenshot({ path: path.join(out, "desktop-queue-watch.png") });
  await wp.click(".q-watch [aria-label='Stop watching']");
  await wp.waitForSelector("#q-watches[hidden]", { state: "attached", timeout: 5000 }).catch(() => {});
  const left = (await api("GET", `/api/watches?session=${agent.id}`)).watches.length;
  const sectionGone = await wp.evaluate(() => document.querySelector("#q-watches").hidden);
  check(left === 0 && sectionGone && armed.id, `watches: Stop watching disarms it and the section goes (${left} left, hidden ${sectionGone})`);
  await wa.close();

  const phone = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true, deviceScaleFactor: 2 });
  const mp = await phone.newPage();
  await mp.goto(`${base}/login?token=${token}`);
  await mp.waitForURL(`${base}/`);
  await mp.waitForTimeout(2500);
  const landing = await mp.evaluate(() => ({
    empty: !document.querySelector("#empty").hidden,
    panes: document.querySelectorAll("#terminal .pane").length,
  }));
  check(landing.empty && landing.panes === 0, `phone: lands on the start screen, no pane opened (${JSON.stringify(landing)})`);
  const quick = await mp.evaluate(() => window.FwHubPrompt.parse([
    "Do you want to run rm?", "❯ 1. Yes", "  2. Yes, and don't ask again", "  3. No (esc)", "",
    "Overwrite existing file config.toml? (y/n)",
  ]).options.map((o) => o.seq));
  check(quick[0] === "y\r", `phone: quick answers pick the newer y/n prompt (${JSON.stringify(quick)})`);
  const trustScreen = fs.readFileSync(path.join(root, "crates/flywheel-hub/detect/fixtures/claude-trust-narrow.txt"), "utf8").split("\n");
  const trust = await mp.evaluate((lines) => window.FwHubPrompt.parse(lines), trustScreen);
  check(
    trust && trust.options.length === 2 && trust.options[0].label === "❯ No, exit" && trust.options[0].seq === "\r" && trust.options[1].label === "Yes, I trust this folder" && trust.options[1].seq === "\x1b[B\r",
    `phone: the trust dialog's quick answers are its menu, reached by arrows (${JSON.stringify(trust)})`,
  );
  check(
    trust && trust.question === "Quick safety check: Is this a project you created or one you trust?",
    `phone: the trust dialog's question is its question, not the link below it (${JSON.stringify(trust && trust.question)})`,
  );
  for (const name of ["claude-ask-question", "claude-ask-question-narrow"]) {
    const lines = fs.readFileSync(path.join(root, `crates/flywheel-hub/detect/fixtures/${name}.txt`), "utf8").split("\n");
    const asked = await mp.evaluate((l) => window.FwHubPrompt.parse(l), lines);
    const typed = asked && asked.options.find((o) => /Type something/.test(o.label));
    check(typed && /^\d+ {2}Type something\.$/.test(typed.label) && asked.options.every((o) => !/[─━]/.test(o.label)),
      `phone: ${name}: no rule in the quick answers (${JSON.stringify(asked && asked.options.map((o) => o.label))})`);
  }
  const described = await mp.evaluate((l) => window.FwHubPrompt.parse(l),
    fs.readFileSync(path.join(root, "crates/flywheel-hub/detect/fixtures/claude-ask-question-narrow.txt"), "utf8").split("\n"));
  check(described && described.options[0].label === "1  Blue (Recommended)",
    `phone: a question's option label is its label (${JSON.stringify(described && described.options[0])})`);
  check(described && described.options[0].detail === "Neutral and widely readable, a common safe default for UI accents." && described.options[3].detail === "",
    `phone: a question's option description is its detail (${JSON.stringify(described && described.options.map((o) => o.detail))})`);
  const realWrapped = fs.readFileSync(path.join(root, "crates/flywheel-hub/tests/fixtures/claude-ask-question-wrapped.txt"), "utf8").split("\n");
  const fromScreen = await mp.evaluate((l) => window.FwHubPrompt.parse(l), realWrapped);
  check(fromScreen && fromScreen.options[0].label === "1  Red" && fromScreen.options[0].detail === "A warm color that stands out on dark and light backgrounds alike"
    && fromScreen.options[1].label === "2  A calm and deep ocean-like blue that suits documentation headings well" && fromScreen.options[1].detail === "Cool and quiet",
    `phone: a real wrapped label and wrapped description stay apart (${JSON.stringify(fromScreen && fromScreen.options.slice(0, 3))})`);
  const ambiguous = ["Which config should the setup use?", "", "❯ 1. Use the existing configuration file in the repository root",
    "     Supercalifragilistic defaults stay as they are", "  2. Start fresh", "     Writes a new file", "  3. Type something.",
    "──────────────────────────────────────────────────────────────────────", "  4. Chat about this", "", "Enter to select · ↑/↓ to navigate · Esc to cancel"];
  const questions = [{ question: "Which config should the setup use?", options: [
    { label: "Use the existing configuration file in the repository root", description: "Supercalifragilistic defaults stay as they are" },
    { label: "Start fresh", description: "Writes a new file" }] }];
  const guessed = await mp.evaluate((l) => window.FwHubPrompt.parse(l), ambiguous);
  const told = await mp.evaluate(([l, q]) => window.FwHubPrompt.parse(l, q), [ambiguous, questions]);
  check(guessed && guessed.options[0].detail === "", `phone: the screen alone takes that description for more label (${JSON.stringify(guessed && guessed.options[0])})`);
  check(told && told.options[0].label === "1  Use the existing configuration file in the repository root" && told.options[0].detail === "Supercalifragilistic defaults stay as they are"
    && told.options[1].detail === "Writes a new file" && told.options[2].label === "3  Type something." && told.question === "Which config should the setup use?",
    `phone: the agent's own options keep label and description apart (${JSON.stringify(told)})`);
  const twoAsked = [
    { question: "Use Postgres?", options: [{ label: "Yes", description: "A server database" }, { label: "No", description: "Stay on SQLite" }] },
    { question: "Enable TLS?", options: [{ label: "Yes", description: "Serve https" }, { label: "No", description: "Plain http behind a proxy" }] }];
  const secondTab = ["←  ☒ Postgres  ☐ TLS  ✔ Submit  →", "", "Enable TLS?", "", "❯ 1. Yes", "     Serve https", "  2. No",
    "     Plain http behind a proxy", "  3. Type something.", "", "Enter to select · Tab/Arrow keys to navigate · Esc to cancel"];
  const onSecond = await mp.evaluate(([l, q]) => window.FwHubPrompt.parse(l, q), [secondTab, twoAsked]);
  check(onSecond && onSecond.question === "Enable TLS?" && onSecond.options[1].detail === "Plain http behind a proxy",
    `phone: of two questions with the same options, the one on screen is answered (${JSON.stringify(onSecond)})`);
  const otherPrompt = ["Do you want to make this edit to notes.txt?", "", "❯ 1. Yes", "  2. No", "", "Esc to cancel"];
  const notAsked = await mp.evaluate(([l, q]) => window.FwHubPrompt.parse(l, q), [otherPrompt, [twoAsked[0]]]);
  check(notAsked && notAsked.question === "Do you want to make this edit to notes.txt?" && notAsked.options[0].label === "1  Yes" && !notAsked.options[0].detail,
    `phone: a question whose text is not on screen does not answer a prompt with the same options (${JSON.stringify(notAsked)})`);
  const wrappedQ = [{ question: "Should the migration also rewrite the old rows in place?", options: [{ label: "Yes", description: "One pass" }, { label: "No", description: "New rows only" }] }];
  const wrapScreen = ["Should the migration also rewrite the old", "rows in place?", "", "❯ 1. Yes", "     One pass", "  2. No", "     New rows only", "  3. Type something.", "", "Enter to select · ↑/↓ to navigate · Esc to cancel"];
  const wrappedTold = await mp.evaluate(([l, q]) => window.FwHubPrompt.parse(l, q), [wrapScreen, wrappedQ]);
  check(wrappedTold && wrappedTold.question === wrappedQ[0].question && wrappedTold.options[1].detail === "New rows only",
    `phone: a question wrapped on screen is still matched by its text (${JSON.stringify(wrappedTold)})`);
  const wrappedLines = ["Would you like to run the following command?", "", "  $ cargo test -p parser", "",
    "› 1. Yes, proceed (y)", "  2. Yes, and don't ask again for commands that start with", "     `cargo test -p parser` (p)",
    "  3. No, and tell Codex what to do differently (esc)", "", "  Press enter to confirm or esc to cancel"];
  const wrappedAsk = await mp.evaluate((l) => window.FwHubPrompt.parse(l), wrappedLines);
  check(wrappedAsk && wrappedAsk.options[1].label === "2  Yes, and don't ask again for commands that start with `cargo test -p parser`" && wrappedAsk.options[1].seq === "p" && !wrappedAsk.options[1].detail,
    `phone: a wrapped option label stays whole (${JSON.stringify(wrappedAsk && wrappedAsk.options[1])})`);
  const fixture = (name) => fs.readFileSync(path.join(root, `crates/flywheel-hub/detect/fixtures/${name}.txt`), "utf8").split("\n");
  const options = (lines, kind, asked) => mp.evaluate(([l, k, q]) => window.FwHubPrompt.parse(l, q, k).options.map((o) => o.label), [lines, kind, asked || []]);
  const settingsAsk = ["Where should the hook go?", "", "❯ 1. .claude/settings.json", "     Shared", "  2. ~/.claude/settings.json", "     Yours",
    "  3. Always skip it", "", "Enter to select · ↑/↓ to navigate · Esc to cancel"];
  const settingsShown = await options(settingsAsk, "claude");
  check(settingsShown.length === 3, `phone: Claude's answers may name settings.json (${JSON.stringify(settingsShown)})`);
  const wrapAt = (lines, columns) => lines.flatMap((line) => {
    const rows = [];
    const indent = /^[> ]*\d\. /.test(line) ? "     " : "";
    let row = "";
    for (const word of line.split(/(?<=\S)\s+/)) {
      if (row && row.length + 1 + word.length > columns) {
        rows.push(row);
        row = indent + word;
      } else row = row ? `${row} ${word}` : word;
    }
    return [...rows, row];
  });
  const cutAt = (mark) => (lines, columns) => lines.map((line) => (line.length > columns ? line.slice(0, columns - mark.length) + mark : line));
  for (const [name, kept] of [["gemini-approval-command", ["1", "2", "4"]], ["gemini-approval-mcp", ["1", "2", "4", "5"]], ["gemini-approval-edit", ["1", "2"]]]) {
    for (const [how, narrow] of [["wrapped", wrapAt], ["cut with an ellipsis", cutAt("…")], ["cut", cutAt("")]]) {
      for (const columns of [130, 60, 50, 44, 36, 30]) {
        const shown = await options(narrow(fixture(name), columns), "gemini");
        const digits = shown.map((label) => label.split(" ")[0]);
        const lasting = shown.filter((label) => /always/.test(label) && !/in this conversation/.test(label));
        const whole = how === "wrapped" || columns === 130;
        check(!lasting.length && digits.every((d) => kept.includes(d)) && digits.includes("1") && (!whole || digits.length === kept.length),
          `phone: ${name} ${how} at ${columns}: no answer outlasts the conversation (${JSON.stringify(shown)})`);
      }
    }
  }
  for (const version of ["306", "354"]) {
    for (const columns of [44, 80, 130]) {
      const read = (name) => mp.evaluate((l) => window.FwHubPrompt.parse(l, [], "claude"), fixture(`claude-${version}-wrapped-${name}-${columns}`));
      const question = await read("question");
      check(question && question.question === "Which storage engine should the orchestration service use for its transaction log, given that the staging cluster has slow disks and the operator wants cheap backups?" && question.options.length >= 3,
        `phone: Claude ${version}'s question is whole at ${columns} columns (${JSON.stringify(question && [question.question, question.options.length])})`);
      const edit = await read("edit");
      check(edit && /^Do you want to make this edit to \S*transaction_coordinator_repository_adapter\.py\?$/.test(edit.question) && edit.options[0].seq === "1",
        `phone: Claude ${version}'s edit names its file at ${columns} columns (${JSON.stringify(edit && [edit.question, edit.options[0]])})`);
    }
  }
  const quoted = ["Run this command?", "> 1. Yes, run command", "  2. Yes, and always allow for commands that start with 'echo in this conversation'", "  3. No, cancel"];
  const quotedShown = await options(quoted, "gemini");
  check(quotedShown.length === 2, `phone: a command that says "in this conversation" vouches for nothing (${JSON.stringify(quotedShown)})`);
  const geminiAsk = await options(wrapAt(fixture("gemini-question"), 36), "gemini");
  check(geminiAsk.length === 3, `phone: a Gemini question keeps every answer (${JSON.stringify(geminiAsk)})`);
  const allowCases = [
    ["codex-approval-exec", "Would you like to run the following command? $ cargo test -p parser", true],
    ["codex-approval-patch", "Would you like to make the following edits? Destination: /home/me/code/app/src/parser.rs", true],
    ["codex-approval-mcp", "github needs your approval.", true],
    ["codex-approval-network", "Do you want to approve network access to example.com?", true],
    ["claude-permission-write", "Do you want to create notes.txt?", true],
    ["claude-permission-bash", "permission to use Bash", true],
    ["claude-354-wrapped-bash-44", "asks for permission", true],
    ["claude-354-wrapped-edit-44", "asks for permission", true],
    ["claude-306-wrapped-bash-44", "asks for permission", true],
    ["claude-354-wrapped-question-44", "", false],
    ["claude-306-wrapped-question-44", "", false],
    ["claude-354-settings-warning-44", "asks what to do about invalid settings", false],
    ["claude-354-settings-error-130", "asks what to do about invalid settings", false],
    ["gemini-signed-out-44", "is not signed in: run `agy login` in a terminal, then relaunch this session", false],
    ["claude-trust-narrow", "asks whether to trust this folder", false],
    ["claude-ask-question", "Do you prefer red or blue?", false],
    ["codex-question", "asks a question", false],
    ["codex-trust", "asks whether to trust this folder", false],
    ["codex-mcp-form", "Approve the pending action.", false],
    ["gemini-question", "tea or coffee?", false],
    ["gemini-trust", "", false],
    ["gemini-approval-command", "Run this command?", true],
  ];
  const allowed = await mp.evaluate((cases) => cases.map(([name, detail, lines]) => [name, window.FwHubPrompt.asksPermission(detail, lines)]),
    allowCases.map(([name, detail]) => [name, detail, fixture(name)]));
  const wrong = allowed.filter(([name, got]) => got !== allowCases.find((c) => c[0] === name)[2]);
  check(!wrong.length, `phone: Always allow is offered for permission prompts only (${JSON.stringify(wrong)})`);
  await mp.goto(`${base}/login?token=${token}#session=${sids[1]}`);
  await mp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  await mp.waitForTimeout(800);
  const m = await mp.evaluate(() => ({
    panes: document.querySelectorAll("#terminal .pane").length,
    chips: [...document.querySelectorAll(".pane-chip")].map((c) => c.textContent),
    keys: document.querySelectorAll("#keybar .kb-key").length,
  }));
  check(m.panes === 1, `phone: one pane full screen (${m.panes})`);
  check(m.chips.length === 3, `phone: one chip per session, no duplicates (${JSON.stringify(m.chips)})`);
  check(m.keys > 5, `phone: key bar present (${m.keys} keys)`);
  await mp.evaluate((id) => { location.hash = `session=${id}`; }, sids[0]);
  await mp.waitForFunction((id) => state.attached === id, sids[0], { timeout: SETTLE_MS });
  await mp.waitForTimeout(600);
  const tools = await mp.evaluate(() => ({
    unlabelled: [...document.querySelectorAll(".meters .cmd-pill")].filter((n) => n.offsetParent !== null)
      .filter((n) => !n.textContent.trim() || parseFloat(getComputedStyle(n).fontSize) < 8).map((n) => n.id),
    first: [...document.querySelectorAll(".meters .cmd-pill")].filter((n) => n.offsetParent !== null)
      .sort((a, b) => a.getBoundingClientRect().left - b.getBoundingClientRect().left).slice(0, 2).map((n) => n.id),
    message: !!document.querySelector("#kb-msg") && document.querySelector("#kb-msg").offsetParent !== null,
    keysHidden: document.querySelector("#keybar .kb-keys").offsetParent === null,
  }));
  check(tools.unlabelled.length === 0, `phone: every tool pill shows its word (${JSON.stringify(tools.unlabelled)})`);
  check(tools.first.join() === "cmd-toggle,text-toggle", `phone: copy and text are the first tools (${tools.first})`);
  check(tools.message && tools.keysHidden, `phone: an agent's bar is a message field, the rarer keys folded (${JSON.stringify(tools)})`);
  await mp.tap("#keybar .keys-toggle");
  check(await mp.evaluate(() => document.querySelector("#keybar .kb-keys").offsetParent !== null), "phone: keys unfolds the rarer keys");
  await mp.tap("#keybar .keys-toggle");
  await mp.tap("#kb-msg");
  check(await mp.evaluate(() => !document.querySelector("#compose").hidden && document.activeElement.id === "compose-text"), "phone: the message field opens Compose, focused");
  await mp.tap("#compose-close");
  await mp.tap("#text-toggle");
  await mp.waitForSelector("#textview:not([hidden])", { timeout: SETTLE_MS });
  await mp.waitForTimeout(400);
  const tv = await mp.evaluate(() => {
    const box = document.querySelector("#tv-text");
    const text = box.textContent;
    const walk = document.createTreeWalker(box, NodeFilter.SHOW_TEXT);
    let node = null;
    while (walk.nextNode()) if (walk.currentNode.textContent.includes("fake claude")) { node = walk.currentNode; break; }
    const at = node ? node.textContent.indexOf("fake claude") : -1;
    const range = document.createRange();
    range.setStart(node, at);
    range.setEnd(node, at + "fake claude".length);
    getSelection().removeAllRanges();
    getSelection().addRange(range);
    const r = box.getBoundingClientRect();
    return { has: at >= 0, rect: [Math.round(r.left), Math.round(r.right), Math.round(r.bottom), innerWidth, innerHeight], full: r.width >= innerWidth - 2 && r.bottom <= innerHeight + 1, bottom: Math.abs(box.scrollTop + box.clientHeight - box.scrollHeight) < 2 || box.scrollHeight <= box.clientHeight };
  });
  check(tv.has && tv.full && tv.bottom, `phone: the text view shows the terminal's text, full width, at its newest line (${JSON.stringify(tv)})`);
  await mp.waitForFunction(() => !document.querySelector("#tv-copy-sel").disabled, null, { timeout: 3000 }).catch(() => {});
  await mp.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await mp.tap("#tv-copy-sel");
  await mp.waitForTimeout(300);
  check(await mp.evaluate(() => navigator.clipboard.readText()) === "fake claude", "phone: Copy selection copies the text view's selection exactly");
  await mp.tap("#tv-close");
  check(await mp.evaluate(() => document.querySelector("#textview").hidden), "phone: the text view closes");
  await mp.evaluate(() => document.activeElement && document.activeElement.blur());
  const screenBox = await mp.locator(".pane-term .xterm-screen").first().boundingBox();
  const touchCdp = await mp.context().newCDPSession(mp);
  const tx = screenBox.x + screenBox.width / 2;
  const ty = screenBox.y + Math.min(200, screenBox.height / 2);
  await touchCdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x: tx, y: ty }] });
  for (let i = 1; i <= 6; i++) await touchCdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x: tx, y: ty + i * 15 }] });
  await touchCdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  await mp.touchscreen.tap(tx, ty);
  await mp.waitForTimeout(300);
  const keyboardOf = () => mp.evaluate(() => {
    const area = state.solo && state.solo.term.textarea;
    return { focused: document.activeElement === area, mode: area ? area.inputMode : null };
  });
  const quiet = await keyboardOf();
  check(!quiet.focused || quiet.mode === "none", `phone: a swipe or tap on the terminal raises no keyboard (${JSON.stringify(quiet)})`);
  await mp.tap("#keybar .kbd-toggle");
  const raised = await keyboardOf();
  check(raised.focused && raised.mode === "", `phone: kbd raises the keyboard (${JSON.stringify(raised)})`);
  await mp.tap("#keybar .kbd-toggle");
  await mp.screenshot({ path: path.join(out, "phone-agent-bar.png") });
  const swipe = await mp.evaluate(async ([other, timeout]) => {
    const pane = state.solo;
    const t = pane.term;
    const screen = t.element.querySelector(".xterm-screen");
    const h = screen.getBoundingClientRect().height / t.rows;
    const write = (text) => new Promise((resolve) => t.write(text, resolve));
    const input = pane.input;
    let sent = "";
    pane.input = (data) => { sent += data; };
    const fire = (type, y, time) => {
      const touches = type === "touchend" ? [] : [new Touch({ identifier: 1, target: screen, clientX: 120, clientY: y })];
      const event = new TouchEvent(type, { bubbles: true, cancelable: true, touches });
      Object.defineProperty(event, "timeStamp", { value: time });
      screen.dispatchEvent(event);
    };
    const drag = (rows, interval, pause = 100) => {
      fire("touchstart", 100, 0);
      for (let i = 1; i <= rows; i++) fire("touchmove", 100 + i * h, i * interval);
      fire("touchend", 0, rows * interval + pause);
    };
    try {
      await write("history\r\n".repeat(150));
      t.scrollToBottom();
      const bottom = t.buffer.active.viewportY;
      drag(2, 100);
      const slow = bottom - t.buffer.active.viewportY;
      drag(10, 8);
      const fast = bottom - t.buffer.active.viewportY - slow;
      t.scrollToBottom();
      fire("touchstart", 100, 0);
      fire("touchmove", 100 + 2 * h, 8);
      await write("\x1b[?1049h\x1b[?1003h\x1b[?1006h");
      fire("touchend", 0, 10);
      await new Promise((resolve) => setTimeout(resolve, 150));
      fire("touchstart", 100, 0);
      await write("\x1b[?1003l");
      fire("touchmove", 100 + 2 * h, 8);
      await write("\x1b[?1003h");
      fire("touchmove", 100 + 4 * h, 16);
      fire("touchend", 0, 18);
      const modeInput = sent;
      sent = "";
      const session = state.attached;
      const switchSession = async (id) => {
        if (state.attached === id) throw new Error("expected a different session");
        showSolo(id);
        const deadline = performance.now() + timeout;
        while (!pane.drawn) {
          if (performance.now() > deadline) throw new Error("session replay timed out");
          await new Promise(requestAnimationFrame);
        }
        await write("\x1b[?1049h\x1b[?1003h\x1b[?1006h");
        if (state.attached !== id || state.solo.term !== t || t.modes.mouseTrackingMode === "none") {
          throw new Error("expected the selected session in wheel mode on the same terminal");
        }
      };
      fire("touchstart", 100, 0);
      await switchSession(other);
      fire("touchmove", 100 + 2 * h, 8);
      await switchSession(session);
      fire("touchmove", 100 + 4 * h, 16);
      fire("touchend", 0, 18);
      await new Promise((resolve) => setTimeout(resolve, 150));
      const redirected = sent;
      sent = "";
      const wheels = () => (sent.match(/\x1b\[<64;\d+;\d+M/g) || []).length;
      drag(10, 8, 0);
      const direct = wheels();
      await new Promise((resolve) => setTimeout(resolve, 600));
      const coast = wheels() - direct;
      await write("\x1b[?1003l\x1b[?1006l");
      sent = "";
      drag(2, 8, 0);
      await new Promise((resolve) => setTimeout(resolve, 150));
      return { slow, fast, modeInput, redirected, direct, coast, arrows: sent };
    } finally {
      await write("\x1b[?1003l\x1b[?1006l\x1b[?1049l");
      pane.input = input;
    }
  }, [sids[1], SETTLE_MS]);
  check(swipe.slow === 2 && swipe.fast >= 18, "phone: precise slow drag and accelerated history " + JSON.stringify(swipe));
  check(swipe.modeInput === "", "phone: changed scroll mode cancels swipe " + JSON.stringify(swipe.modeInput));
  check(swipe.redirected === "", "phone: changed session cancels swipe " + JSON.stringify(swipe.redirected));
  check(swipe.direct === 10 && swipe.coast > 0 && swipe.coast <= 24, "phone: one wheel report per row and bounded momentum " + JSON.stringify(swipe));
  check(swipe.arrows === "\x1b[A".repeat(2), "phone: alternate screen arrows stop on release " + JSON.stringify(swipe.arrows));
  await mp.evaluate((id) => { location.hash = `session=${id}`; }, sids[1]);
  await mp.waitForFunction((id) => state.attached === id, sids[1], { timeout: SETTLE_MS });
  await mp.waitForTimeout(600);
  await api("POST", `/api/sessions/${sids[1]}/input`, {
    data: "clear; printf '%s\\n' 'prose before' '| Service | Region | Status | Owner | Notes about the row |' '| api | us-east-1 | healthy | platform | rotated certs on the twentieth |' 'prose after'\r",
  });
  await mp.waitForTimeout(800);
  await mp.tap("#text-toggle");
  await mp.waitForSelector("#textview:not([hidden])", { timeout: SETTLE_MS });
  const tables = await mp.evaluate(() => {
    const box = document.querySelector("#tv-text");
    const runs = [...box.querySelectorAll(".tv-table")];
    const rows = runs.flatMap((r) => r.textContent.split("\n")).filter((l) => l.includes("| api |"));
    return {
      runs: runs.length,
      unwrapped: runs.every((r) => getComputedStyle(r).whiteSpace === "pre"),
      rows: rows.length,
      prose: getComputedStyle(box).whiteSpace,
      after: box.textContent.includes("\nprose after"),
    };
  });
  check(tables.runs >= 1 && tables.unwrapped && tables.rows === 1 && tables.prose === "pre-wrap" && tables.after,
    `phone: the text view keeps a table's columns and wraps the prose (${JSON.stringify(tables)})`);
  await mp.tap("#tv-close");
  const both = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const dp = await both.newPage();
  await dp.goto(`${base}/login?token=${token}#session=${sids[1]}`);
  await dp.waitForFunction((id) => state.attached === id, sids[1], { timeout: SETTLE_MS });
  await dp.waitForTimeout(1200);
  const liveOf = async () => (await api("GET", "/api/sessions")).sessions.find((x) => x.id === sids[1]).live;
  const deskCols = await dp.evaluate(() => state.solo ? state.solo.term.cols : [...state.panes.values()].find((p) => p.sessionId === state.attached).term.cols);
  await mp.setViewportSize({ width: 390, height: 700 });
  await mp.waitForTimeout(800);
  const followed = await mp.evaluate(() => ({
    following: document.querySelector(".pane-term").classList.contains("following"),
    cols: state.solo.term.cols,
    right: document.querySelector(".pane-term").classList.contains("clip-right"),
  }));
  const shared = await liveOf();
  check(followed.following && followed.right && shared.cols === deskCols && followed.cols === deskCols,
    `phone: beside a desktop, it follows the desktop's columns (${JSON.stringify({ followed, deskCols, pty: shared.cols })})`);
  const panned = await mp.evaluate(() => {
    const room = state.solo.panRoom();
    const moved = state.solo.panBy(120);
    return { room, moved, transform: state.solo.term.element.style.transform };
  });
  check(panned.room > 0 && panned.moved && /translateX\(-\d/.test(panned.transform), `phone: a terminal wider than the phone pans sideways (${JSON.stringify(panned)})`);
  await both.close();
  await mp.waitForFunction(() => !document.querySelector(".pane-term").classList.contains("following"), null, { timeout: 10000 }).catch(() => {});
  await mp.setViewportSize({ width: 390, height: 844 });
  await mp.waitForTimeout(800);
  const alone = { cols: await mp.evaluate(() => state.solo.term.cols), pty: (await liveOf()).cols };
  check(alone.cols < deskCols && alone.pty === alone.cols, `phone: alone again, it fits the PTY to itself (${JSON.stringify(alone)})`);
  const blocked = await mp.evaluate(() => {
    const targets = [
      ...document.querySelectorAll(".menu-toggle, #cmd-toggle, #keybar .kb-key, .pane-chip"),
    ].filter((n) => n.offsetParent !== null);
    const bad = [];
    for (const node of targets) {
      const r = node.getBoundingClientRect();
      const x = r.left + r.width / 2;
      const y = r.top + r.height / 2;
      if (x < 0 || y < 0 || x > innerWidth || y > innerHeight) continue;
      const row = node.closest(".kb-keys");
      if (row) {
        const box = row.getBoundingClientRect();
        if (x < box.left || x > box.right) continue;
      }
      const hit = document.elementFromPoint(x, y);
      const ok = hit && (node.contains(hit) || (node.matches(".kb-key") && hit.closest(".kb-key") && !hit.closest(".dot")));
      if (!ok) bad.push(`${node.className}:${node.textContent.trim().slice(0, 12)} under ${hit ? hit.tagName + "." + hit.className : "nothing"} @${Math.round(x)},${Math.round(y)}`);
    }
    return bad;
  });
  check(blocked.length === 0, `phone: no control is covered (${blocked.join(", ")})`);
  const undersized = await mp.evaluate(() => [
    ...document.querySelectorAll(".menu-toggle, #cmd-toggle, #flip-toggle, #fw-toggle, #keybar .kb-primary .kb-key, .pane-chip"),
  ].filter((n) => n.offsetParent !== null)
    .map((n) => [n.className.split(" ")[0] || n.id, Math.round(n.getBoundingClientRect().height)])
    .filter(([, h]) => h < 44));
  check(undersized.length === 0, `phone: tap targets at least 44px tall (${JSON.stringify(undersized)})`);
  const narrowTargets = await mp.evaluate(() => [
    ...document.querySelectorAll(".menu-toggle, #cmd-toggle, #flip-toggle, #rv-toggle, #keybar .kb-second .kb-key, .qa, .qa-esc"),
  ].filter((n) => n.offsetParent !== null)
    .map((n) => [n.id || n.className.split(" ")[0], Math.round(n.getBoundingClientRect().width), Math.round(n.getBoundingClientRect().height)])
    .filter(([, w, h]) => w < 44 || h < 44));
  check(narrowTargets.length === 0, `phone: icon and second-row targets at least 44x44 (${JSON.stringify(narrowTargets)})`);
  for (const width of [360, 375, 390, 430]) {
    await mp.setViewportSize({ width, height: 844 });
    await mp.waitForTimeout(300);
    const fit = await mp.evaluate(() => {
      const bad = [];
      const row = document.querySelector("#keybar .kb-primary");
      const box = row.getBoundingClientRect();
      if (row.scrollWidth > row.clientWidth + 0.5) bad.push(`row scrolls ${row.scrollWidth} > ${row.clientWidth}`);
      if (box.right > innerWidth + 0.5) bad.push(`row ends at ${Math.round(box.right)} past ${innerWidth}`);
      for (const key of row.querySelectorAll(".kb-key")) {
        const r = key.getBoundingClientRect();
        const name = key.textContent.trim();
        if (r.left < box.left - 0.5 || r.right > box.right + 0.5) bad.push(`${name} outside the row (${Math.round(r.left)}..${Math.round(r.right)})`);
        if (r.width < 44 || r.height < 44) bad.push(`${name} ${r.width.toFixed(1)}x${r.height.toFixed(1)}`);
      }
      const quick = document.querySelector("#quick");
      const was = { hidden: quick.hidden, html: quick.innerHTML };
      quick.hidden = false;
      quick.innerHTML = '<div class="qa-head"><div class="qa-question"><b>blocked</b> Run rm?</div><button type="button" class="qa-esc">esc</button></div>'
        + '<div class="qa-options"><button type="button" class="qa">1. Yes</button><button type="button" class="qa">2. Yes, and don\'t ask again</button><button type="button" class="qa">3. No</button></div>';
      for (const open of [false, true]) {
        document.body.classList.toggle("kb-open", open);
        for (const node of quick.querySelectorAll(".qa, .qa-esc")) {
          if (node.offsetParent === null) continue;
          const r = node.getBoundingClientRect();
          if (r.width < 44 || r.height < 44) bad.push(`${open ? "kb-open " : ""}${node.className} ${r.width.toFixed(1)}x${r.height.toFixed(1)}`);
        }
      }
      document.body.classList.remove("kb-open");
      quick.innerHTML = was.html;
      quick.hidden = was.hidden;
      return bad;
    });
    check(fit.length === 0, `phone ${width}: the first key row fits, keys and quick answers at least 44x44 (${fit.join(", ")})`);
    if (width === 360) await mp.screenshot({ path: path.join(out, "phone-360-keys.png") });
  }
  await mp.setViewportSize({ width: 390, height: 844 });
  await mp.evaluate(() => {
    const set = (sel, text) => { const n = document.querySelector(sel); n.hidden = false; if (text) n.textContent = text; };
    set("#meter-usage", "65.0k tok · $0.51 · sonnet-5-5");
    set("#crumb-status", "blocked");
    document.querySelector("#crumb-status").className = "agent-pill blocked";
    set("#crumb-why");
  });
  await mp.waitForTimeout(300);
  const headerHits = await mp.evaluate(() => {
    const bad = [];
    for (const sel of ["#crumb-session", "#crumb-status", "#crumb-why", ".menu-toggle", "#cmd-toggle"]) {
      const node = document.querySelector(sel);
      if (!node || node.offsetParent === null) continue;
      const r = node.getBoundingClientRect();
      for (const x of [r.left + 2, r.left + r.width / 2, r.right - 2]) {
        const hit = document.elementFromPoint(x, r.top + r.height / 2);
        if (!hit || !(node === hit || node.contains(hit))) bad.push(`${sel} @${Math.round(x)} under ${hit ? hit.id || hit.className : "nothing"}`);
      }
      if (r.right > innerWidth + 1) bad.push(`${sel} off screen`);
    }
    return bad;
  });
  check(headerHits.length === 0, `phone: header with usage keeps name, status and why? whole (${headerHits.join(", ")})`);
  await mp.evaluate(() => {
    for (const id of ["share-toggle", "rec-toggle", "flip-toggle", "rv-toggle", "fw-toggle"]) document.getElementById(id).hidden = false;
    document.getElementById("rec-label").textContent = "rec 0:42";
  });
  for (const width of [390, 430]) {
    await mp.setViewportSize({ width, height: 844 });
    await mp.waitForTimeout(300);
    const crowded = await mp.evaluate(() => {
      for (const id of ["share-toggle", "rec-toggle", "flip-toggle", "rv-toggle", "fw-toggle", "crumb-status", "crumb-why"]) document.getElementById(id).hidden = false;
      const bad = [];
      for (const sel of ["#crumb-session", "#crumb-status", "#crumb-why"]) {
        const node = document.querySelector(sel);
        const r = node.getBoundingClientRect();
        const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
        if (!hit || !(node === hit || node.contains(hit))) bad.push(`${sel} under ${hit ? hit.id || hit.className : "nothing"}`);
        if (r.right > innerWidth + 1) bad.push(`${sel} off screen`);
      }
      const name = document.querySelector("#crumb-session").getBoundingClientRect().width;
      if (name < 100) bad.push(`name only ${Math.round(name)}px`);
      return bad;
    });
    check(crowded.length === 0, `phone ${width}: every header pill shown, the name, status and why? stay whole (${crowded.join(", ")})`);
  }
  await mp.setViewportSize({ width: 390, height: 844 });
  await mp.screenshot({ path: path.join(out, "phone-solo.png") });
  await mp.locator(".menu-toggle").tap();
  await mp.waitForFunction(() => document.body.classList.contains("side-open"), null, { timeout: 5000 }).then(
    () => check(true, "phone: menu opens the sessions sidebar"),
    () => check(false, "phone: menu opens the sessions sidebar"),
  );
  await mp.screenshot({ path: path.join(out, "phone-sidebar.png") });
  const twice = await mp.evaluate((id) => {
    const needs = [...document.querySelectorAll("#attention .attn-row[data-id]")].map((r) => r.dataset.id);
    return {
      needs: needs.includes(id),
      again: needs.filter((n) => document.querySelector(`#workspaces .session[data-id="${n}"]`)),
    };
  }, agent.id);
  check(twice.needs && twice.again.length === 0, `phone: a session in Needs you is not listed again (${JSON.stringify(twice)})`);
  const folded = await mp.evaluate(() => ({
    toggle: Math.round(document.querySelector("#side-more-toggle").getBoundingClientRect().height),
    shown: [...document.querySelectorAll("#side-more .chip")].filter((n) => n.offsetParent !== null).length,
  }));
  check(folded.toggle >= 44 && folded.shown === 0, `phone: More is one 44px rail tool, folded (${JSON.stringify(folded)})`);
  await mp.locator("#side-more-toggle").tap();
  await mp.waitForTimeout(500);
  const unfolded = await mp.evaluate(() => {
    const bad = [];
    const chips = [...document.querySelectorAll("#side-more .chip")].filter((n) => !n.hidden);
    for (const n of chips) {
      if (n.offsetParent === null) { bad.push(`${n.id || n.dataset.action} hidden`); continue; }
      const r = n.getBoundingClientRect();
      const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      if (!hit || !n.contains(hit)) bad.push(`${n.id || n.dataset.action} covered`);
      if (r.height < 44 || r.width < 44) bad.push(`${n.id || n.dataset.action} ${Math.round(r.width)}x${Math.round(r.height)}`);
      if (r.top < 0 || r.bottom > innerHeight || r.right > innerWidth) bad.push(`${n.id || n.dataset.action} cut off`);
      if (!n.textContent.trim()) bad.push(`${n.id || n.dataset.action} has no name`);
    }
    return { count: chips.length, expanded: document.querySelector("#side-more-toggle").getAttribute("aria-expanded"), bad };
  });
  check(unfolded.count >= 7 && unfolded.expanded === "true" && unfolded.bad.length === 0, `phone: More unfolds every utility as a 44px row (${JSON.stringify(unfolded)})`);
  await mp.screenshot({ path: path.join(out, "phone-sidebar-more.png") });
  await mp.locator('#side-more [data-action="machines"]').tap();
  await mp.waitForTimeout(400);
  const refolded = await mp.evaluate(() => document.querySelector("#side-more-toggle").getAttribute("aria-expanded"));
  check(refolded === "false", `phone: picking a utility folds More again (${refolded})`);
  await mp.keyboard.press("Escape");
  await mp.waitForTimeout(300);
  const crowded = [];
  const crowdWs = {};
  for (const [name, n] of [["crowd", 3], ["stray", 1]]) {
    const dir = path.join(tmp, "code", name);
    fs.mkdirSync(path.join(dir, ".git"), { recursive: true });
    const ws = await api("POST", "/api/workspaces", { name, folders: [dir] });
    crowdWs[name] = ws.id;
    for (let i = 0; i < n; i++) {
      crowded.push(await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", prompt: "polish", name: `${name}-${i}`, cols: 80, rows: 24 }));
      await booted(api, crowded.at(-1).id);
    }
  }
  const stray = crowded[crowded.length - 1];
  if (!(await mp.evaluate(() => document.body.classList.contains("side-open")))) await mp.locator(".menu-toggle").tap();
  await mp.waitForFunction((id) => !!document.querySelector(`#attention .attn-row[data-id="${id}"]`), stray.id, { timeout: 15000 }).catch(() => {});
  const badges = await mp.evaluate((ids) => Object.fromEntries(Object.entries(ids).map(([name, id]) =>
    [name, document.querySelector(`#rail-tiles .rail-tile[data-id="${id}"] .rail-badge`)?.textContent || null])), crowdWs);
  check(badges.crowd === "3" && badges.stray === "1", `phone: each rail tile counts its blocked agents (${JSON.stringify(badges)})`);
  await mp.locator(`#rail-tiles .rail-tile[data-id="${crowdWs.stray}"]`).tap();
  await mp.waitForTimeout(300);
  const strayList = await mp.evaluate((id) => ({
    row: !!document.querySelector(`#workspaces .session[data-id="${id}"].needs-you`),
    elsewhere: document.querySelector(".list-elsewhere")?.textContent || null,
    height: Math.round(document.querySelector(".list-elsewhere")?.getBoundingClientRect().height || 0),
  }), stray.id);
  check(strayList.row && /need you elsewhere/.test(strayList.elsewhere || "") && strayList.height >= 44, `phone: a tile's list holds its blocked agent and says what needs you elsewhere (${JSON.stringify(strayList)})`);
  await mp.locator(".list-elsewhere").tap();
  await mp.waitForTimeout(300);
  const backAll = await mp.evaluate(() => ({ all: document.querySelector("#rail-all").classList.contains("on"), needs: getComputedStyle(document.querySelector("#attention")).display !== "none" }));
  check(backAll.all && backAll.needs, `phone: "need you elsewhere" goes back to Everything (${JSON.stringify(backAll)})`);
  await mp.screenshot({ path: path.join(out, "phone-needs-tiles.png") });
  for (const s of crowded) await api("DELETE", `/api/sessions/${s.id}`);
  for (const id of Object.values(crowdWs)) await api("DELETE", `/api/workspaces/${id}`);
  await mp.waitForTimeout(500);
  await mp.goto(`${base}/login?token=${token}#session=${agent.id}`);
  await mp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  await mp.waitForTimeout(800);
  await drawerChecks(mp, "phone", true);
  await glyphChecks(mp, "phone");
  await api("POST", `/api/sessions/${sids[1]}/record/start`);
  await api("POST", `/api/sessions/${sids[1]}/input`, { data: "echo recorded\r" });
  await screenShows(api, sids[1], (lines) => lines.some((l) => l.trim() === "recorded"), 15000);
  const recording = (await api("POST", `/api/sessions/${sids[1]}/record/stop`)).recording;
  const share = await api("POST", "/api/shares", { session_id: sids[1], expires_in: 600 });
  const tapTargets = (page) => page.evaluate(() => [
    ...document.querySelectorAll("button, a[href], input, select, summary, [role=button]"),
  ].filter((n) => n.offsetParent !== null || getComputedStyle(n).position === "fixed")
    .map((n) => {
      const target = n.closest("label") || n;
      const r = target.getBoundingClientRect();
      return [n.id || n.className || n.tagName, Math.round(r.width), Math.round(r.height)];
    })
    .filter(([, w, h]) => w > 0 && (w < 44 || h < 44)));
  await mp.goto(`${base}/replay#${encodeURIComponent(recording.name)}`);
  await mp.waitForSelector(".xterm", { timeout: SETTLE_MS });
  await mp.waitForTimeout(800);
  await glyphChecks(mp, "phone /replay");
  await exactTextChecks(mp, "phone /replay", [".xterm-rows"]);
  const replaySmall = await tapTargets(mp);
  check(replaySmall.length === 0, `phone: /replay tap targets at least 44x44 (${JSON.stringify(replaySmall)})`);
  await mp.screenshot({ path: path.join(out, "phone-replay.png") });
  const viewer = await phone.newPage();
  await viewer.goto(`${base}/share/${share.credential}`);
  await viewer.waitForSelector(".xterm", { timeout: SETTLE_MS });
  await viewer.waitForTimeout(800);
  await glyphChecks(viewer, "phone /share");
  await exactTextChecks(viewer, "phone /share", [".xterm-rows"]);
  const shareSmall = await tapTargets(viewer);
  check(shareSmall.length === 0, `phone: /share tap targets at least 44x44 (${JSON.stringify(shareSmall)})`);
  await viewer.screenshot({ path: path.join(out, "phone-share.png") });
  await phone.close();

  const compAgent = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "comp agent", prompt: "polish", cols: 100, rows: 30 });
  const comp = await api("POST", `/api/sessions/${compAgent.id}/companion`, { cols: 100, rows: 30 });
  for (const touch of [true, false]) {
    const label = touch ? "phone" : "phone width, mouse";
    const cc = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: touch, hasTouch: touch, deviceScaleFactor: 2 });
    const cp = await cc.newPage();
    await cp.goto(`${base}/login?token=${token}#session=${comp.id}`);
    await cp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
    await cp.waitForSelector(`#attention .attn-row[data-id="${compAgent.id}"]`, { timeout: 10000 }).catch(() => {});
    await cp.locator(".menu-toggle").click();
    await cp.waitForFunction(() => document.body.classList.contains("side-open"), null, { timeout: SETTLE_MS });
    await cp.waitForTimeout(300);
    const row = cp.locator(`#workspaces .session[data-id="${comp.id}"]`);
    await row.scrollIntoViewIfNeeded();
    if (!touch) await row.hover();
    const got = await cp.evaluate((id) => {
      const short = [...document.querySelectorAll("#workspaces .session")].filter((n) => n.offsetParent !== null)
        .map((n) => [n.querySelector(".session-name")?.textContent, Math.round(n.getBoundingClientRect().height)]).filter(([, h]) => h < 44);
      const r = document.querySelector(`#workspaces .session[data-id="${id}"]`);
      const name = r.querySelector(".session-name").getBoundingClientRect();
      const mid = (b) => b.top + b.height / 2;
      const buttons = [...r.querySelectorAll(".session-actions button")].filter((n) => n.offsetParent !== null).map((n) => n.getBoundingClientRect());
      return {
        short,
        buttons: buttons.length,
        small: buttons.filter((b) => b.width < 44 || b.height < 44).length,
        offLine: buttons.filter((b) => Math.abs(mid(b) - mid(name)) > 6).length,
        height: Math.round(r.getBoundingClientRect().height),
      };
    }, comp.id);
    check(got.short.length === 0, `${label}: every session row at least 44px tall (${JSON.stringify(got.short)})`);
    check(got.buttons === 3 && got.small === 0 && got.offLine === 0 && got.height < 60,
      `${label}: a companion's actions are 44x44 on its one line (${JSON.stringify(got)})`);
    const headBad = await listHeadClear(cp);
    check(headBad.length === 0, `${label}: the list head's count and title are not under its tools (${JSON.stringify(headBad)})`);
    await cp.screenshot({ path: path.join(out, `phone-companion-${touch ? "touch" : "mouse"}.png`) });
    await cc.close();
  }
  {
    const dc = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const dp = await dc.newPage();
    await dp.goto(`${base}/login?token=${token}#session=${comp.id}`);
    await dp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
    await dp.locator(`#workspaces .session[data-id="${comp.id}"]`).click();
    await dp.locator(`#rail-tiles .rail-tile[data-id="${ws.id}"]`).click();
    await dp.locator(".list-head").hover();
    await dp.waitForTimeout(250);
    const bad = await listHeadClear(dp);
    const count = await dp.evaluate(() => document.querySelector(".list-head .ws-count")?.textContent || "");
    check(bad.length === 0 && count.length > 1, `desktop: a hovered workspace list's count "${count}" is whole beside its tools (${JSON.stringify(bad)})`);
    await dp.screenshot({ path: path.join(out, "desktop-ws-tools.png") });
    await dc.close();
  }
  {
    const tc = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true, deviceScaleFactor: 2 });
    const tp = await tc.newPage();
    await tp.goto(`${base}/login?token=${token}#session=${comp.id}`);
    await tp.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
    await tp.locator(".menu-toggle").tap();
    await tp.waitForFunction(() => document.body.classList.contains("side-open"), null, { timeout: SETTLE_MS });
    await tp.waitForTimeout(300);
    const other = tp.locator("#workspaces .session:not(.active):visible").first();
    const otherId = await other.getAttribute("data-id");
    await other.scrollIntoViewIfNeeded();
    const box = await other.boundingBox();
    await tp.touchscreen.tap(box.x + box.width / 2, box.y + box.height / 2);
    await tp.waitForFunction((id) => state.attached === id, otherId, { timeout: 3000 }).catch(() => {});
    const picked = await tp.evaluate(() => ({ attached: state.attached, inspector: !document.querySelector("#inspector").hidden }));
    check(picked.attached === otherId && !picked.inspector,
      `phone: a tap on a non-active row's centre attaches it, not its Details (${JSON.stringify(picked)})`);
    await tc.close();
  }
  await api("DELETE", `/api/sessions/${comp.id}`);
  await api("DELETE", `/api/sessions/${compAgent.id}`);

  for (const touch of [true, false]) {
    const sc = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: touch, hasTouch: touch, deviceScaleFactor: 2 });
    const sp = await sc.newPage();
    await sp.goto(`${base}/login?token=${token}`);
    await sp.waitForSelector("#empty:not([hidden]) .empty-actions button", { timeout: SETTLE_MS });
    const small = await sp.evaluate(() => [...document.querySelectorAll("#empty button")].filter((b) => b.offsetParent !== null)
      .map((b) => [b.textContent.trim(), Math.round(b.getBoundingClientRect().height)]).filter(([, h]) => h < 44));
    check(small.length === 0, `${touch ? "phone" : "phone width, mouse"}: start screen buttons at least 44px tall (${JSON.stringify(small)})`);
    await sp.screenshot({ path: path.join(out, `phone-start-${touch ? "touch" : "mouse"}.png`) });
    await sc.close();
  }

  const watch = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "watch", cols: 100, rows: 30 });
  const seenCtx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const seenPage = await seenCtx.newPage();
  await seenPage.clock.install();
  await seenPage.goto(`${base}/login?token=${token}`);
  await seenPage.waitForURL(`${base}/`);
  await seenPage.goto(`${base}/#session=${watch.id}`);
  await seenPage.waitForSelector("#terminal .pane.focused .xterm", { timeout: SETTLE_MS });
  await seenPage.waitForTimeout(1500);
  const say = (text) => execFileSync(fw, ["hub", "send", "--state-dir", state, watch.id, `${text}\n`]);
  const statusOf = async () => ((await api("GET", `/api/sessions/${watch.id}`)).agent || {}).status;
  const statusIs = (want) => until(`watch is ${want}`, async () => ((await statusOf()) === want ? want : null), 15000, 50).catch(statusOf);
  const pageSees = (id, want) => until(`the page sees ${id} ${want}`, () => seenPage.evaluate(([s, w]) => (agentStatus(sessionById(s)) || {}).status === w, [id, want]), 15000, 50).catch(() => {});
  say("e2e-go");
  await statusIs("working");
  await pageSees(watch.id, "working");
  await seenPage.clock.fastForward("06:00");
  await seenPage.waitForTimeout(500);
  say("e2e-stop");
  let got = await statusIs("idle");
  check(got === "idle", `seen: a turn watched for 6 quiet minutes is seen when it ends (${got})`);
  await seenPage.clock.fastForward("06:00");
  await seenPage.waitForTimeout(500);
  say("e2e-go");
  await statusIs("working");
  await seenPage.waitForTimeout(500);
  say("e2e-stop");
  got = await statusIs("done");
  await seenPage.waitForTimeout(500);
  got = await statusOf();
  check(got === "done", `seen: a turn that started and ended while nobody was here stays done (${got})`);
  await seenPage.mouse.move(700, 400);
  await seenPage.mouse.move(720, 420);
  got = await statusIs("idle");
  check(got === "idle", `seen: someone back at the page sees it (${got})`);
  say("e2e-go");
  await statusIs("working");
  await seenPage.waitForTimeout(500);
  await seenPage.clock.fastForward("31:00");
  await seenPage.waitForTimeout(500);
  say("e2e-stop");
  await statusIs("done");
  await seenPage.waitForTimeout(500);
  got = await statusOf();
  check(got === "done", `seen: a turn watched past 30 quiet minutes counts as away (${got})`);
  await seenPage.evaluate(() => window.dispatchEvent(new Event("focus")));
  got = await statusIs("idle");
  check(got === "idle", `seen: focusing the window counts as back (${got})`);
  const wsSplit = await api("POST", "/api/workspaces", { name: "e2e-watch", folders: [repo] });
  const pair = [];
  for (const name of ["wa", "wb"]) pair.push(await api("POST", "/api/sessions", { workspace_id: wsSplit.id, kind: "claude", name, cols: 80, rows: 30 }));
  await api("PUT", `/api/workspaces/${wsSplit.id}/layout`, {
    rev: 0,
    tabs: [{ id: "s1", name: "pair", root: split("right", 0.5, pane("sa", pair[0].id), pane("sb", pair[1].id)) }],
  });
  await seenPage.goto(`${base}/#session=${pair[0].id}`);
  await seenPage.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
  await seenPage.waitForTimeout(1500);
  const onStage = await seenPage.evaluate(() => document.querySelectorAll("#terminal .pane .xterm").length);
  check(onStage === 2, `seen: the split shows both agents, a layout saved before this page heard of them (${onStage})`);
  const sayTo = (id, text) => execFileSync(fw, ["hub", "send", "--state-dir", state, id, `${text}\n`]);
  const statusFor = async (id) => ((await api("GET", `/api/sessions/${id}`)).agent || {}).status;
  const untilFor = (id, want) => until(`${id} is ${want}`, async () => ((await statusFor(id)) === want ? want : null), 15000, 50).catch(() => statusFor(id));
  await seenPage.mouse.move(600, 400);
  await seenPage.mouse.move(640, 420);
  sayTo(pair[0].id, "e2e-go");
  await untilFor(pair[0].id, "working");
  await pageSees(pair[0].id, "working");
  await seenPage.clock.fastForward("06:00");
  await seenPage.waitForTimeout(500);
  sayTo(pair[1].id, "e2e-go");
  await untilFor(pair[1].id, "working");
  await pageSees(pair[1].id, "working");
  sayTo(pair[0].id, "e2e-stop");
  got = await untilFor(pair[0].id, "idle");
  check(got === "idle", `seen: the watched pane of a split is seen when it ends (${got})`);
  await seenPage.waitForTimeout(500);
  sayTo(pair[1].id, "e2e-stop");
  await untilFor(pair[1].id, "done");
  await seenPage.waitForTimeout(500);
  got = await statusFor(pair[1].id);
  check(got === "done", `seen: a split pane's turn started while nobody was here stays done (${got})`);
  for (const s of pair) await api("DELETE", `/api/sessions/${s.id}`);
  await seenPage.waitForFunction((ids) => ids.every((id) => !sessionById(id)), pair.map((s) => s.id), { timeout: SETTLE_MS });
  await seenPage.goto(`${base}/#session=${watch.id}`);
  await seenPage.waitForSelector("#terminal .pane.focused .xterm", { timeout: SETTLE_MS }).catch(async (error) => {
    const seen = await seenPage.evaluate((ws) => ({
      hash: location.hash, attached: state.attached, view: state.view, stageView: state.stageView, focusId: state.focusId,
      notice: state.notice, panes: [...document.querySelectorAll("#terminal .pane")].map((p) => p.className),
      layout: JSON.stringify(state.layouts[ws]), confirmed: JSON.stringify(state.confirmed[ws]), queue: (state.layoutQueue[ws] || []).length,
      view_: JSON.stringify(viewOf(ws)), known: state.sessions.map((s) => s.name),
    }), ws.id).catch((e) => String(e));
    throw new Error(`${error.message}\n${JSON.stringify(seen, null, 1)}`);
  });
  await seenPage.waitForTimeout(1500);
  const stateOf = async () => ((await api("GET", `/api/sessions/${watch.id}`)).agent || {}).state;
  const untilState = async (want) => {
    await until(`watch is in state ${want}`, async () => (await stateOf()) === want, 15000, 50).catch(() => {});
    return stateOf();
  };
  const shownNow = () => seenPage.evaluate((id) => {
    const row = document.querySelector(`#workspaces li.session[data-id="${id}"]`);
    return {
      state: (agentStatus(sessionById(id)) || {}).state,
      dot: row ? row.querySelector(".glyph .dot").className : "",
      fact: row ? (row.querySelector(".session-state") || {}).textContent || "" : "",
      pill: document.querySelector("#crumb-status").className,
      needs: !!document.querySelector(`#attention .attn-row[data-id="${id}"]`),
    };
  }, watch.id);
  say("e2e-bg");
  got = await untilState("background");
  await seenPage.waitForTimeout(800);
  let shown = await shownNow();
  const looks = (re) => re.test(shown.dot) && re.test(shown.pill);
  check(got === "background" && shown.state === "background" && !shown.needs &&
    ((looks(/\bbackground\b/) && /agent|background/.test(shown.fact)) || (looks(/\bquiet\b/) && /quiet/.test(shown.fact))),
    `states: subagents outliving their turn read background everywhere (${got}, ${JSON.stringify(shown)})`);
  await seenPage.click("#crumb-why");
  await seenPage.waitForSelector("#why-pop .why-legend tr.here", { timeout: 10000 }).catch(() => {});
  const whyLegend = await seenPage.evaluate(() => ({
    rows: document.querySelectorAll("#why-pop .legend tbody tr").length,
    here: (document.querySelector("#why-pop .legend tr.here b") || {}).textContent || "",
  }));
  await seenPage.keyboard.press("Escape");
  await seenPage.click(".list-group-legend").catch(() => {});
  await seenPage.waitForTimeout(300);
  const sideLegend = await seenPage.evaluate(() => {
    const pop = document.querySelector("#legend-pop");
    const box = pop && !pop.hidden ? pop.getBoundingClientRect() : null;
    return {
      rows: pop ? pop.querySelectorAll(".legend tbody tr").length : 0,
      here: (document.querySelector("#legend-pop .legend tr.here b") || {}).textContent || "",
      fits: !!box && box.right <= innerWidth && box.left >= 0,
    };
  });
  await seenPage.keyboard.press("Escape");
  const marked = (h) => h === "background" || h === "quiet Nm";
  check(whyLegend.rows === 11 && marked(whyLegend.here) && sideLegend.rows === 11 && marked(sideLegend.here) && sideLegend.fits,
    `states: the legend opens from why? and the Moving heading, this state marked (${JSON.stringify({ whyLegend, sideLegend })})`);
  say("e2e-bgend");
  await until("the last subagent ends", async () => (await stateOf()) !== "background", 15000, 50).catch(() => {});
  got = await stateOf();
  await seenPage.waitForTimeout(800);
  shown = await shownNow();
  const rest = got === "idle" ? "idle" : "done";
  check((got === "idle" || got === "done") && shown.dot.includes(got === "idle" ? "idle" : "agent-done") && new RegExp(`\\b${rest}\\b`).test(shown.pill),
    `states: the last subagent ending rests it everywhere (${got}, ${JSON.stringify(shown)})`);

  const conversation = (await api("GET", `/api/sessions/${watch.id}`)).agent_session_id;
  const bashOut = Array.from({ length: 20 }, (_, i) => `line ${i + 1}`).join("\n");
  const tline = (o) => JSON.stringify({ sessionId: conversation, timestamp: "2026-11-04T10:00:00.000Z", ...o });
  fs.writeFileSync(path.join(claudeConfig, "projects", "e2e", `${conversation}.jsonl`), [
    tline({ type: "user", uuid: "t-u1", message: { role: "user", content: "run it" } }),
    tline({ type: "assistant", uuid: "t-a1", message: { id: "m-t1", role: "assistant", content: [{ type: "tool_use", id: "toolu_b", name: "Bash", input: { command: "seq 20" } }] } }),
    tline({ type: "user", uuid: "t-u2", message: { role: "user", content: [{ type: "tool_result", tool_use_id: "toolu_b", content: bashOut }] } }),
    tline({ type: "assistant", uuid: "t-a2", message: { id: "m-t2", role: "assistant", content: [{ type: "tool_use", id: "toolu_q", name: "AskUserQuestion", input: { questions: [{ question: "Which color?", options: [{ label: "Red", description: "Warm" }, { label: "Blue", description: "Calm" }] }] } }] } }),
    tline({ type: "user", uuid: "t-u3", message: { role: "user", content: [{ type: "tool_result", tool_use_id: "toolu_q", content: 'User has answered your questions: "Which color?"="Red". You can now continue with the user\'s answers in mind.' }] } }),
    tline({ type: "assistant", uuid: "t-a3", message: { id: "m-t3", role: "assistant", content: [{ type: "text", text: "Red it is." }] } }),
  ].join("\n") + "\n");
  await until("the transcript is indexed", async () => (await api("GET", `/api/sessions/${watch.id}/transcript?before=1&after=1`)).transcript).catch(() => {});
  await seenPage.evaluate((id) => search.openTranscript({ session_id: id, session: "watch", workspace: "e2e", kind: "claude", state: "running" }, 0), watch.id);
  await seenPage.waitForSelector("#tx-body .tx-msg.kind-result", { timeout: SETTLE_MS });
  const results = () => seenPage.evaluate(() => [...document.querySelectorAll("#tx-body .tx-msg.kind-result")].map((a) => ({
    who: a.querySelector(".tx-who").textContent,
    call: (a.querySelector(".tx-call") || {}).textContent || "",
    callCase: a.querySelector(".tx-call") ? getComputedStyle(a.querySelector(".tx-call")).textTransform : "",
    open: a.querySelector("details.tx-result").open,
    lines: a.querySelector(".tx-result pre").textContent.split("\n").length,
    more: (a.querySelector(".tx-expand") || {}).textContent || "",
  })));
  let shownResults = await results();
  check(shownResults.length === 2 && shownResults[0].who === "result · for #1" && shownResults[0].call === "Bash: seq 20" && shownResults[0].callCase === "none" && shownResults[0].open && shownResults[0].lines === 8 && shownResults[0].more === "Show all 20 lines",
    `transcript: a long Bash output is a block cut to 8 lines with an expand (${JSON.stringify(shownResults)})`);
  check(shownResults[1] && shownResults[1].who === "result · for #3" && shownResults[1].call === "AskUserQuestion: Which color?" && shownResults[1].lines === 1 && !shownResults[1].more,
    `transcript: a question's answers show whole (${JSON.stringify(shownResults[1])})`);
  const askCall = await seenPage.evaluate(() => [...document.querySelectorAll("#tx-body .tx-msg.kind-tool")].map((a) => a.querySelector("pre").textContent).find((t) => t.startsWith("AskUserQuestion")));
  check(askCall && askCall.includes("  - question: Which color?") && askCall.includes("      - label: Red") && !askCall.includes("[{"),
    `transcript: a question call reads as its questions and options, not JSON (${JSON.stringify(askCall)})`);
  await seenPage.locator("#tx-body .tx-expand").first().click();
  shownResults = await results();
  check(shownResults[0].lines === 20 && shownResults[0].more === "Show less", `transcript: expanded, the whole output (${JSON.stringify(shownResults[0])})`);
  await seenPage.locator("#tx-body .tx-result > summary").first().click();
  shownResults = await results();
  check(!shownResults[0].open, "transcript: a result block collapses");
  await seenPage.screenshot({ path: path.join(out, "desktop-transcript-results.png") });
  await seenPage.evaluate((id) => search.openTranscript({ session_id: id, session: "watch", workspace: "e2e", kind: "claude", state: "running" }, 2, { text: "line 1", regex: false, caseSensitive: false }), watch.id);
  await seenPage.waitForSelector("#tx-body .tx-result pre mark", { timeout: SETTLE_MS });
  const markedResult = await seenPage.evaluate(() => {
    const pre = document.querySelector("#tx-body .tx-msg.kind-result .tx-result pre");
    return { text: pre.textContent, marks: [...pre.querySelectorAll("mark")].map((m) => m.textContent) };
  });
  check(markedResult.text.startsWith("line 1\nline 2") && !markedResult.text.includes("[object") && markedResult.marks[0] === "line 1",
    `transcript: a search hit's result marks its match (${JSON.stringify(markedResult)})`);
  await seenPage.setViewportSize({ width: 390, height: 844 });
  await seenPage.waitForTimeout(200);
  const phoneHeads = await seenPage.evaluate(() => [...document.querySelectorAll("#tx-body .tx-msg.kind-result")].map((a) => {
    const c = a.querySelector(".tx-call");
    const head = a.querySelector(".tx-msg-head");
    const right = Math.max(...[...head.children].map((n) => n.getBoundingClientRect().right));
    return { call: c.textContent, cut: c.scrollWidth > c.clientWidth, over: right > a.getBoundingClientRect().right + 1 };
  }));
  check(phoneHeads.length === 2 && phoneHeads.every((h) => !h.cut && !h.over), `transcript: on a phone call labels show whole, the header fits (${JSON.stringify(phoneHeads)})`);
  await seenPage.screenshot({ path: path.join(out, "phone-transcript-results.png") });
  await seenPage.setViewportSize({ width: 1440, height: 900 });
  await seenCtx.close();

  {
    const lead = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "sb-lead", cols: 80, rows: 24 });
    await api("PUT", `/api/sessions/${lead.id}/start-policy`, { policy: "allowed" });
    const kids = [];
    for (const name of ["sb-kid-a", "sb-kid-b"]) {
      kids.push(await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name, opened_by: lead.id, cols: 80, rows: 24 }));
    }
    const fin = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "sb-finished", cols: 80, rows: 24 });
    for (const s of [lead, ...kids, fin]) await booted(api, s.id);
    const type = (id, text) => api("POST", `/api/sessions/${id}/input`, { data: `${text}\r` });
    const statusById = async (id) => (await api("GET", `/api/sessions/${id}`)).agent?.status;
    await type(kids[0].id, 'e2e-mcp record_ruling {"text":"No AI trailers.","topic":"commits"}');
    await type(kids[0].id, 'e2e-mcp record_ruling {"text":"Recommend and proceed.","enforced_by":"judgment"}');
    await until("sb-kid-a holds 2 rulings", async () => ((await api("GET", `/api/sessions/${kids[0].id}`)).rulings || []).length === 2).catch(() => {});
    for (const s of [lead, ...kids, fin]) await type(s.id, "e2e-go");
    await until("sb-finished's turn starts", async () => (await statusById(fin.id)) === "working").catch(() => {});
    await type(fin.id, "e2e-stop");
    await until("sb-finished is done", async () => (await statusById(fin.id)) === "done").catch(() => {});
    const sc = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const sp = await sc.newPage();
    await sp.goto(`${base}/login?token=${token}`);
    await sp.waitForFunction((id) => !!document.querySelector(`#workspaces li.session[data-id="${id}"]`), kids[1].id, { timeout: 15000 }).catch(() => {});
    await sp.waitForTimeout(500);
    const tree = await sp.evaluate(({ leadId, kidIds }) => {
      const leadRow = document.querySelector(`#workspaces li.session[data-id="${leadId}"]`);
      const box = leadRow && leadRow.nextElementSibling;
      const rows = [...document.querySelectorAll("#workspaces li.session")];
      const dots = (r) => r.querySelectorAll(":scope > .glyph .dot").length;
      return {
        under: kidIds.map((k) => !!(box && box.matches(".session-kids") && box.querySelector(`li.session.child[data-id="${k}"]`))),
        names: kidIds.map((k) => (document.querySelector(`#workspaces li.session[data-id="${k}"] .session-name`) || {}).textContent),
        roll: leadRow ? (leadRow.querySelector(".session-roll") || {}).textContent || "" : "",
        oneDot: rows.every((r) => dots(r) === 1 && !r.querySelector(":scope > .glyph svg")),
        oneLine: rows.filter((r) => !r.querySelector(".session-detail")).map((r) => Math.round(r.getBoundingClientRect().height)).filter((h) => h > 34),
        chips: document.querySelectorAll("#workspaces .ws-tag, #workspaces .session-progress, #workspaces .session-where").length,
      };
    }, { leadId: lead.id, kidIds: kids.map((k) => k.id) });
    check(tree.under.every(Boolean) && tree.names.join() === "sb-kid-a,sb-kid-b" && /2/.test(tree.roll) && tree.oneDot && !tree.oneLine.length && !tree.chips,
      `sidebar: a lead lists what it started under it by name with a rollup; one line and one dot a row (${JSON.stringify(tree)})`);
    const finished = await sp.evaluate((id) => ({
      line: (document.querySelector("#attention .attn-finished") || {}).textContent || "",
      row: !!document.querySelector(`#attention .attn-row[data-id="${id}"]`),
      listed: !!document.querySelector(`#workspaces li.session[data-id="${id}"]`),
    }), fin.id);
    await sp.click("#attention .attn-finished");
    await sp.waitForTimeout(300);
    const opened = await sp.evaluate((id) => !!document.querySelector(`#attention .attn-row[data-id="${id}"]`), fin.id);
    await sp.click("#attention .attn-finished");
    check(/finished/.test(finished.line) && /sb-finished/.test(finished.line) && !finished.row && !finished.listed && opened,
      `sidebar: a finished turn is one "N finished" line, its row there once tapped (${JSON.stringify({ ...finished, opened })})`);
    await sp.screenshot({ path: path.join(out, "desktop-sidebar-rows.png") });
    const tops = () => sp.evaluate(() => [...document.querySelectorAll("#side-scroll li.session")].map((r) => Math.round(r.getBoundingClientRect().top)).join());
    const before = await tops();
    await sp.locator(`#workspaces li.session[data-id="${kids[0].id}"] .session-name`).hover();
    await sp.waitForSelector("#inspector:not([hidden])", { timeout: 3000 }).catch(() => {});
    const card = await sp.evaluate(() => {
      const c = document.querySelector("#inspector");
      const side = document.querySelector("#sidebar").getBoundingClientRect();
      const r = c.getBoundingClientRect();
      return { shown: !c.hidden, beside: r.left >= side.right - 1, name: (c.querySelector(".insp-name") || {}).textContent, keys: [...c.querySelectorAll(".why-key")].map((k) => k.textContent) };
    });
    const hovered = await sp.evaluate((id) => {
      const r = document.querySelector(`#workspaces li.session[data-id="${id}"]`);
      const name = r.querySelector(".session-name");
      const c = document.querySelector("#inspector");
      return {
        actions: getComputedStyle(r.querySelector(".session-actions")).display,
        cut: name.scrollWidth > name.clientWidth,
        labels: [...c.querySelectorAll(".insp-label")].map((n) => n.textContent),
        ids: /\b[0-9a-f]{32}\b/.test(c.textContent),
        cardActions: [...c.querySelectorAll(".insp-acts button")].map((b) => b.textContent),
      };
    }, kids[0].id);
    check(hovered.actions === "none" && !hovered.cut && !hovered.ids && !hovered.labels.some((l) => /^fw\.(kind|parent)=/.test(l)) && hovered.cardActions.join() === "rename,stop,relaunch,close",
      `sidebar: a hovered row keeps its name whole; its inspector holds the actions and names, not ids or repeated fw.* labels (${JSON.stringify(hovered)})`);
    const head = await sp.evaluate(() => {
      const count = document.querySelector("#attention .attn-count");
      const filter = document.querySelector(".list-filter");
      return { countLines: count ? Math.round(count.getBoundingClientRect().height) : 0, filterWidth: Math.round(filter.getBoundingClientRect().width) };
    });
    check(head.countLines > 0 && head.countLines < 18 && head.filterWidth >= 150,
      `sidebar: Needs you's counts keep one line; the filter has the row's width (${JSON.stringify(head)})`);
    const rulingsRow = async () => sp.evaluate(() => {
      const r = document.querySelector('#inspector [data-wk="rulings"]');
      if (!r) return null;
      const d = r.querySelector("details.why-rules");
      const chip = r.querySelector("summary .chip.danger");
      return {
        summary: (r.querySelector("summary") || {}).textContent,
        closed: !!d && !d.open,
        chip: chip ? chip.textContent : null,
        items: r.querySelectorAll("li").length,
        boxes: [...document.querySelectorAll("#inspector .why-row")].map((n) => { const b = n.getBoundingClientRect(); return [b.left, b.top, b.width, b.height].map(Math.round).join(); }).join("|"),
      };
    });
    const ruled = await rulingsRow();
    if (ruled) await sp.locator('#inspector [data-wk="rulings"] .chip.danger').hover();
    const ruledHover = await rulingsRow();
    check(ruled && ruled.summary === "2 held, 1 unenforced" && ruled.closed && ruled.chip === "1 unenforced" && ruled.items === 2 && ruledHover && ruledHover.boxes === ruled.boxes,
      `inspector: a session's rulings are one closed row, "N held, M unenforced" with M as a danger chip; hovering it moves nothing (${JSON.stringify({ ruled, moved: !ruledHover || ruledHover.boxes !== ruled.boxes })})`);
    await sp.locator('#inspector [data-wk="rulings"] summary').click();
    const unfolded = await sp.evaluate(() => [...document.querySelectorAll('#inspector [data-wk="rulings"] li')].map((li) => li.textContent));
    await sp.waitForTimeout(1500);
    const keptOpen = await sp.evaluate(() => !!document.querySelector('#inspector [data-wk="rulings"] details[open]'));
    check(unfolded.length === 2 && /r1 \[commits\] No AI trailers\. unenforced/.test(unfolded[0]) && /judgment$/.test(unfolded[1]) && keptOpen,
      `inspector: the rulings fold lists each with what enforces it and stays open across refreshes (${JSON.stringify({ unfolded, keptOpen })})`);
    const after = await tops();
    await sp.screenshot({ path: path.join(out, "desktop-sidebar-inspector.png") });
    await sp.keyboard.press("Escape");
    const shut = await sp.evaluate(() => document.querySelector("#inspector").hidden);
    check(card.shown && card.beside && card.name === "sb-kid-a" && card.keys.includes("family") && card.keys.includes("where") && before === after && shut,
      `sidebar: hovering a row floats its inspector beside the list, no row moves, Escape shuts it (${JSON.stringify({ ...card, moved: before !== after, shut })})`);
    await sp.mouse.move(900, 600);
    await sp.focus(`#workspaces li.session[data-id="${lead.id}"]`);
    await sp.keyboard.press("i");
    await sp.waitForTimeout(200);
    const keyed = await sp.evaluate(() => ({
      shown: !document.querySelector("#inspector").hidden,
      name: (document.querySelector("#inspector .insp-name") || {}).textContent,
      family: (document.querySelector('#inspector [data-wk="family"]') || {}).textContent || "",
      rulings: !!document.querySelector('#inspector [data-wk="rulings"]'),
    }));
    await sp.keyboard.press("Escape");
    check(keyed.shown && keyed.name === "sb-lead" && /leads 2 running/.test(keyed.family) && !keyed.rulings,
      `sidebar: I on a focused row opens its inspector; no rulings row when it holds none (${JSON.stringify(keyed)})`);
    await sp.locator(`#workspaces li.session[data-id="${lead.id}"]`).click();
    await sp.waitForTimeout(300);
    await sp.keyboard.press("Alt+/");
    const focused = await sp.evaluate(() => document.activeElement && document.activeElement.id);
    const names = () => sp.evaluate(() => [...document.querySelectorAll("#workspaces li.session .session-name")].map((n) => n.textContent));
    await sp.fill("#list-filter", "sb-kid");
    await sp.waitForTimeout(300);
    const byName = await names();
    await sp.fill("#list-filter", "is:work sb-");
    await sp.waitForTimeout(300);
    const byState = await names();
    await sp.press("#list-filter", "Escape");
    await sp.waitForTimeout(300);
    const cleared = await sp.evaluate(() => ({ value: document.querySelector("#list-filter").value, rows: document.querySelectorAll("#workspaces li.session").length }));
    check(focused === "list-filter" && byName.join() === "sb-kid-a,sb-kid-b" && byState.includes("sb-lead") && byState.includes("sb-kid-b") && !byState.includes("sb-finished") && cleared.value === "" && cleared.rows > 2,
      `sidebar: the filter narrows by name and is:STATE, Alt+/ focuses it, Escape clears it (${JSON.stringify({ focused, byName, byState, cleared })})`);
    const groupNames = () => sp.evaluate(() => [...document.querySelectorAll("#workspaces .list-group .list-group-name")].map((n) => n.textContent));
    await sp.selectOption("#list-sub select.group-by", "@lead");
    await sp.waitForTimeout(300);
    const byLead = await groupNames();
    const leadGroup = await sp.evaluate((id) => {
      const ul = document.querySelector(`#workspaces ul[data-id="group:lead:${id}"]`);
      return ul ? [...ul.querySelectorAll("li.session .session-name")].map((n) => n.textContent) : [];
    }, lead.id);
    await sp.selectOption("#list-sub select.group-by", "@workspace");
    await sp.waitForTimeout(300);
    const byWs = await groupNames();
    const chip = await sp.evaluate(() => { const p = document.querySelector("#list-sub select.group-by"); return p ? p.selectedOptions[0].textContent : ""; });
    await sp.selectOption("#list-sub select.group-by", "");
    await sp.waitForTimeout(300);
    const backByState = (await groupNames()).filter((g) => g === "Moving" || g === "Resting");
    check(byLead.includes("sb-lead") && byLead.includes("no lead") && leadGroup.join() === "sb-lead,sb-kid-a,sb-kid-b" &&
      byWs.includes("e2e") && /workspace/.test(chip) && backByState.length > 0,
      `sidebar: the group-by picker groups by lead (a lead with what it started), by workspace, and back by state (${JSON.stringify({ byLead, leadGroup, byWs, chip, backByState })})`);
    const height = () => sp.evaluate((id) => document.querySelector(`#workspaces li.session[data-id="${id}"]`).getBoundingClientRect().height, kids[1].id);
    const roomy = await height();
    await sp.click("#list-density");
    await sp.waitForTimeout(200);
    const dense = await height();
    await sp.click("#list-density");
    check(dense < roomy, `sidebar: dense rows are shorter (${roomy} -> ${dense})`);
    await sc.close();
    const pc = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
    const ph = await pc.newPage();
    await ph.goto(`${base}/login?token=${token}#session=${kids[0].id}`);
    await ph.waitForSelector("#terminal .pane .xterm", { timeout: SETTLE_MS });
    await ph.locator(".menu-toggle").click();
    await ph.waitForFunction(() => document.body.classList.contains("side-open"), null, { timeout: SETTLE_MS });
    await ph.waitForTimeout(300);
    await ph.locator(`#workspaces li.session[data-id="${kids[0].id}"] [aria-label="Details (I)"]`).tap();
    await ph.waitForTimeout(300);
    const sheet = await ph.evaluate(() => {
      const c = document.querySelector("#inspector");
      const r = c.getBoundingClientRect();
      return { shown: !c.hidden, sheet: c.classList.contains("sheet"), inside: r.left >= 0 && r.right <= innerWidth + 1 && r.bottom <= innerHeight + 1, name: (c.querySelector(".insp-name") || {}).textContent };
    });
    await ph.screenshot({ path: path.join(out, "phone-sidebar-inspector.png") });
    check(sheet.shown && sheet.sheet && sheet.inside && sheet.name === "sb-kid-a", `phone: a row's Details opens its inspector as a sheet (${JSON.stringify(sheet)})`);
    await pc.close();
    const lead2 = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: "sb-lead2", cols: 80, rows: 24 });
    await booted(api, lead2.id);
    await type(lead.id, "e2e-give sb-kid-b sb-lead2");
    await until("sb-kid-b moves to sb-lead2", async () => (await api("GET", `/api/sessions/${kids[1].id}`)).parent === lead2.id).catch(() => {});
    await api("DELETE", `/api/sessions/${lead.id}`);
    const gc = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const gp = await gc.newPage();
    await gp.goto(`${base}/login?token=${token}`);
    await gp.waitForFunction((id) => !!document.querySelector(`#workspaces li.session[data-id="${id}"]`), lead2.id, { timeout: 15000 }).catch(() => {});
    await gp.waitForTimeout(500);
    const given = await gp.evaluate(({ lead2Id, givenId, rootId }) => {
      const leadRow = document.querySelector(`#workspaces li.session[data-id="${lead2Id}"]`);
      const box = leadRow && leadRow.nextElementSibling;
      const root = document.querySelector(`#workspaces li.session[data-id="${rootId}"]`);
      return {
        under: !!(box && box.matches(".session-kids") && box.querySelector(`li.session.child[data-id="${givenId}"]`)),
        rootIsRoot: !!root && !root.classList.contains("child"),
      };
    }, { lead2Id: lead2.id, givenId: kids[1].id, rootId: kids[0].id });
    await gp.locator(`#workspaces li.session[data-id="${kids[1].id}"] .session-name`).hover();
    await gp.waitForSelector("#inspector:not([hidden])", { timeout: 3000 }).catch(() => {});
    given.family = await gp.evaluate(() => (document.querySelector('#inspector [data-wk="family"]') || {}).textContent || "");
    await gp.screenshot({ path: path.join(out, "desktop-sidebar-given.png") });
    await gc.close();
    check(given.under && given.rootIsRoot && /now led by sb-lead2/.test(given.family),
      `sidebar: a given session nests under its new lead once its old lead is removed (${JSON.stringify(given)})`);
    for (const s of [...kids, fin, lead2]) await api("DELETE", `/api/sessions/${s.id}`);
  }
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
fs.rmSync(path.join(tmp, "state"), { recursive: true, force: true });
