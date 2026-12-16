import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { guardPages } from "./lib/guard.mjs";
import { booted, hubListening } from "./lib/hub.mjs";
import { timedChecks, window as cpuWindow } from "./lib/contention.mjs";
import { sleep, until } from "./lib/wait.mjs";

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT || "playwright");

const baseline = process.argv.includes("--baseline");
const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../../..");
const fw = process.env.FW || path.join(root, "target/debug/fw");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-net-"));

const LIMITS = {
  cold_load_over_wire_ms: 2500,
  cold_load_over_wire_ceiling_ms: 10000,
  cold_load_bytes: 1000000,
  reload_first_screen_ms: 6000,
  first_screen_ms: 1500,
  busy_bytes_per_min: 30 * 1024,
  idle_bytes_per_min: 2 * 1024,
  echo_ms: 900,
  reconnect_ms: 3500,
  stall_recover_ms: 12000,
};

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}



const LINK = { downBps: 400000, upBps: 150000, rttMs: 300 };
const BUFFER = 64 * 1024;
function shapingProxy(target) {
  const busyUntil = { down: 0, up: 0 };
  const counted = { down: 0, up: 0 };
  const byPath = new Map();
  const live = new Set();
  let refusing = false;
  function pipe(from, to, dir, bps, conn) {
    const queue = [];
    let inFlight = 0;
    let timer = null;
    let ended = false;
    let onDrained = null;
    const drain = () => {
      timer = null;
      while (queue.length && queue[0].due <= Date.now()) {
        const { piece } = queue.shift();
        inFlight -= piece.length;
        if (!conn.dead && !to.destroyed) to.write(piece);
      }
      if (inFlight <= BUFFER / 2 && from.isPaused()) from.resume();
      if (queue.length) timer = setTimeout(drain, Math.max(0, queue[0].due - Date.now()));
      else if (ended && onDrained) onDrained();
    };
    from.on("data", (chunk) => {
      if (conn.dead) return;
      counted[dir] += chunk.length;
      if (dir === "up" && /^(GET|POST|PUT|DELETE) /.test(chunk.toString("latin1", 0, 8))) {
        const line = chunk.toString("latin1").split("\r\n")[0];
        conn.path = line.split(" ")[1].replace(/[0-9a-f]{32}/g, "ID").replace(/\?.*/, "");
        if (process.env.NETLOG) console.error(`${new Date().toISOString().slice(11, 23)} ${line}`);
      }
      if (dir === "down") byPath.set(conn.path, (byPath.get(conn.path) || 0) + chunk.length);
      for (let at = 0; at < chunk.length; at += 4096) {
        const piece = chunk.subarray(at, at + 4096);
        const start = Math.max(Date.now(), busyUntil[dir]);
        busyUntil[dir] = start + (piece.length * 8 * 1000) / bps;
        queue.push({ piece, due: busyUntil[dir] + LINK.rttMs / 2 });
        inFlight += piece.length;
      }
      if (inFlight > BUFFER) from.pause();
      if (!timer) timer = setTimeout(drain, Math.max(0, queue[0].due - Date.now()));
    });
    return {
      whenDrained(done) {
        ended = true;
        onDrained = done;
        if (!queue.length && !timer) done();
      },
    };
  }
  const server = net.createServer((client) => {
    if (refusing) {
      client.destroy();
      return;
    }
    const upstream = net.connect(target, "127.0.0.1");
    const conn = { path: "?", dead: false };
    const pair = { client, upstream, conn };
    live.add(pair);
    const down = pipe(upstream, client, "down", LINK.downBps, conn);
    const up = pipe(client, upstream, "up", LINK.upBps, conn);
    const closing = (other, flow) => () => {
      if (conn.dead) return;
      flow.whenDrained(() => {
        live.delete(pair);
        other.destroy();
      });
    };
    client.on("error", () => {}).on("close", closing(upstream, up));
    upstream.on("error", () => {}).on("close", closing(client, down));
  });
  return {
    listen: () => new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port))),
    bytes: () => counted.down + counted.up,
    down: () => counted.down,
    paths(since) {
      const now = Object.fromEntries(byPath);
      if (!since) return now;
      const diff = {};
      for (const [k, v] of Object.entries(now)) if (v - (since[k] || 0) > 0) diff[k] = v - (since[k] || 0);
      return diff;
    },
    cut() {
      refusing = true;
      for (const { client, upstream } of live) {
        client.destroy();
        upstream.destroy();
      }
      live.clear();
    },
    restore() {
      refusing = false;
    },
    stall() {
      for (const pair of live) pair.conn.dead = true;
    },
    close: () => new Promise((resolve) => {
      for (const { client, upstream } of live) {
        client.destroy();
        upstream.destroy();
      }
      server.close(resolve);
    }),
  };
}

