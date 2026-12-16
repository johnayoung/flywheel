import { createRequire } from "node:module";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const INSTALL = "install it with `npx playwright install chromium` (or set $PLAYWRIGHT to a playwright package dir)";
const ROLES = [
  "button", "link", "textbox", "searchbox", "combobox", "checkbox", "radio", "switch", "tab", "menuitem",
  "menuitemcheckbox", "option", "treeitem", "listitem", "heading", "dialog", "alertdialog", "region",
  "navigation", "img", "row", "cell", "gridcell", "columnheader", "slider", "spinbutton", "status", "alert",
  "tabpanel", "menu", "listbox", "list", "tree", "group", "toolbar", "article", "banner", "main", "complementary",
];
const PHONE_UA =
  "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";

class Failure extends Error {
  constructor(message, extra = {}) {
    super(message);
    this.extra = extra;
  }
}

function loadPlaywright() {
  const tries = [];
  if (process.env.PLAYWRIGHT) tries.push(process.env.PLAYWRIGHT);
  tries.push("playwright");
  const npx = path.join(os.homedir(), ".npm", "_npx");
  let found = [];
  try {
    found = fs
      .readdirSync(npx)
      .map((d) => path.join(npx, d, "node_modules", "playwright"))
      .filter((d) => fs.existsSync(d))
      .map((d) => ({ d, t: fs.statSync(d).mtimeMs }))
      .sort((a, b) => b.t - a.t)
      .map((x) => x.d);
  } catch {}
  tries.push(...found);
  const require = createRequire(path.join(process.cwd(), "drive.cjs"));
  for (const t of tries) {
    try {
      return require(t);
    } catch {}
  }
  throw new Failure(`playwright not found for node: ${INSTALL}`);
}

