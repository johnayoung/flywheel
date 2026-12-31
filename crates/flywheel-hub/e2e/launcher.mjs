import { execFileSync, spawn } from "node:child_process";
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
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-launcher-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
fs.mkdirSync(out, { recursive: true });

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const sorted = (o) => (o && typeof o === "object" ? Object.fromEntries(Object.keys(o).sort().map((k) => [k, sorted(o[k])])) : o);
const checkSame = (got, want, what) => check(same(sorted(got), sorted(want)), `${what} (${JSON.stringify(got)})`);

const bin = path.join(tmp, "bin");
const home = path.join(tmp, "home");
fs.mkdirSync(bin);
fs.mkdirSync(home);
const started = path.join(tmp, "started");
fs.mkdirSync(started);
const listed = path.join(root, "crates/flywheel-hub/tests/fixtures/models");
for (const [agent, asked, fixture] of [["claude", "-p", "claude.jsonl"], ["codex", "debug", "codex.json"], ["agy", "models", "agy.txt"]]) {
  fs.writeFileSync(path.join(bin, agent), `#!/bin/sh\n[ "$1" = ${asked} ] && exec cat '${path.join(listed, fixture)}'\n[ -n "$FLYWHEEL_HUB_SESSION" ] && { printf '%s %s' "$FLYWHEEL_HUB_SESSION" "$FLYWHEEL_HUB_REPORT_SECRET" > "${started}/$FLYWHEEL_HUB_SESSION.id"; printf '%s\\n' "$@" > "${started}/$FLYWHEEL_HUB_SESSION.args"; }\necho "fake ${agent}"\nexec cat\n`, { mode: 0o755 });
}
const identity = { GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@example.com", GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@example.com" };
const dirs = {};
for (const name of ["atlas", "beacon", "cinder", "delta", "ember", "fjord", "plain"]) {
  dirs[name] = path.join(tmp, "code", name);
  fs.mkdirSync(dirs[name], { recursive: true });
  if (name === "plain") continue;
  for (const args of [["init", "-q", "-b", "main"], ["commit", "-q", "--allow-empty", "-m", "init"]]) {
    execFileSync("git", ["-C", dirs[name], ...args], { env: { ...process.env, ...identity } });
  }
}

const state = path.join(tmp, "state");
const hub = spawn(fw, ["hub", "serve", "--state-dir", state, "--port", process.env.PORT || "0", "--no-flywheel"], {
  env: {
    ...process.env, PATH: `${bin}:${process.env.PATH}`, HOME: home, SHELL: "/bin/sh",
    CLAUDE_CONFIG_DIR: path.join(home, ".claude"), CODEX_HOME: path.join(home, ".codex"), FW_BIN: fw,
  },
  stdio: ["ignore", "ignore", "inherit"],
});