const bin = path.join(tmp, "bin");
fs.mkdirSync(bin);
const chatty = path.join(tmp, "chatty.sh");
fs.writeFileSync(chatty, `#!/bin/sh
i=0
while :; do
  i=$((i+1))
  for s in '|' '/' '-' '\\\\'; do
    printf '\\r\\033[2K\\033[38;5;208m%s\\033[0m Working... \\033[2m(%ss, esc to interrupt)\\033[0m' "$s" "$i"
    sleep 0.08
  done
  printf '\\r\\033[2K\\033[32m*\\033[0m step %s: \\033[1mreading\\033[0m src/module_%s.rs (%s lines)\\n' "$i" "$((i % 17))" "$((i * 37 % 900))"
done
`, { mode: 0o755 });
fs.writeFileSync(path.join(bin, "claude"), `#!/bin/sh
echo 'fake claude'
printf '> '
while IFS= read -r line; do
  case "$line" in
    work*) sh '${chatty}' & ;;
    quit*) exit 0 ;;
    *) printf 'you said: %s\\n' "$line" ;;
  esac
  printf '> '
done
`, { mode: 0o755 });
const repo = path.join(tmp, "repo");
fs.mkdirSync(repo, { recursive: true });
const state = path.join(tmp, "state");

const port = process.env.PORT ? Number(process.env.PORT) : 0;
let base = "";
let hubPort = 0;
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", String(port), "--no-flywheel"], {
  env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, SHELL: "/bin/sh", FW_BIN: fw },
  stdio: ["ignore", "ignore", "inherit"],
});

const metrics = {};