async function readRequest() {
  const chunks = [];
  for await (const c of process.stdin) chunks.push(c);
  return JSON.parse(Buffer.concat(chunks).toString("utf8"));
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function describe(t) {
  if (!t) return "the page";
  switch (t.kind) {
    case "name":
      return `${t.role ? `--role ${t.role} ` : ""}--name ${JSON.stringify(t.value)}${t.exact ? " --exact" : ""}`;
    case "attr":
      return `--attr ${t.attr}=${t.value}`;
    default:
      return `--${t.kind} ${JSON.stringify(t.value)}`;
  }
}

function locate(page, t) {
  switch (t.kind) {
    case "name": {
      const opts = { name: t.value, exact: !!t.exact };
      if (t.role) return page.getByRole(t.role, opts);
      return ROLES.map((r) => page.getByRole(r, opts)).reduce((a, b) => a.or(b));
    }
    case "text":
      return page.getByText(t.value, { exact: !!t.exact });
    case "testid":
      return page.locator(`[data-testid=${JSON.stringify(t.value)}]`);
    case "attr":
      return page.locator(`[${t.attr}=${JSON.stringify(t.value)}]`);
    case "css":
      return page.locator(t.value);
    default:
      throw new Failure(`unknown target kind ${t.kind}`);
  }
}

async function visibleIndexes(loc) {
  const n = await loc.count();
  const out = [];
  for (let i = 0; i < Math.min(n, 50); i++) {
    if (await loc.nth(i).isVisible().catch(() => false)) out.push(i);
  }
  return out;
}

async function label(el) {
  const snap = await el.ariaSnapshot({ timeout: 2000 }).catch(() => "");
  const first = snap.split("\n")[0].replace(/^- /, "").replace(/:$/, "").replace(/^'(.*)'$/, "$1").trim();
  return first || "(no accessible role or name)";
}

async function resolveOne(page, t, timeout) {
  const loc = locate(page, t);
  const deadline = Date.now() + timeout;
  for (;;) {
    const vis = await visibleIndexes(loc);
    if (vis.length === 1) return loc.nth(vis[0]);
    if (vis.length > 1) {
      const candidates = [];
      for (const i of vis.slice(0, 20)) candidates.push(await label(loc.nth(i)));
      throw new Failure(
        `${describe(t)} matches ${vis.length} visible elements; refine with --role, --exact, or another handle:\n  ${candidates.join("\n  ")}`,
        { candidates },
      );
    }
    if (Date.now() > deadline) {
      throw new Failure(`no visible element matches ${describe(t)} within ${timeout} ms; \`fw hub drive snapshot\` shows what the page offers`);
    }
    await sleep(100);
  }
}

async function applyViewport(page, vp) {
  if (!vp) return;
  const cdp = await page.context().newCDPSession(page);
  try {
    const { windowId } = await cdp.send("Browser.getWindowForTarget");
    await cdp.send("Browser.setWindowBounds", { windowId, bounds: { width: vp.width, height: vp.height } });
  } catch {}
  await cdp.send("Emulation.setDeviceMetricsOverride", {
    width: vp.width,
    height: vp.height,
    deviceScaleFactor: vp.mobile ? 2 : 1,
    mobile: !!vp.mobile,
  });
  await cdp.send("Emulation.setTouchEmulationEnabled", { enabled: !!vp.mobile, maxTouchPoints: vp.mobile ? 5 : 1 });
  if (vp.mobile) await cdp.send("Emulation.setUserAgentOverride", { userAgent: PHONE_UA });
  page.__fwCdp = cdp;
}

function installHook() {
  if (window.__fwDrive) return;
  const box = { attached: false, errors: [] };
  window.__fwDrive = box;
  const keep = (text) => {
    if (!box.attached && box.errors.length < 200) box.errors.push({ at: new Date().toISOString(), text: String(text) });
  };
  const orig = console.error.bind(console);
  console.error = (...a) => {
    keep(a.map((x) => (x instanceof Error ? x.stack || x.message : typeof x === "string" ? x : JSON.stringify(x))).join(" "));
    orig(...a);
  };
  window.addEventListener("error", (e) => keep(`uncaught: ${e.message}`));
  window.addEventListener("unhandledrejection", (e) => keep(`unhandled rejection: ${e.reason?.message || e.reason}`));
}

async function attachHook(page, attached) {
  return page
    .evaluate(
      ([src, on]) => {
        new Function(`(${src})()`)();
        window.__fwDrive.attached = on;
        const out = window.__fwDrive.errors;
        window.__fwDrive.errors = [];
        return out;
      },
      [installHook.toString(), attached],
    )
    .catch(() => []);
}

function logErrors(file, list) {
  if (!file || !list.length) return;
  fs.appendFileSync(file, list.map((e) => JSON.stringify(e)).join("\n") + "\n");
}

function hubUrl(base, route) {
  if (/^https?:\/\//.test(route)) {
    if (new URL(route).origin !== new URL(base).origin) {
      throw new Failure(`${route} is not on the driven hub (${base}); pass a path like / or #session=ID`);
    }
    return route;
  }
  if (route.startsWith("#")) return `${base}/${route}`;
  if (route.startsWith("/")) return `${base}${route}`;
  throw new Failure(`route ${JSON.stringify(route)}: pass a path (/ or /login), a #fragment (#session=ID), or a full URL on ${base}`);
}

async function apiCheck(base, token) {
  try {
    const r = await fetch(`${base}/api/sessions`, { headers: { authorization: `Bearer ${token}` } });
    return { ok: r.ok, status: r.status };
  } catch (e) {
    return { ok: false, error: e.cause?.message || e.message };
  }
}

async function appReady(page, base, timeout) {
  await page.waitForURL((u) => u.href.startsWith(`${base}/`) && !u.pathname.startsWith("/login"), { timeout });
  await page.waitForSelector("#app", { state: "visible", timeout });
  await page.waitForLoadState("load", { timeout });
}

async function touchScreen(page) {
  return page.evaluate(() => navigator.maxTouchPoints > 0 && matchMedia("(pointer: coarse)").matches).catch(() => false);
}

async function tap(page, el, what, timeout) {
  await el.scrollIntoViewIfNeeded({ timeout });
  const box = await el.boundingBox();
  if (!box) throw new Failure(`${what} has no box to tap`);
  const x = box.x + box.width / 2;
  const y = box.y + box.height / 2;
  const cover = await el.evaluate(
    (node, [px, py]) => {
      const hit = document.elementFromPoint(px, py);
      if (!hit || node === hit || node.contains(hit)) return null;
      return hit.getAttribute("aria-label") || hit.textContent.trim().slice(0, 60) || hit.tagName.toLowerCase();
    },
    [x, y],
  );
  if (cover) throw new Failure(`${what} is covered by ${JSON.stringify(cover)} where a finger would tap; close what is on top first`);
  const cdp = await page.context().newCDPSession(page);
  try {
    await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y }] });
    await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  } finally {
    await cdp.detach().catch(() => {});
  }
  await page.waitForTimeout(100);
}