const AGENTS = {
  claude: { options: { "agent-effort": ["effort", ["low", "medium", "high", "xhigh", "max"]], "agent-mode": ["permission_mode", ["manual", "acceptEdits", "plan", "auto", "dontAsk", "bypassPermissions"]] }, risky: ["agent-mode", "bypassPermissions"] },
  codex: {
    options: {
      "agent-codex-effort": ["effort", ["low", "medium", "high", "xhigh", "max", "ultra"]],
      "agent-approval": ["approval", ["on-request", "never"]],
      "agent-sandbox": ["sandbox", ["read-only", "workspace-write", "danger-full-access"]],
    },
    risky: ["agent-sandbox", "danger-full-access"],
  },
  gemini: {
    options: { "agent-gemini-mode": ["permission_mode", ["default", "accept-edits", "auto", "plan", "read-only", "dangerously-skip-permissions"]] },
    risky: ["agent-gemini-mode", "dangerously-skip-permissions"],
  },
};
const MODELS = {
  claude: ["Opus 5.6 (opus)", "Fable 5.2 (fable)", "Sonnet 5.6 (sonnet)", "Haiku 5.5 (haiku)"],
  codex: ["GPT-6.3-Astra", "GPT-6.2-Sol", "GPT-6-Luna"],
  gemini: ["Gemini Neon (High) · gemini-4-neon-high", "Gemini Neon (XHigh) · gemini-4-neon-xhigh", "Gemini Neon (Medium) · gemini-4-neon-medium", "Gemini Neon (Low) · gemini-4-neon-low", "Orchestrator (Neon) · gemini-pro-orchestrator-neon", "Orchestrator (Carbon) · gemini-pro-orchestrator", "Claude Opus 5.5 (Low)"],
};
const FIRST = { claude: "opus", codex: "gpt-6.3-astra", gemini: "gemini-4-neon-high" };
const TEMPLATES = {
  claude: { name: "planner", kind: "claude", prompt: "review it", model: "opus", effort: "high", permission_mode: "plan", worktree: true },
  codex: { name: "runner", kind: "codex", prompt: "run it", model: "gpt-6.1-terra", effort: "low", approval: "never", sandbox: "workspace-write", worktree: true },
  gemini: { name: "scanner", kind: "gemini", prompt: "scan it", model: "gemini-4-neon-low", permission_mode: "accept-edits", worktree: true },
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
  const ws = await api("POST", "/api/workspaces", { name: "harbor", folders: Object.values(dirs) });
  const solo = await api("POST", "/api/workspaces", { name: "solo", folders: [dirs.beacon, dirs.cinder] });
  for (const template of Object.values(TEMPLATES)) await api("POST", `/api/workspaces/${ws.id}/templates`, template);

  browser = await chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  guardPages(browser, check);

  const openHub = async (options) => {
    const context = await browser.newContext(options);
    const page = await context.newPage();
    const net = { posted: null, refuse: true, slow: 0 };
    const resets = Math.floor(Date.now() / 1000) + 5 * 3600 - 60;
    const quota = (five, seven) => [{ window: "five_hour", used_pct: five, resets_at: resets, at: Date.now() }, { window: "seven_day", used_pct: seven, resets_at: resets + 3 * 86400, at: Date.now() }];
    const accounts = [{ name: "work", signed_in: true, quota: quota(98.6, 40) }, { name: "stale", signed_in: false }];
    const own = { quota: quota(12, 40), quota_refuse_pct: 95 };
    await context.route(/\/api\/claude-accounts$/, async (route) => {
      await new Promise((r) => setTimeout(r, net.slow));
      await route.fulfill({ json: { accounts, ...own } }).catch(() => {});
    });
    await context.route(/\/api\/accounts$/, async (route) => {
      const listed = await (await route.fetch()).json();
      for (const agent of listed.agents) if (agent.supported) Object.assign(agent, { accounts }, own);
      await new Promise((r) => setTimeout(r, net.slow));
      await route.fulfill({ json: listed }).catch(() => {});
    });
    await context.route(/\/api\/models\?/, async (route) => {
      const asked = new URL(route.request().url());
      asked.searchParams.delete("account");
      await new Promise((r) => setTimeout(r, net.slow));
      if (net.unlisted) await route.fulfill({ status: 500, json: { error: "no list" } }).catch(() => {});
      else await route.continue({ url: asked.href }).catch(() => {});
    });
    await context.route(/\/conversations\?/, async (route) => {
      const kind = new URL(route.request().url()).searchParams.get("kind");
      const now = Date.now();
      await new Promise((r) => setTimeout(r, net.slow));
      await route.fulfill({
        json: { conversations: [
          { id: `${kind}-1`, title: `Fix the ${kind} importer`, modified: now - 36e5 },
          { id: `${kind}-2`, prompt: "Second thing", modified: now - 72e5 },
        ] },
      }).catch(() => {});
    });
    await context.route(/\/api\/sessions$/, (route) => {
      if (route.request().method() !== "POST") return route.continue();
      const { cols: _cols, rows: _rows, ...body } = route.request().postDataJSON();
      net.posted = body;
      return net.refuse ? route.fulfill({ status: 400, json: { error: "refused by the test" } }) : route.continue();
    });
    await page.goto(`${base}/login?token=${token}`);
    await page.waitForURL(`${base}/`);
    await page.waitForFunction(() => state.workspaces.length === 2 && state.workspaces.some((w) => (w.templates || []).length >= 2));
    return { context, page, net };
  };

  const { page, net } = await openHub({ viewport: { width: 1440, height: 900 } });
  const forget = (pg = page) => pg.evaluate(() => {
    document.querySelectorAll("dialog[open]").forEach((d) => d.close("cancel"));
    localStorage.clear();
    state.repoChoice = {};
    document.querySelector("#dlg-session").returnValue = "cancel";
  });
  const listsIn = (pg, kind) => pg.waitForFunction((k) => k === "shell"
    || (document.querySelectorAll("#agent-model option").length > 2 && document.querySelectorAll("#agent-resume option").length > 2 && (k === "gemini" || !document.querySelector("#ao-account").hidden)), kind);
  const pickKind = async (pg, kind) => {
    await pg.locator(`.kind-card.${kind}`).click();
    await listsIn(pg, kind);
  };
  const typeModel = async (id) => {
    await page.locator("#agent-model").selectOption({ label: "Other..." });
    await page.locator("#agent-model-other").fill(id);
  };
  const modelOptions = (pg = page) => pg.evaluate(() => [...document.querySelector("#agent-model").options].map((o) => o.textContent));
  const openForm = async (kind, pg = page) => {
    await pg.evaluate((id) => openSessionDialog(id), ws.id);
    await pg.waitForSelector("#dlg-session[open]");
    if (kind) await pickKind(pg, kind);
  };
  const fresh = async (kind) => {
    await forget();
    await openForm(kind);
  };
  const launch = async () => {
    net.posted = null;
    await page.locator("#session-submit").click();
    return until("the launch is posted", () => net.posted, 5000);
  };
  const plain = (kind, more = {}) => ({ workspace_id: ws.id, kind, repo: dirs.atlas, ...more });

  await page.keyboard.press("Alt+n");
  await page.waitForSelector("#dlg-session[open]");
  check(await page.evaluate(() => selectedKind()) === "shell", "a first launch offers a shell");
  await pickKind(page, "claude");
  await page.locator("#agent-prompt").fill("say hi");
  net.refuse = false;
  checkSame(await launch(), plain("claude", { prompt: "say hi" }), "the first agent starts from an agent, a prompt and Launch");
  await until("the session is listed", async () => (await api("GET", "/api/sessions")).sessions?.length === 1 || (await page.evaluate(() => state.sessions.length)) === 1);
  net.refuse = true;
  await page.waitForFunction(() => !document.querySelector("dialog[open]"));
  net.posted = null;
  await page.keyboard.press("Alt+n");
  await page.waitForSelector("#dlg-session[open]");
  check(await page.evaluate(() => document.activeElement.id === "agent-prompt" && selectedKind() === "claude"), "common path: the last agent is picked and the prompt has focus");
  const room = await page.evaluate(() => {
    const body = document.querySelector(".ns-body");
    const dialog = document.querySelector("#dlg-session").getBoundingClientRect();
    return { hidden: body.scrollHeight - body.clientHeight, top: dialog.top, bottom: window.innerHeight - dialog.bottom };
  });
  check(room.hidden <= 0 && room.top >= 0 && room.bottom >= 0, `common path: nothing is scrolled out of sight (${JSON.stringify(room)})`);
  await page.keyboard.type("and again");
  await page.keyboard.press("Control+Enter");
  checkSame(await until("Ctrl Enter launches", () => net.posted, 5000), plain("claude", { prompt: "and again" }), "common path: type and Ctrl Enter");
  await page.waitForSelector("#dlg-session[open]");
  const refused = await page.evaluate(() => ({ error: document.querySelector("#session-error").textContent, prompt: document.querySelector("#agent-prompt").value, focus: document.activeElement.id }));
  checkSame(refused, { error: "refused by the test", prompt: "and again", focus: "agent-prompt" }, "a refused launch comes back with its reason, the prompt and focus on it");
  await page.mouse.click(5, 5);
  check(await page.evaluate(() => document.querySelector("#dlg-session").open), "a click beside the dialog does not throw a typed prompt away");
  await page.keyboard.press("Escape");
  check(await page.waitForFunction(() => !document.querySelector("#dlg-session").open && !!document.activeElement.closest(".pane"), null, { timeout: 5000 }).then(() => true, () => false), "Escape closes it and the terminal has focus again");

  await page.keyboard.press("Alt+n");
  await page.waitForSelector("#dlg-session[open]");
  const kept = () => page.evaluate(() => ({ kind: selectedKind(), prompt: document.querySelector("#agent-prompt").value }));
  checkSame(await kept(), { kind: "claude", prompt: "and again" }, "a prompt typed before Escape is back on reopening");
  await pickKind(page, "gemini");
  await page.locator("#agent-prompt").fill("a longer thought");
  await page.keyboard.press("Escape");
  await openForm();
  checkSame(await kept(), { kind: "gemini", prompt: "a longer thought" }, "its agent comes back with it");
  await page.locator("#dlg-session [data-close]").click();
  await openForm();
  checkSame(await kept(), { kind: "claude", prompt: "" }, "Cancel throws the draft away");
  await page.locator("#agent-prompt").fill("sent");
  net.refuse = false;
  await launch();
  await page.waitForFunction(() => !document.querySelector("dialog[open]") && state.sessions.length === 2);
  net.refuse = true;
  await openForm();
  checkSame(await kept(), { kind: "claude", prompt: "" }, "a launched prompt does not come back");

  const quota = (pg = page) => pg.evaluate(() => {
    const line = document.querySelector("#ns-quota-text");
    return { text: line.textContent, full: document.querySelector("#ns-quota").classList.contains("full"), cut: line.scrollWidth > line.clientWidth };
  });
  for (const kind of ["claude", "codex"]) {
    await fresh(kind);
    checkSame(await quota(), { text: "5h 88% left · 7d 60% left", full: false, cut: false }, `${kind}: what is left of the CLI login's quota`);
    await page.locator("#agent-account").selectOption("work");
    checkSame(await quota(), { text: "5h 1% left: too low to start, back in 5h", full: true, cut: false }, `${kind}: a login that is used up says so`);
  }
  await fresh("gemini");
  await page.waitForFunction(() => document.querySelector("#ns-quota-text").textContent);
  checkSame(await quota(), { text: "no reading yet", full: false, cut: false }, "gemini: no reading is said");

  await fresh("shell");
  await page.locator("#session-name").fill("my shell");
  checkSame(await launch(), plain("shell", { name: "my shell" }), "shell: name");
  await page.waitForSelector("#dlg-session[open]");
  check(await page.evaluate(() => {
    const shown = (n) => n.checkVisibility({ visibilityProperty: true });
    return ![...document.querySelectorAll("#agent-opts input, #agent-opts select, #tpl-save-toggle")].some(shown) && document.querySelector("#agent-prompt").disabled
      && shown(document.querySelector("#ns-shell"));
  }), "shell: no agent control is offered, a sentence says why");

  for (const [kind, { options }] of Object.entries(AGENTS)) {
    await fresh(kind);
    checkSame(await launch(), plain(kind), `${kind}: untouched, only the kind and folder are sent`);
    for (const [id, [key, values]] of Object.entries(options)) {
      const offered = await page.evaluate((id) => [...document.querySelector(`#${id}`).options].map((o) => o.value), id);
      checkSame(offered, ["", ...values], `${kind}: every ${key} is offered`);
      for (const value of values) {
        await page.locator(`#${id}`).selectOption(value);
        checkSame(await launch(), plain(kind, { [key]: value }), `${kind}: ${key} ${value}`);
      }
      await page.locator(`#${id}`).selectOption("");
    }
    checkSame(await modelOptions(), ["CLI default", ...MODELS[kind], "Other..."], `${kind}: the models its CLI lists, in its order`);
    await typeModel(" some-model ");
    check(await page.evaluate(() => document.activeElement.id === "agent-model-other"), `${kind}: Other... asks for the id at once`);
    checkSame(await launch(), plain(kind, { model: "some-model" }), `${kind}: a model typed under Other...`);
    await page.locator("#agent-model").selectOption({ index: 1 });
    checkSame(await launch(), plain(kind, { model: FIRST[kind] }), `${kind}: a listed model`);
    await page.locator("#agent-model").selectOption("");
    await page.locator("#agent-prompt").fill("kept");
    await page.locator("#agent-resume").selectOption(`${kind}-2`);
    checkSame(await launch(), plain(kind, { resume: `${kind}-2` }), `${kind}: resume a conversation`);
    await page.locator("#agent-resume").selectOption("latest");
    checkSame(await launch(), plain(kind, { resume: "latest" }), `${kind}: continue the latest`);
    await page.locator("#agent-resume").selectOption("");
    check(await page.locator("#agent-prompt").inputValue() === "kept", `${kind}: the prompt typed before picking a conversation is back`);
    if (kind === "gemini") {
      check(/part of the model's name/.test(await page.locator("#ns-effort").innerText()), "gemini: the form says where its effort is");
      check(await page.evaluate(() => document.querySelector("#ao-account").hidden && /only one/.test(document.querySelector("#ns-login").textContent)), "gemini: one login, said in words, no picker");
    } else {
      check(await page.locator('#agent-account option[value="stale"]').isDisabled(), `${kind}: a signed-out login cannot be picked`);
      await page.locator("#agent-account").selectOption("work");
      checkSame(await launch(), plain(kind, { prompt: "kept", account: "work" }), `${kind}: login`);
    }
    await fresh(kind);
    await page.locator("#wt-on").check();
    await page.locator("#session-submit").click();
    check(/Name the worktree's task/.test(await page.locator("#session-error").textContent()) && await page.evaluate(() => document.activeElement.id === "wt-task"), `${kind}: a worktree without a task is asked for`);
    await page.locator("#wt-task").fill("t-1");
    await page.waitForSelector("#wt-note.ok");
    await page.locator("#wt-base").fill("main");
    checkSame(await launch(), plain(kind, { worktree: { task: "t-1", base: "main" } }), `${kind}: worktree and base`);
  }

  for (const [kind, template] of Object.entries(TEMPLATES)) {
    const { name, worktree: _worktree, kind: _kind, ...sent } = template;
    const named = (body) => {
      const { worktree, ...rest } = body;
      check(new RegExp(`^${name}-[0-9a-f]{4}$`).test(worktree?.task || ""), `${kind} template: a worktree named after it (${JSON.stringify(worktree)})`);
      return rest;
    };
    await fresh("shell");
    await page.locator("#tpl-select").selectOption(name);
    await page.waitForSelector("#wt-note.ok");
    checkSame(named(await launch()), plain(kind, sent), `${kind} template: the form sends all it holds`);
    let saved = null;
    await page.route(/\/templates$/, (route) => { saved = route.request().postDataJSON(); route.fulfill({ status: 400, json: { error: "not kept" } }); });
    await page.locator("#tpl-save-toggle").click();
    await page.locator("#tpl-name").fill("copy");
    await page.keyboard.press("Enter");
    checkSame(await until("the template is posted", () => saved, 5000), { ...template, name: "copy", replace: false }, `${kind} template: saved again, nothing is lost`);
    await page.unroute(/\/templates$/);
    await forget();
    net.posted = null;
    await page.evaluate((name) => launcher.templateItems().find((i) => i.label === name).run(), name);
    checkSame(named(await until("the palette launches", () => net.posted, 5000)), plain(kind, sent), `${kind} template: launched from the palette`);
  }

  await fresh("shell");
  await page.locator("#tpl-select").selectOption("runner");
  await page.locator("#tpl-delete").click();
  check((await api("GET", "/api/workspaces")).workspaces.find((w) => w.id === ws.id).templates.length === 3, "deleting a template asks once more");
  await page.locator("#tpl-delete").click();
  await until("the template is gone", async () => (await api("GET", "/api/workspaces")).workspaces.find((w) => w.id === ws.id).templates.length === 2);
  await page.waitForFunction(() => /Deleted template runner/.test(document.querySelector("#tpl-note").textContent));

  await forget();
  await page.evaluate(({ harbor, solo, repo }) => {
    localStorage.setItem("fw-hub.kind", '"codex"');
    localStorage.setItem(`fw-hub.account.codex.${solo}`, "work");
    localStorage.setItem(`fw-hub.claude-account.${harbor}`, "work");
    state.repoChoice = { [solo]: repo };
    openSessionDialog(solo);
  }, { harbor: ws.id, solo: solo.id, repo: dirs.cinder });
  await listsIn(page, "codex");
  checkSame(await launch(), { workspace_id: solo.id, kind: "codex", repo: dirs.cinder, account: "work" }, "picks remembered before this form still apply: agent, folder, login");
  await page.keyboard.press("Escape");
  await openForm("claude");
  check(await page.locator("#agent-account").inputValue() === "work", "claude's remembered login still applies");
  await page.locator("#agent-model").selectOption("haiku");
  await page.locator("#agent-mode").selectOption("acceptEdits");
  await page.locator("#agent-effort").selectOption("low");
  await launch();
  await page.keyboard.press("Escape");
  await openForm();
  const again = await page.evaluate(() => ({ kind: selectedKind(), model: document.querySelector("#agent-model").value, mode: document.querySelector("#agent-mode").value, effort: document.querySelector("#agent-effort").value }));
  checkSame(again, { kind: "claude", model: "haiku", mode: "acceptEdits", effort: "low" }, "the last model, effort and permissions are in place");
  await page.locator("#agent-mode").selectOption("bypassPermissions");
  const warned = await page.evaluate(() => ({ text: document.querySelector("#agent-warn").checkVisibility(), row: document.querySelector("#ns-permissions").classList.contains("risk") }));
  checkSame(warned, { text: true, row: true }, "widened permissions are marked on their row and spelled out");
  await launch();
  await page.keyboard.press("Escape");
  await openForm();
  check(await page.locator("#agent-mode").inputValue() === "" && await page.locator("#agent-model").inputValue() === "haiku" && await page.locator("#agent-effort").inputValue() === "low", "a widened permission is never remembered; the model and the effort are");
  await page.keyboard.press("Escape");
  await page.evaluate(() => settings.set("agents.claude.permission_mode", "plan"));
  await openForm();
  check(await page.locator("#agent-mode").inputValue() === "plan", "a default changed in Settings since wins over the last pick");
  await page.keyboard.press("Escape");
  await page.evaluate(() => settings.set("agents.claude.permission_mode", ""));

  await fresh("claude");
  await page.locator("#agent-model").selectOption("opus");
  await pickKind(page, "codex");
  check(await page.locator("#agent-model").inputValue() === "", "a model typed for Claude is not sent to Codex");
  await pickKind(page, "claude");
  check(await page.locator("#agent-model").inputValue() === "opus", "it is back with Claude");

  await fresh("codex");
  const levels = () => page.evaluate(() => [...document.querySelector("#agent-codex-effort").options].map((o) => o.value));
  const note = () => page.locator("#agent-model-note").textContent();
  await page.locator("#agent-codex-effort").selectOption("ultra");
  await page.locator("#agent-model").selectOption("gpt-6-luna");
  checkSame(await levels(), ["", "low", "medium", "high", "xhigh", "max"], "effort: only what the picked model takes");
  check(await page.locator("#agent-codex-effort").inputValue() === "" && /gpt-6-luna has no ultra effort: CLI default/.test(await note()), `effort: one it does not take goes back to the default and says so (${await note()})`);
  await typeModel("gpt-next");
  checkSame(await levels(), ["", "low", "medium", "high", "xhigh", "max", "ultra"], "effort: an unknown model is offered every level");
  check(await note() === "", "effort: the note goes with the next pick");
  const guarded = await page.evaluate(() => ["agent-model-other", "session-name", "wt-task", "wt-base", "tpl-name"].filter((id) => {
    const n = document.getElementById(id);
    return !(n.hasAttribute("data-1p-ignore") && n.getAttribute("data-lpignore") === "true" && n.hasAttribute("data-bwignore"));
  }));
  checkSame(guarded, [], "password managers are told to leave every text field alone");

  await page.reload();
  await page.waitForFunction(() => state.workspaces.length === 2);
  net.slow = 700;
  await page.evaluate((id) => openSessionDialog(id), ws.id);
  await page.locator(".kind-card.claude").click();
  await page.locator("#agent-model").click();
  const during = await page.waitForResponse(/\/api\/models\?/).then(() => page.waitForTimeout(200)).then(() => page.evaluate(() => ({ open: document.querySelector("#agent-model").matches(":open"), options: document.querySelector("#agent-model").options.length })));
  checkSame(during, { open: true, options: 2 }, "a list that arrives while the menu is open does not change it");
  await page.keyboard.press("Escape");
  await page.locator("#agent-prompt").focus();
  check(await page.waitForFunction(() => document.querySelector("#agent-model").options.length === 6, null, { timeout: 5000 }).then(() => true, () => false), "it is there once the menu closes");
  net.slow = 0;
  await page.evaluate(() => document.querySelector("#dlg-session").close("cancel"));

  net.unlisted = true;
  await page.reload();
  await page.waitForFunction(() => state.workspaces.length === 2);
  await page.evaluate((id) => openSessionDialog(id), ws.id);
  await page.locator(".kind-card.claude").click();
  await page.waitForFunction(() => /could not be loaded/.test(document.querySelector("#agent-model-note").textContent));
  checkSame(await modelOptions(), ["CLI default", "list could not be loaded", "Other..."], "no list: the default and Other... are still there");
  await page.screenshot({ path: path.join(out, "desktop-launcher-no-list.png") });
  await typeModel("claude-next");
  checkSame(await launch(), plain("claude", { model: "claude-next" }), "no list: Other... launches");
  net.unlisted = false;
  await page.reload();
  await page.waitForFunction(() => state.workspaces.length === 2);

  const spots = (pg) => pg.evaluate(() => Object.fromEntries(
    ["#dlg-session", "#tpl-select", "#kind-picker", ...[...document.querySelectorAll(".ns-row")].map((n, i) => (n.dataset.spot = i, `.ns-row[data-spot="${i}"]`)), "#session-submit", ".ns-foot .ghost"]
      .map((sel) => {
        const r = document.querySelector(sel).getBoundingClientRect();
        return [sel, [r.left, r.top, r.width, r.height].map(Math.round).join()];
      }),
  ));
  const steadyChecks = async (pg, pgNet, label) => {
    await forget(pg);
    pgNet.slow = 250;
    await openForm(null, pg);
    await pg.waitForTimeout(400);
    const at = await spots(pg);
    const moved = [];
    const look = async (when) => {
      const now = await spots(pg);
      for (const key of Object.keys(at)) if (now[key] !== at[key]) moved.push(`${when}: ${key} ${at[key]} -> ${now[key]}`);
    };
    for (const kind of ["claude", "codex", "gemini", "shell", "codex", "claude"]) {
      await pg.locator(`.kind-card.${kind}`).click();
      await look(`${kind} picked`);
      await listsIn(pg, kind);
      await look(`${kind} lists loaded`);
      if (kind === "shell") continue;
      const [id, value] = AGENTS[kind].risky;
      await pg.locator(`#${id}`).selectOption(value);
      await look(`${kind} ${value}`);
    }
    await pg.locator("#wt-on").check();
    await pg.locator("#wt-task").fill("fix-login");
    await pg.waitForSelector("#wt-note.ok");
    await look("worktree plan under a warning");
    check(await pg.evaluate(() => document.querySelector("#wt-note .path-tail").offsetWidth > 80), `${label}: the worktree's path shows`);
    check(moved.length === 0, `${label}: no control moves while agents switch, lists load, warnings show (${moved.slice(0, 4).join("; ")})`);
    pgNet.slow = 0;
  };
  await steadyChecks(page, net, "desktop");
  await page.screenshot({ path: path.join(out, "desktop-launcher-warned.png") });

  await forget();
  await page.keyboard.press("Alt+n");
  await page.waitForSelector("#dlg-session[open]");
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("ArrowRight");
  await listsIn(page, "codex");
  const order = [];
  for (let i = 0; i < 12; i++) {
    await page.keyboard.press("Tab");
    order.push(await page.evaluate(() => document.activeElement.id || document.activeElement.textContent.trim()));
    if (order.at(-1) === "session-submit") break;
  }
  checkSame(order, ["agent-prompt", "ns-folder", "wt-on", "agent-model", "agent-codex-effort", "agent-approval", "agent-sandbox", "agent-account", "agent-resume", "session-name", ...(await page.locator("#place-pick").isVisible() ? ["session-place"] : []), "tpl-save-toggle", "Cancel", "session-submit"].slice(0, order.length), "keyboard: focus walks the form top to bottom");
  await page.locator("#ns-folder").focus();
  await page.keyboard.press("Enter");
  await page.waitForSelector("#ns-folder-pop:popover-open");
  await page.waitForFunction(() => document.activeElement.classList.contains("repo-filter"));
  await page.screenshot({ path: path.join(out, "desktop-launcher-folder.png") });
  await page.keyboard.press("Escape");
  check(await page.evaluate(() => document.querySelector("#dlg-session").open && !document.querySelector("#ns-folder-pop").matches(":popover-open") && document.activeElement.id === "ns-folder"), "keyboard: Escape closes the folder list only, back on its row");
  await page.keyboard.press("Enter");
  await page.waitForFunction(() => document.activeElement.classList.contains("repo-filter"));
  await page.keyboard.type("emb");
  await page.keyboard.press("Enter");
  check(await page.evaluate(() => document.activeElement.id === "ns-folder" && /ember/.test(document.activeElement.textContent)), "keyboard: filter, Enter: the row shows the folder and has focus");
  net.posted = null;
  await page.keyboard.press("Control+Enter");
  checkSame(await until("Ctrl Enter launches from a row", () => net.posted, 5000), { workspace_id: ws.id, kind: "codex", repo: dirs.ember }, "keyboard: agent, folder and launch without a pointer");

  await fresh("claude");
  await page.locator("#agent-prompt").fill("stays");
  await page.locator("#ns-folder").click();
  await page.locator(".repo-choice", { hasText: "plain" }).first().click();
  await page.waitForFunction(() => !document.querySelector("#ns-folder-pop").matches(":popover-open"));
  check(await page.locator("#wt-on").isDisabled() && /needs a git folder/.test(await page.locator("#wt-pick").textContent()), "a plain folder says why it has no worktree");
  await page.locator("#ns-folder").click();
  await page.locator("#session-workspace").selectOption({ label: "solo" });
  check(await page.locator("#agent-prompt").inputValue() === "stays" && /solo/.test(await page.locator("#ns-folder").textContent()), "changing the workspace keeps the prompt");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Escape");

  await fresh("claude");
  const unnamed = await page.evaluate(() => [...document.querySelectorAll("#session-form input, #session-form select, #session-form textarea")]
    .filter((n) => !n.getAttribute("aria-label") && ![...(n.labels || [])].some((l) => l.textContent.trim())).map((n) => n.id || n.name));
  check(unnamed.length === 0, `every field has a name for a screen reader (${unnamed})`);
  for (const theme of ["dark", "light"]) {
    await page.evaluate((t) => document.documentElement.setAttribute("data-theme", t), theme);
    await page.waitForTimeout(400);
    await page.screenshot({ path: path.join(out, `desktop-launcher-${theme}.png`) });
  }

  const emptyPanel = { folder: dirs.atlas, source: ".flywheel.toml", store: "", worker: {}, autopilot: {}, phases: [], runs: [], live: [], claims: [], alerts: [], pauses: [] };
  const fits = (pg, sel) => pg.evaluate((q) => {
    const r = document.querySelector(q).getBoundingClientRect();
    return r.left >= 0 && r.right <= innerWidth && r.width >= 110;
  }, sel);
  const typedInDrawer = async (pg, where) => {
    let sent = null;
    await pg.route(/\/api\/flywheel\/panel\?/, (route) => route.fulfill({ json: { ...emptyPanel, generated_at: "2026-01-01T00:00:00Z" } }));
    await pg.route(/\/api\/flywheel\/worker$/, (route) => {
      sent = route.request().postDataJSON();
      return route.fulfill({ status: 400, json: { error: "refused by the test" } });
    });
    await pg.evaluate(({ id, folder }) => {
      flywheel.close();
      localStorage.setItem(`fw-hub.worker-account.${id}`, "claude/work");
      flywheel.open(folder, id);
    }, { id: ws.id, folder: dirs.atlas });
    const select = pg.locator("[data-fw-worker-model]");
    const other = pg.locator("[data-fw-worker-model-other]");
    await until(`${where}: the drawer lists models`, () => pg.evaluate(() => (document.querySelector("[data-fw-worker-model]")?.options.length || 0) > 3), 8000);
    check(await other.isHidden(), `${where} drawer: no id box until Other... is picked`);
    await select.selectOption({ label: "Other..." });
    await other.pressSequentially("claude-ne");
    const redrawn = await pg.evaluate(async () => {
      const before = document.querySelector("[data-fw-worker-model-other]");
      for (let i = 0; i < 200 && before.isConnected; i++) await new Promise((r) => setTimeout(r, 50));
      return !before.isConnected && document.activeElement.matches("[data-fw-worker-model-other]");
    });
    await pg.keyboard.type("xt-9");
    check(redrawn && await other.inputValue() === "claude-next-9", `${where} drawer: a refresh while typing keeps the id, focus and caret (${redrawn}, ${await other.inputValue()})`);
    check(await fits(pg, "[data-fw-worker-model-other]"), `${where} drawer: the id box fits`);
    await pg.screenshot({ path: path.join(out, `${where}-drawer-other.png`) });
    await pg.locator(".fw-start").first().click();
    await until(`${where}: the worker is posted`, () => sent, 5000);
    checkSame([sent.agent, sent.account, sent.model], ["claude", "work", "claude-next-9"], `${where} drawer: the worker starts on the typed id`);
    await pg.evaluate(() => flywheel.close());
  };
  const typedInHandoff = async (pg, where) => {
    const old = await api("POST", "/api/sessions", { workspace_id: ws.id, kind: "claude", name: `old-${where}`, repo: dirs.atlas, cols: 100, rows: 30 });
    const idFile = path.join(started, `${old.id}.id`);
    await until("the old session runs", () => fs.existsSync(idFile) && fs.readFileSync(idFile, "utf8").includes(" "), 15000);
    const [sid, secret] = fs.readFileSync(idFile, "utf8").split(" ");
    const answer = await fetch(`${base}/api/telemetry/mcp`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-flywheel-session": sid, "x-flywheel-secret": secret },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "handoff", arguments: { prompt: "carry on", model: "opus" } } }),
    });
    const offered = await answer.json();
    check(!!offered.result && !offered.result.isError, `${where} handoff: proposed (${JSON.stringify(offered).slice(0, 200)})`);
    await pg.evaluate(() => attention.openQueue());
    await pg.locator("#dlg-needs li", { hasText: old.name }).locator(".attn-review").first().click();
    await pg.waitForSelector("#dlg-successor[open]");
    await until(`${where}: the sheet lists models`, () => pg.evaluate(() => document.querySelector("#sc-model").options.length > 3), 8000);
    check(await pg.locator("#sc-model").inputValue() === "opus" && await pg.locator("#sc-model-other").isHidden(), `${where} handoff: starts on the proposed model`);
    await pg.locator("#sc-model").selectOption({ label: "Other..." });
    await pg.locator("#sc-start").click();
    check(await pg.evaluate(() => document.querySelector("#dlg-successor").open && document.activeElement.id === "sc-model-other"), `${where} handoff: Other... without an id starts nothing and asks for it`);
    await pg.locator("#sc-model-other").fill(" claude-next-9 ");
    check(await fits(pg, "#sc-model-other"), `${where} handoff: the id box fits`);
    await pg.screenshot({ path: path.join(out, `${where}-handoff-other.png`) });
    const before = new Set(fs.readdirSync(started));
    await pg.locator("#sc-start").click();
    const argsFile = await until(`${where}: the successor runs`, () => fs.readdirSync(started).find((f) => f.endsWith(".args") && !before.has(f)), 15000);
    await until("its arguments are written", () => fs.readFileSync(path.join(started, argsFile), "utf8").endsWith("\n"), 5000);
    const args = fs.readFileSync(path.join(started, argsFile), "utf8").split("\n");
    check(args[args.indexOf("--model") + 1] === "claude-next-9", `${where} handoff: the agent is started with the typed id (${args[args.indexOf("--model") + 1]})`);
  };

  const lists = await openHub({ viewport: { width: 1440, height: 900 } });
  const lp = lists.page;
  let release;
  const held = () => new Promise((r) => (release = r));
  let gate = held();
  await lists.context.route(/\/api\/accounts$/, async (route) => {
    await gate;
    await route.fallback();
  });
  await lists.context.route(/\/api\/flywheel\/panel\?/, (route) => route.fulfill({ json: emptyPanel }));
  const optionsOf = (sel) => lp.evaluate((q) => [...(document.querySelector(q)?.options || [])].map((o) => o.value), sel);
  const drawer = async (remembered) => {
    await lp.evaluate(({ id, folder, value }) => {
      flywheel.close();
      localStorage.setItem(`fw-hub.worker-account.${id}`, value);
      flywheel.open(folder, id);
    }, { id: ws.id, folder: dirs.atlas, value: remembered });
    await until("the drawer lists Claude's logins", async () => (await optionsOf("[data-fw-worker-account]")).includes("claude/work"), 5000);
  };
  const runNow = () => lp.locator("[data-fw-worker-account]").inputValue();
  await drawer("codex/work");
  check(!(await optionsOf("[data-fw-worker-account]")).includes("gemini/work") && await runNow() === "codex/work", "worker drawer: Claude's logins show before Codex answers, the remembered Codex login kept");
  await lp.locator("[data-fw-worker-account]").selectOption("claude/work");
  release();
  await lp.locator("[data-fw-worker-account]").blur();
  await until("the other agents' logins arrive", async () => (await optionsOf("[data-fw-worker-account]")).includes("codex/work"), 5000);
  check(await runNow() === "claude/work", "worker drawer: a login picked while Codex was checked stays picked");
  await until("the drawer lists Claude's models", async () => (await optionsOf("[data-fw-worker-model]")).includes("haiku"), 5000).catch(() => {});
  checkSame(await optionsOf("[data-fw-worker-model]"), ["", "opus", "fable", "sonnet", "haiku", "..."], "worker drawer: the models are the ones the CLI lists");
  gate = held();
  await drawer("codex/stale");
  check(await runNow() === "codex/stale", "worker drawer: a remembered login shows while it is checked");
  release();
  await until("the check answers", async () => await runNow() === "", 5000).catch(() => {});
  check(await runNow() === "", "worker drawer: a remembered login that is signed out is dropped once known");
  gate = held();
  await lp.evaluate((id) => { flywheel.close(); fanout.openLaunch(id); }, ws.id);
  const claudeLogin = 'select[aria-label="Claude Code account"], select[aria-label="Claude account"]';
  const codexLogin = 'select[aria-label="Codex account"]';
  await until("the fan-out form lists Claude's logins", async () => (await optionsOf(claudeLogin)).includes("work"), 5000).catch(() => {});
  check((await optionsOf(claudeLogin)).includes("work") && !(await optionsOf(codexLogin)).includes("work"), "fan-out: Claude's logins do not wait for Codex");
  await lp.evaluate((sel) => { document.querySelector(sel).value = "work"; }, claudeLogin);
  release();
  await until("Codex's logins arrive", async () => (await optionsOf(codexLogin)).includes("work"), 5000).catch(() => {});
  check((await optionsOf(codexLogin)).includes("work") && await lp.locator(claudeLogin).inputValue() === "work", "fan-out: Codex's logins join, the Claude pick stays");
  const rows = () => lp.evaluate(() => [...document.querySelectorAll(".fo-cand-row")].map((r) => [r.querySelector(".fo-kind").value, r.querySelector(".fo-model select").selectedOptions[0].textContent]));
  await until("the fan-out's models are named", async () => /5\.6/.test((await rows())[0][1]), 5000).catch(() => {});
  checkSame(await rows(), [["claude", "Opus 5.6 (opus)"], ["claude", "Sonnet 5.6 (sonnet)"], ["codex", "model (CLI default)"]], "fan-out: the candidates start on listed models");
  const third = lp.locator(".fo-cand-row").nth(2);
  await third.locator(".fo-model select").selectOption("gpt-6-luna");
  const foEffort = 'select[aria-label="Codex effort"]';
  check(!(await optionsOf(foEffort)).includes("ultra"), "fan-out: an effort one of its models does not take is not offered");
  await third.locator(".fo-model select").selectOption({ label: "Other..." });
  await third.locator('input[aria-label="Model id"]').fill("gpt-next");
  check((await optionsOf(foEffort)).includes("ultra"), "fan-out: an unknown model is offered every level");
  let candidates = null;
  await lists.context.route(/\/api\/fanouts$/, (route) => {
    if (route.request().method() !== "POST") return route.continue();
    candidates = route.request().postDataJSON().candidates;
    return route.fulfill({ status: 400, json: { error: "refused by the test" } });
  });
  await lp.locator('textarea[placeholder^="The task"]').fill("go");
  await lp.locator('input[aria-label="Grader command"]').fill("true");
  await lp.screenshot({ path: path.join(out, "desktop-fanout-models.png") });
  await lp.locator('dialog[open] button[type="submit"]').click();
  await until("the fan-out is posted", () => candidates, 5000);
  checkSame(candidates.map((c) => [c.kind, c.model]), [["claude", "opus"], ["claude", "sonnet"], ["codex", "gpt-next"]], "fan-out: each candidate is sent with its model");
  await lists.context.close();
  const wide = await openHub({ viewport: { width: 1440, height: 900 } });
  await typedInDrawer(wide.page, "desktop");
  await typedInHandoff(wide.page, "desktop");
  await wide.context.close();

  const phone = await openHub({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });
  const pp = phone.page;
  await steadyChecks(pp, phone.net, "phone");
  for (const kind of ["claude", "codex", "gemini"]) {
    await forget(pp);
    await openForm(kind, pp);
    const fit = await pp.evaluate(() => {
      const body = document.querySelector(".ns-body");
      const small = [...document.querySelectorAll("#dlg-session button, #dlg-session input, #dlg-session select, .kind-card")]
        .filter((n) => n.checkVisibility({ visibilityProperty: true }) && !["radio", "checkbox"].includes(n.type))
        .filter((n) => n.offsetHeight < 44 || n.offsetWidth < 44).map((n) => `${n.id || n.className} ${n.offsetWidth}x${n.offsetHeight}`);
      const past = [...document.querySelectorAll("#dlg-session *")].filter((n) => n.checkVisibility() && n.getBoundingClientRect().right > window.innerWidth + 1).map((n) => n.id || n.className);
      return { hidden: body.scrollHeight - body.clientHeight, small, past };
    });
    check(fit.hidden <= 0 && !fit.small.length && !fit.past.length, `phone ${kind}: no scrolling, targets of 44px, nothing cut off (${JSON.stringify(fit)})`);
    if (kind !== "gemini") {
      await pp.locator("#agent-account").selectOption("work");
      const line = await quota(pp);
      check(line.full && !line.cut, `phone ${kind}: the used-up note is whole (${JSON.stringify(line)})`);
    }
    await pp.screenshot({ path: path.join(out, `phone-launcher-${kind}.png`) });
  }
  await pp.locator("#ns-folder").tap();
  await pp.waitForSelector("#ns-folder-pop:popover-open");
  await pp.locator(".repo-choice", { hasText: "fjord" }).first().scrollIntoViewIfNeeded();
  const list = await pp.evaluate(() => {
    const pop = document.querySelector("#ns-folder-pop");
    const folders = pop.querySelector(".repo-list");
    const r = pop.getBoundingClientRect();
    return r.top >= 0 && r.bottom <= innerHeight && r.left >= 0 && r.right <= innerWidth
      && pop.scrollHeight <= pop.clientHeight && folders.scrollHeight > folders.clientHeight && getComputedStyle(folders).overflowY === "auto";
  });
  await pp.screenshot({ path: path.join(out, "phone-launcher-folder.png") });
  await pp.locator(".repo-choice", { hasText: "fjord" }).first().tap();
  await pp.waitForFunction(() => !document.querySelector("#ns-folder-pop").matches(":popover-open"));
  check(list && /fjord/.test(await pp.locator("#ns-folder").textContent()), "phone: the folder list fits, scrolls, and a tap picks");
  await pp.locator("#agent-prompt").tap();
  await pp.setViewportSize({ width: 390, height: 480 });
  await pp.waitForFunction(() => document.querySelector("#dlg-session").getBoundingClientRect().height <= 480);
  const typing = await pp.evaluate(() => {
    const at = (sel) => document.querySelector(sel).getBoundingClientRect();
    const hit = (r) => document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    const go = at("#session-submit");
    return { go: go.bottom <= innerHeight && document.querySelector("#session-submit").contains(hit(go)), prompt: at("#agent-prompt").top >= 0 && at("#agent-prompt").bottom <= go.top };
  });
  checkSame(typing, { go: true, prompt: true }, "phone: with the keyboard open the prompt and Launch are both in reach");
  await pp.screenshot({ path: path.join(out, "phone-launcher-keyboard.png") });
  await pp.locator("#agent-prompt").fill("from the phone");
  await pp.locator("#session-submit").tap();
  checkSame(await until("the phone launches", () => phone.net.posted, 5000), plain("gemini", { repo: dirs.fjord, prompt: "from the phone" }), "phone: agent, folder, prompt, Launch");
  await phone.context.close();
  const small = await openHub({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });
  await typedInDrawer(small.page, "phone");
  await typedInHandoff(small.page, "phone");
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