let browser;
let link;
try {
  ({ port: hubPort, base } = await hubListening(state, hub));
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

  const ws = await api("POST", "/api/workspaces", { name: "net", folders: [repo] });
  const busySession = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", cols: 48, rows: 30 });
  const idle = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", cols: 48, rows: 30 });
  for (const s of [busySession, idle]) await booted(api, s.id);
  await api("POST", `/api/sessions/${busySession.id}/input`, { data: "work", enter: true });
  await sleep(20000);

  link = shapingProxy(hubPort);
  const proxyPort = await link.listen();
  const phoneBase = `http://127.0.0.1:${proxyPort}`;
  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check, { droppedSockets: true });
  const phoneCtx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true, deviceScaleFactor: 2 });
  const page = await phoneCtx.newPage();
  const total = () => link.bytes();
  let t0 = Date.now();

  t0 = Date.now();
  let busy = cpuWindow();
  await page.goto(`${phoneBase}/login?token=${token}`, { timeout: 180000 });
  await page.waitForURL(`${phoneBase}/`, { timeout: 180000 });
  await page.waitForFunction(() => typeof state === "object" && state.sessions && state.sessions.length > 0, null, { timeout: 180000 });
  metrics.cold_load_ms = Date.now() - t0;
  metrics.cold_load_bytes = total();
  metrics.cold_load_wire_ms = Math.round((link.down() * 8 * 1000) / LINK.downBps);
  metrics.cold_load_busy = busy();
  metrics.cold_load_paths = Object.keys(link.paths()).sort();
  await page.waitForTimeout(3000);
  if (process.argv.includes("--full")) {
    await page.evaluate(() => settings.set("terminal.lite", "off", { device: true }));
  }

  const screenText = () => page.evaluate(() => {
    const pane = state.solo;
    if (!pane || !pane.term) return "";
    const buf = pane.term.buffer.active;
    const rows = [];
    for (let y = buf.viewportY; y < buf.viewportY + pane.term.rows; y++) rows.push(buf.getLine(y)?.translateToString(true) || "");
    return rows.join("\n");
  });
  const linkKind = () => page.evaluate(() => state.solo && state.solo.link.kind);

  const busyShown = () => page.waitForFunction(() => {
    const pane = state.solo;
    if (!pane || !pane.term || pane.link.kind !== "attached" || !pane.drawn) return false;
    const buf = pane.term.buffer.active;
    for (let y = buf.viewportY; y < buf.viewportY + pane.term.rows; y++) {
      if (/Working\.\.\./.test(buf.getLine(y)?.translateToString(true) || "")) return true;
    }
    return false;
  }, null, { timeout: 180000, polling: 50 });

  t0 = Date.now();
  let b0 = total();
  busy = cpuWindow();
  await page.evaluate((id) => showSolo(id), busySession.id);
  await busyShown();
  metrics.first_screen_ms = Date.now() - t0;
  metrics.first_screen_bytes = total() - b0;
  metrics.first_screen_busy = busy();
  t0 = Date.now();
  b0 = total();
  busy = cpuWindow();
  await page.evaluate((id) => { location.hash = `session=${id}`; }, busySession.id);
  await page.reload({ timeout: 180000 });
  await busyShown();
  metrics.reload_first_screen_ms = Date.now() - t0;
  metrics.reload_bytes = total() - b0;
  metrics.reload_busy = busy();

  await page.waitForTimeout(3000);
  b0 = total();
  let p0 = link.paths();
  await page.waitForTimeout(30000);
  metrics.busy_bytes_per_min = (total() - b0) * 2;
  metrics.busy_paths = link.paths(p0);

  await page.evaluate((id) => showSolo(id), idle.id);
  await page.waitForFunction(() => state.solo && state.solo.link.kind === "attached" && state.solo.drawn, null, { timeout: 60000 });
  await page.waitForTimeout(5000);
  await page.waitForFunction(() => net.pending() === 0, null, { timeout: 90000, polling: 500 });
  await page.waitForTimeout(3000);
  b0 = total();
  p0 = link.paths();
  await page.waitForTimeout(30000);
  metrics.idle_bytes_per_min = (total() - b0) * 2;
  metrics.idle_paths = link.paths(p0);

  await page.evaluate(() => state.solo.term.focus());
  const echoes = [];
  busy = cpuWindow();
  for (const ch of "qwert") {
    const before = await screenText();
    const count = (s) => s.split(ch).length;
    const t = Date.now();
    await page.keyboard.type(ch);
    await page.waitForFunction(({ ch, n }) => {
      const pane = state.solo;
      const buf = pane.term.buffer.active;
      let text = "";
      for (let y = buf.viewportY; y < buf.viewportY + pane.term.rows; y++) text += buf.getLine(y)?.translateToString(true) || "";
      return text.split(ch).length > n;
    }, { ch, n: count(before.replace(/\n/g, "")) }, { timeout: 30000, polling: 20 });
    echoes.push(Date.now() - t);
  }
  echoes.sort((a, b) => a - b);
  metrics.echo_ms = echoes[Math.floor(echoes.length / 2)];
  metrics.echo_busy = busy();
  await page.keyboard.press("Enter");
  await page.waitForTimeout(1500);

  metrics.lite = await page.evaluate(() => net.lite());
  link.cut();
  await page.waitForTimeout(1500);
  metrics.drop_link = await linkKind();
  await page.keyboard.type("zz9");
  await page.keyboard.press("Enter");
  await page.keyboard.type("yy8");
  await page.keyboard.press("Enter");
  await page.waitForTimeout(500);
  metrics.drop_banner = await page.evaluate(() => {
    const b = state.solo.el.querySelector(".pane-banner");
    return b && !b.hidden ? b.textContent : "";
  });
  metrics.drop_badge = await page.evaluate(() => {
    const b = state.solo.el.querySelector(".pane-pending");
    return b && !b.hidden ? b.textContent : "";
  });
  if (process.env.SHOTS) await page.screenshot({ path: path.join(process.env.SHOTS, "phone-drop-queued.png") });
  await page.waitForTimeout(8000);
  b0 = total();
  p0 = link.paths();
  t0 = Date.now();
  busy = cpuWindow();
  link.restore();
  await page.waitForFunction(() => state.solo && state.solo.link.kind === "attached" && state.solo.drawn && state.solo.ready, null, { timeout: 60000, polling: 50 });
  metrics.reconnect_ms = Date.now() - t0;
  metrics.reconnect_busy = busy();
  const typedBack = async (re) => page.waitForFunction((source) => {
    const pane = state.solo;
    const buf = pane.term.buffer.active;
    const lines = [];
    for (let y = 0; y < buf.length; y++) lines.push(buf.getLine(y)?.translateToString(true) || "");
    return new RegExp(source, "s").test(lines.join("\n"));
  }, re.source, { timeout: 15000, polling: 50 }).then(() => true, () => false);
  metrics.drop_input_kept = await typedBack(/you said: zz9\n.*you said: yy8/);
  metrics.drop_input_once = (await screenText()).split("you said: zz9").length === 2;
  metrics.reconnect_bytes = total() - b0;
  metrics.reconnect_paths = link.paths(p0);

  metrics.lite_pill = await page.evaluate(() => document.querySelector("#lite-toggle").getAttribute("aria-label"));
  await page.waitForTimeout(1000);
  t0 = Date.now();
  busy = cpuWindow();
  link.stall();
  await page.keyboard.type("bh7");
  await page.keyboard.press("Enter");
  metrics.stall_recovered = await typedBack(/you said: bh7/);
  metrics.stall_recover_ms = Date.now() - t0;
  metrics.stall_busy = busy();
  await page.waitForTimeout(1500);
  metrics.stall_input_once = (await screenText()).split("you said: bh7").length === 2;

  await page.evaluate(() => { state.solo.seq = null; });
  link.cut();
  await page.waitForTimeout(1000);
  await page.keyboard.type("lost1");
  await page.keyboard.press("Enter");
  await api("POST", `/api/sessions/${idle.id}/input`, { data: "quit", enter: true });
  let relaunchError = null;
  await until("the idle session relaunches", async () => {
    try {
      await api("POST", `/api/sessions/${idle.id}/relaunch`, {});
      return true;
    } catch (error) {
      relaunchError = error;
      return false;
    }
  }).catch(() => {
    throw relaunchError;
  });
  await sleep(1000);
  link.restore();
  await page.waitForFunction(() => state.solo && state.solo.link.kind === "attached" && state.solo.ready, null, { timeout: 60000, polling: 50 });
  await page.waitForTimeout(1500);
  metrics.changed_banner = await page.evaluate(() => {
    const b = state.solo.el.querySelector(".pane-banner");
    return b && !b.hidden ? b.textContent : "";
  });
  metrics.changed_input_dropped = !(await screenText()).includes("you said: lost1");
  if (process.env.SHOTS) await page.screenshot({ path: path.join(process.env.SHOTS, "phone-session-changed.png") });
  metrics.drop_screen = (await screenText()).split("\n").filter(Boolean).slice(-4).join(" | ");
  await phoneCtx.close();
} finally {
  if (browser) await browser.close();
  if (link) await link.close();
  hub.kill("SIGTERM");
  await new Promise((r) => hub.once("exit", r));
}