async function act(req, page, pw) {
  const timeout = req.timeout || 10000;
  switch (req.action) {
    case "login": {
      const api = await apiCheck(req.base, req.token);
      if (!api.ok) {
        throw new Failure(`the hub at ${req.base} refused the token (${api.status || api.error}); check --token-file`);
      }
      await page.goto(`${req.base}/login?token=${encodeURIComponent(req.token)}`, { waitUntil: "load", timeout: 60000 });
      await appReady(page, req.base, 60000);
      return { url: page.url(), title: await page.title() };
    }
    case "doctor": {
      const api = await apiCheck(req.base, req.token);
      return { api, url: page.url(), title: await page.title().catch(() => "") };
    }
    case "open": {
      await page.goto(hubUrl(req.base, req.route), { waitUntil: "load", timeout: 60000 });
      return { url: page.url(), title: await page.title() };
    }
    case "click": {
      const el = await resolveOne(page, req.target, timeout);
      const what = await label(el);
      if (await touchScreen(page)) {
        await tap(page, el, what, timeout);
        return { clicked: what, tapped: true, url: page.url() };
      }
      await el.click({ timeout });
      return { clicked: what, url: page.url() };
    }
    case "type": {
      if (req.target) {
        const el = await resolveOne(page, req.target, timeout);
        try {
          await el.fill(req.text, { timeout: 2000 });
        } catch {
          await el.click({ timeout });
          await page.keyboard.type(req.text);
        }
        if (req.submit) await el.press("Enter").catch(() => page.keyboard.press("Enter"));
      } else {
        await page.keyboard.type(req.text);
        if (req.submit) await page.keyboard.press("Enter");
      }
      return { typed: req.text.length, submitted: !!req.submit };
    }
    case "select": {
      const el = await resolveOne(page, req.target, timeout);
      const what = await label(el);
      const options = await el
        .evaluate((n) => (n.tagName === "SELECT" ? [...n.options].map((o) => ({ label: o.label.trim(), value: o.value })) : null))
        .catch(() => null);
      if (!options) throw new Failure(`${describe(req.target)} (${what}) is not a <select>; target the dropdown itself`);
      const hit = options.find((o) => o.label === req.option) || options.find((o) => o.value === req.option);
      if (!hit) {
        throw new Failure(
          `${what} has no option ${JSON.stringify(req.option)}; it offers:\n  ${options.map((o) => o.label).join("\n  ")}`,
          { options: options.map((o) => o.label) },
        );
      }
      await el.selectOption({ value: hit.value }, { timeout });
      return { selected: hit.label, value: hit.value, in: what };
    }
    case "press": {
      await page.keyboard.press(req.key);
      return { pressed: req.key };
    }
    case "wait": {
      const loc = locate(page, req.target);
      const deadline = Date.now() + timeout;
      for (;;) {
        const n = (await visibleIndexes(loc)).length;
        if (req.gone ? n === 0 : n > 0) return { visible: n };
        if (Date.now() > deadline) {
          throw new Failure(
            req.gone
              ? `${describe(req.target)} still visible (${n}) after ${timeout} ms`
              : `${describe(req.target)} not visible after ${timeout} ms; \`fw hub drive snapshot\` shows what the page offers`,
          );
        }
        await sleep(100);
      }
    }
    case "snapshot": {
      const el = req.target ? await resolveOne(page, req.target, timeout) : page.locator("body");
      return { snapshot: await el.ariaSnapshot({ timeout }) };
    }
    case "screenshot": {
      if (req.target) {
        const el = await resolveOne(page, req.target, timeout);
        await el.screenshot({ path: req.path, timeout });
      } else {
        await page.screenshot({ path: req.path, fullPage: !!req.full, timeout });
      }
      return { path: req.path, bytes: fs.statSync(req.path).size };
    }
    case "viewport": {
      await page.waitForTimeout(200);
      const size = await page.evaluate(() => ({ width: innerWidth, height: innerHeight, touch: navigator.maxTouchPoints }));
      return { viewport: req.name, ...size };
    }
    case "eval": {
      let value;
      try {
        value = await page.evaluate(req.js);
      } catch (e) {
        throw new Failure(`eval threw: ${e.message.split("\n")[0]}`);
      }
      return { value: value === undefined ? null : value };
    }
    default:
      throw new Failure(`unknown action ${req.action}`);
  }
}

async function hold(file) {
  const req = JSON.parse(fs.readFileSync(file, "utf8"));
  const pw = loadPlaywright();
  const browser = await pw.chromium.connectOverCDP(req.cdp, { timeout: 15000 });
  browser.on("disconnected", () => process.exit(0));
  const ctx = browser.contexts()[0] || (await browser.newContext());
  const page = ctx.pages().find((p) => !p.url().startsWith("devtools://")) || (await ctx.newPage());
  await applyViewport(page, req.viewport);
  fs.writeFileSync(req.ready, String(process.pid));
  for (const signal of ["SIGTERM", "SIGINT"]) process.on(signal, () => process.exit(0));
  setInterval(() => {}, 1 << 30);
}

async function main() {
  const req = await readRequest();
  const pw = loadPlaywright();
  let browser;
  try {
    browser = await pw.chromium.connectOverCDP(req.cdp, { timeout: 15000 });
  } catch (e) {
    throw new Failure(`cannot reach the drive's browser at ${req.cdp} (${e.message.split("\n")[0]}); \`fw hub drive stop\` then \`fw hub drive launch\``);
  }
  const ctx = browser.contexts()[0] || (await browser.newContext());
  const page = ctx.pages().find((p) => !p.url().startsWith("devtools://")) || (await ctx.newPage());
  const seen = [];
  if (req.action !== "doctor") {
    page.on("console", (m) => {
      if (m.type() === "error") seen.push({ at: new Date().toISOString(), text: m.text() });
    });
    page.on("pageerror", (e) => seen.push({ at: new Date().toISOString(), text: `uncaught: ${e.message}` }));
  }
  logErrors(req.console_file, await attachHook(page, true));
  await applyViewport(page, req.viewport);
  let result;
  try {
    result = await act(req, page, pw);
  } finally {
    await attachHook(page, false);
    logErrors(req.console_file, seen);
  }
  if (req.action === "doctor" && req.console_file) {
    let lines = [];
    try {
      lines = fs.readFileSync(req.console_file, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
      fs.truncateSync(req.console_file, 0);
    } catch {}
    result.console_errors = lines;
  }
  return result;
}

function run() {
  return main()
    .then((result) => {
      process.stdout.write(JSON.stringify({ ok: true, ...result }) + "\n");
      process.exit(0);
    })
    .catch((e) => {
      const out = e instanceof Failure ? { ok: false, error: e.message, ...e.extra } : { ok: false, error: e.message.split("\n").slice(0, 4).join("\n") };
      process.stdout.write(JSON.stringify(out) + "\n");
      process.exit(0);
    });
}

if (process.argv[2] === "--hold") {
  hold(process.argv[3]).catch((e) => {
    process.stderr.write(`viewport holder: ${e.message.split("\n")[0]}\n`);
    process.exit(1);
  });
} else {
  run();
}