console.log(JSON.stringify(metrics, null, 2));
const { timed, slow } = timedChecks(check);
if (!baseline) {
  timed(metrics.cold_load_ms - metrics.cold_load_wire_ms, LIMITS.cold_load_over_wire_ms, metrics.cold_load_busy, `cold load (${metrics.cold_load_ms} ms total, ${metrics.cold_load_wire_ms} ms of it the link floor) beyond the wire`, LIMITS.cold_load_over_wire_ceiling_ms);
  check(!metrics.cold_load_paths.includes("/api/code-workspaces"), "a hub with a workspace loads without the first-run folder scan");
  check(metrics.cold_load_bytes <= LIMITS.cold_load_bytes, `cold load sends ${metrics.cold_load_bytes} B (<= ${LIMITS.cold_load_bytes})`);
  timed(metrics.reload_first_screen_ms, LIMITS.reload_first_screen_ms, metrics.reload_busy, `reload to a busy agent's screen (${metrics.reload_bytes} B)`);
  timed(metrics.first_screen_ms, LIMITS.first_screen_ms, metrics.first_screen_busy, "attach to a busy agent");
  check(metrics.busy_bytes_per_min <= LIMITS.busy_bytes_per_min, `busy attached: ${metrics.busy_bytes_per_min} B/min (<= ${LIMITS.busy_bytes_per_min})`);
  check(metrics.idle_bytes_per_min <= LIMITS.idle_bytes_per_min, `idle attached: ${metrics.idle_bytes_per_min} B/min (<= ${LIMITS.idle_bytes_per_min})`);
  timed(metrics.echo_ms, LIMITS.echo_ms, metrics.echo_busy, "echo latency");
  timed(metrics.reconnect_ms, LIMITS.reconnect_ms, metrics.reconnect_busy, "reconnect after a 10 s drop");
  if (!process.argv.includes("--full")) check(metrics.lite === true, "lite mode turned itself on (auto) over the slow link");
  check(metrics.stall_recovered === true && metrics.stall_input_once === true, "a link gone silent is found and reconnected, the key typed into it arriving once");
  timed(metrics.stall_recover_ms, LIMITS.stall_recover_ms, metrics.stall_busy, "a silent link recovered");
  if (!process.argv.includes("--full")) check(/^Lite mode on/.test(metrics.lite_pill || ""), `the lite pill says what it is (${metrics.lite_pill})`);
  check(/queued/.test(metrics.drop_badge) && /queued/.test(metrics.drop_banner), `the drop shows the keys queued (${metrics.drop_badge} / ${metrics.drop_banner})`);
  check(metrics.drop_input_kept === true && metrics.drop_input_once === true, "keystrokes typed during the drop arrive once the link is back, in order, once");
  check(metrics.changed_input_dropped === true && /not sent/.test(metrics.changed_banner), `a session changed underneath drops what was typed and says so (${metrics.changed_banner})`);
}
if (slow.length) console.log(`${slow.length} timing check(s) over budget on a busy machine, not failed`);
if (failures.length) {
  console.log(`${failures.length} check(s) failed`);
  process.exit(1);
}
fs.rmSync(tmp, { recursive: true, force: true });
