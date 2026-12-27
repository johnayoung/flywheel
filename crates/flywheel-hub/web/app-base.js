"use strict";

const $ = (sel, root = document) => root.querySelector(sel);
const SVG_NS = "http://www.w3.org/2000/svg";

function dispatchOn(event) {
  const handler = this.__on && this.__on[event.type];
  return handler ? handler.call(this, event) : undefined;
}

function el(tag, props, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props || {})) {
    if (value === undefined || value === null) continue;
    if (key === "dataset") Object.assign(node.dataset, value);
    else if (key.startsWith("on")) {
      (node.__on || (node.__on = {}))[key.slice(2)] = value;
      node.addEventListener(key.slice(2), dispatchOn);
    }
    else if (key in node && key !== "role") node[key] = value;
    else if (value !== false) node.setAttribute(key, value === true ? "" : value);
  }
  for (const child of children.flat()) {
    if (child !== null && child !== undefined && child !== false) node.append(child);
  }
  return node;
}

const MORPH_FORM = new Set(["INPUT", "TEXTAREA", "SELECT"]);
function morphKey(node) {
  if (node.nodeType !== 1) return null;
  const key = node.getAttribute("data-id") || node.getAttribute("data-wk") || node.id;
  return key ? `${node.tagName}#${key}` : null;
}
function morphNode(old, next) {
  if (old.nodeType !== 1) {
    if (old.nodeValue !== next.nodeValue) old.nodeValue = next.nodeValue;
    return old;
  }
  for (const { name } of [...old.attributes]) if (!next.hasAttribute(name)) old.removeAttribute(name);
  for (const { name, value } of next.attributes) if (old.getAttribute(name) !== value) old.setAttribute(name, value);
  old.__on = next.__on;
  if (next.__on) for (const type of Object.keys(next.__on)) old.addEventListener(type, dispatchOn);
  if (old.onclick !== next.onclick) old.onclick = next.onclick;
  if (MORPH_FORM.has(old.tagName) && old !== document.activeElement && old.value !== next.value) old.value = next.value;
  if (MORPH_FORM.has(old.tagName) && old.checked !== next.checked) old.checked = next.checked;
  if (!MORPH_FORM.has(old.tagName) || old.tagName === "SELECT") morph(old, [...next.childNodes]);
  return old;
}
function morph(parent, next) {
  const kids = next.flat().filter((n) => n !== null && n !== undefined && n !== false)
    .map((n) => (typeof n === "string" ? document.createTextNode(n) : n));
  const keyed = new Map();
  const loose = [];
  for (const child of parent.childNodes) {
    const key = morphKey(child);
    if (key && !keyed.has(key)) keyed.set(key, child);
    else loose.push(child);
  }
  const used = new Set();
  const wanted = kids.map((n) => {
    if (n.isConnected) {
      used.add(n);
      return n;
    }
    const key = morphKey(n);
    let match = key ? keyed.get(key) : null;
    if (!match) {
      const at = loose.findIndex((o) => !used.has(o) && o.nodeType === n.nodeType &&
        (o.nodeType !== 1 || (o.tagName === n.tagName && !morphKey(o))));
      if (at >= 0) match = loose[at];
    }
    if (match && !used.has(match) && match.nodeType === n.nodeType && (match.nodeType !== 1 || match.tagName === n.tagName)) {
      used.add(match);
      return morphNode(match, n);
    }
    return n;
  });
  const keep = new Set(wanted);
  for (const child of [...parent.childNodes]) if (!keep.has(child)) child.remove();
  wanted.forEach((node, i) => {
    if (parent.childNodes[i] !== node) parent.insertBefore(node, parent.childNodes[i] || null);
  });
}

function icon(id) {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS(SVG_NS, "use");
  use.setAttribute("href", `#i-${id}`);
  svg.append(use);
  return svg;
}

const isAgent = (s) => !!s && window.FwHubAgents.is(s.kind);

function span(seconds) {
  if (seconds < 60) return `${Math.floor(seconds)}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h`;
  return `${Math.floor(seconds / 86400)}d`;
}

function age(iso) {
  const seconds = Math.max(0, (Date.now() - Date.parse(iso)) / 1000);
  return Number.isFinite(seconds) ? span(seconds) : "";
}

const ageMs = (ms) => span(Math.max(0, ms) / 1000);
const sinceMs = (ts) => (ts ? ageMs(Date.now() - ts) : "");

function iconButton(id, title, onclick, danger) {
  return el(
    "button",
    {
      type: "button",
      className: `icon${danger ? " danger" : ""}`,
      title,
      "aria-label": title,
      onclick: (event) => {
        event.stopPropagation();
        onclick(event);
      },
    },
    icon(id),
  );
}

const IS_MAC = /mac|iphone|ipad/i.test(
  (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || "",
);
const MOD = IS_MAC ? "Ctrl Opt" : "Alt";

const basename = (path) => path.replace(/\/+$/, "").split("/").pop() || path;
const folderLabel = (folder) => folder.name || basename(folder.path);
const pad2 = (n) => String(n).padStart(2, "0");
const glyphFor = window.FwHubAgents.glyph;

const NARROW = "(max-width: 760px)";

const store = {
  get(key, fallback) {
    try {
      const raw = window.localStorage.getItem(`fw-hub.${key}`);
      return raw === null ? fallback : JSON.parse(raw);
    } catch (_) {
      return fallback;
    }
  },
  set(key, value) {
    try {
      window.localStorage.setItem(`fw-hub.${key}`, JSON.stringify(value));
    } catch (_) {
    }
  },
};

const settings = window.FwHubSettings({
  $, el, icon, store, IS_MAC, age,
  rawApi: (...args) => rawApi(...args),
  digestSection: (rerender) => digests.settingsSection(rerender),
  toast: (...args) => commands.toast(...args),
  copyText: (text) => commands.copyText(text),
  attachedLocal: () => {
    const session = sessionById(state.attached);
    return session && !session.machine ? session.id : null;
  },
});
const net = window.FwHubNet({ prefs: settings });
const keyHint = (id) => settings.keyOf(id);
const withKey = (text, id) => window.FwHubFmt.withKey(text, keyHint(id));

const state = {
  workspaces: [],
  sessions: [],
  kinds: null,
  view: null,
  layouts: {},
  confirmed: {},
  layoutQueue: {},
  layoutLoading: new Set(),
  panes: new Map(),
  focusId: null,
  solo: null,
  stageKey: "",
  stageView: null,
  currentWorkspace: store.get("workspace", null),
  scope: store.get("scope", "all"),
  restingOpen: store.get("resting-open", window.matchMedia("(max-width: 760px)").matches),
  groupBy: store.get("group-by", ""),
  endedOpen: new Set(),
  filter: "",
  dense: store.get("dense", false),
  listHidden: store.get("list-hidden", false),
  scopeFollows: null,
  repoChoice: store.get("repo-choice", {}),
  wsErrors: {},
  renaming: null,
  snapshot: "",
  offline: 0,
  notice: "",
  noticeTitle: "",
  dividerHeld: new Set(),
  attachedMeta: null,
  closing: new Set(),
  navSeq: 0,
  hashSettled: 0,
  refreshSeq: 0,
  refreshApplied: 0,
  agent: {},
  rollup: {},
  events: null,
  eventsRetry: 0,
  eventsCursor: "",
  restarted: false,
  hubVersion: null,
  refreshRetry: null,
  eventsTimer: null,
  poller: null,
  viewing: undefined,
};

const CLIENT_ID = (() => {
  const kept = store.get("client", null);
  if (typeof kept === "string" && /^[A-Za-z0-9_-]{8,64}$/.test(kept)) return kept;
  const bytes = new Uint8Array(16);
  window.crypto.getRandomValues(bytes);
  const id = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  store.set("client", id);
  return id;
})();

const sessionById = (id) => state.sessions.find((s) => s.id === id);
const workspaceById = (id) => state.workspaces.find((w) => w.id === id);

function orderedSessions() {
  const out = [];
  for (const workspace of state.workspaces) {
    for (const session of state.sessions) {
      if (session.workspace_id === workspace.id) out.push(session);
    }
  }
  return out;
}

const attachable = () => orderedSessions().filter((s) => s.live);

const AGENT_LOOK = {
  blocked: { dot: "blocked", label: "blocked", tone: "bad" },
  asking: { dot: "asking", label: "asking", tone: "bad" },
  compacting: { dot: "compacting", label: "compacting", tone: "live" },
  working: { dot: "working", label: "working", tone: "live" },
  failed: { dot: "bad", label: "failed", tone: "bad" },
  background: { dot: "background", label: "background", tone: "live" },
  done: { dot: "agent-done", label: "done", tone: "brass" },
  idle: { dot: "idle", label: "resting", tone: "" },
};
const AGENT_COARSE = {
  blocked: "blocked", asking: "done", compacting: "working", working: "working",
  failed: "done", background: "working", done: "done", idle: "idle",
};
const QUIET_MS = 5 * 60 * 1000;

const reachable = (session) => !session.machine || machines.reachable(session.machine);
const runningNow = (session) => !!session.live && session.state === "running" && reachable(session);

function agentStatus(session) {
  if (session.kind === "shell" || session.state !== "running" || !session.live) return null;
  if (!reachable(session)) return null;
  const pushed = state.agent[session.id];
  if (!pushed) return null;
  const shown = AGENT_LOOK[pushed.state] ? pushed.state : pushed.status;
  if (!AGENT_LOOK[shown]) return null;
  return { ...pushed, state: shown, status: AGENT_COARSE[shown] };
}

function doingOf(session, agent) {
  const t = sessionTelemetry.get(session.id);
  if (!agent || !t) return null;
  const call = (c) => (c.summary ? `${c.name} ${c.summary}` : c.name);
  if (agent.state === "working") {
    if (t.tool) return { what: t.tool.name, more: t.tool.summary || "", age: sinceMs(t.tool.since) };
    if (t.last_call) return { what: "thinking", more: `after ${call(t.last_call)}`, age: sinceMs(t.last_call.since) };
    return { what: "thinking", more: t.turn_title || "", age: sinceMs(t.turn_started) };
  }
  if (agent.state === "compacting") {
    const pct = t.context ? `${t.context.exact === false ? "~" : ""}${Math.round(t.context.pct)}% used` : "";
    return { what: "compacting context", more: pct, age: sinceMs(t.compacting || t.since) };
  }
  if (agent.state === "background") {
    return { what: "turn done", count: window.FwHubFmt.stillRunning(t), more: "still running", age: sinceMs(t.since) };
  }
  return null;
}

function handedTo(session, agent) {
  if (!agent || (agent.state !== "idle" && agent.state !== "done")) return null;
  const t = sessionTelemetry.get(session.id);
  if (!t || !t.continued_by) return null;
  const next = sessionById(t.continued_by);
  return next ? next.name : String(t.continued_by).slice(0, 8);
}

function quietFor(session, agent) {
  if (!agent || agent.status !== "working") return 0;
  const t = sessionTelemetry.get(session.id);
  const quiet = t && t.last_ts ? Date.now() - t.last_ts : 0;
  return quiet >= QUIET_MS ? quiet : 0;
}

function statusLook(session) {
  if (!reachable(session)) {
    const link = machines.linkOf(session.machine) || "offline";
    return {
      dot: "gone",
      label: link,
      tone: "",
      title: `machine ${session.machine} is ${link}: this is its last known state`,
    };
  }
  const agent = agentStatus(session);
  if (agent) {
    const look = AGENT_LOOK[agent.state];
    const quiet = quietFor(session, agent);
    const title = agent.detail ? `${look.label}: ${agent.detail}` : look.label;
    if (quiet) {
      const label = `quiet ${ageMs(quiet)}`;
      return { dot: "quiet", label, tone: "quiet", state: agent.state, quiet, detail: agent.detail || "", title: `${title}, no event for ${ageMs(quiet)}` };
    }
    const handed = handedTo(session, agent);
    if (handed) {
      return { dot: "handed", label: "handed off", tone: "", state: agent.state, quiet: 0, detail: "", title: `handed off to ${handed}` };
    }
    return { ...look, state: agent.state, quiet: 0, detail: agent.detail || "", title };
  }
  const worker = session.worker;
  if (session.state === "running" && session.live && worker && !worker.running) {
    if (Array.isArray(session.command) && session.command[3] === "fw-autopilot") {
      const code = worker.exit_status;
      const title = code == null ? "fw autopilot exited" : `fw autopilot exited with status ${code}; its shell is still open`;
      if (code == null || code === 0) return { dot: "done", label: "autopilot stopped", tone: "", title };
      return { dot: "bad", label: `autopilot exit ${code}`, tone: "bad", title };
    }
    const scoped = Array.isArray(session.command) && session.command.some((a) => String(a).startsWith("--task="));
    const code = worker.exit_status;
    const title = code == null ? "fw worker exited" : `fw worker exited with status ${code}; its shell is still open`;
    if (code === 0) return { dot: "done", label: scoped ? "verified" : "worker done", tone: "", title };
    if (code == null) return { dot: "done", label: "worker exited", tone: "", title };
    const label = scoped && code === 1 ? "not verified" : scoped && code === 2 ? "refused" : `worker exit ${code}`;
    return { dot: "bad", label, tone: "bad", title };
  }
  if (session.state === "running") {
    return session.live
      ? { dot: "live", label: "live", tone: "live" }
      : { dot: "gone", label: "gone", tone: "" };
  }
  if (session.state === "exited") {
    if (session.ended) {
      const e = session.ended;
      const label = e.successor ? "replaced" : e.by && e.by.kind === "session" ? "ended" : "killed";
      return { dot: "done", label, tone: "", title: endedHow(session) };
    }
    if (session.signal) return { dot: "bad", label: session.signal, tone: "bad" };
    if (session.code == null) return { dot: "done", label: "exited", tone: "" };
    return session.code === 0
      ? { dot: "done", label: "done", tone: "" }
      : { dot: "bad", label: `exit ${session.code}`, tone: "bad" };
  }
  if (session.restore_error) return { dot: "bad", label: "not restored", tone: "bad" };
  return { dot: "stopped", label: "stopped", tone: "" };
}

function endedHow(session) {
  const e = session && session.ended;
  if (!e) return null;
  const name = (id, then) => (sessionById(id) || {}).name || then || String(id || "").slice(0, 8);
  const by = e.by && e.by.kind === "session" ? name(e.by.id, e.by_name) : "you";
  if (e.successor) return `replaced by ${name(e.successor, e.successor_name)} at the request of ${by}`;
  return e.by && e.by.kind === "session" ? `ended by ${by}` : "killed by you";
}

const exitHow = (info) =>
  endedHow(info) ||
  (info.signal ? `killed by ${info.signal}` : info.code == null ? "exit code unknown" : `exit code ${info.code}`);

function goneText(session) {
  if (session.state === "stopped" && session.restore_error) {
    return `${session.name} was running when the hub stopped, but could not be restored: ${session.restore_error}.`;
  }
  if (session.state === "stopped") {
    return `${session.name} was running when the hub stopped; its terminal did not survive the restart.`;
  }
  if (session.state === "exited") {
    return `${session.name} ended (${exitHow(session)}) before the hub restarted; its terminal is gone.`;
  }
  return `${session.name} has no terminal on this hub.`;
}

async function rawApi(method, path, body, signal) {
  const init = { method, credentials: "same-origin", headers: {}, signal };
  if (body !== undefined) {
    init.headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  const response = await fetch(path, init);
  if (response.status === 401) {
    window.location.replace("/" + window.location.hash);
    throw new Error("signed out");
  }
  const text = await response.text();
  let data = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch (_) {
    throw new Error(`${response.status} ${response.statusText}`);
  }
  if (!response.ok) {
    const error = new Error((data && data.error) || response.statusText);
    error.status = response.status;
    if (data && data.machine_state) error.machineState = data.machine_state;
    throw error;
  }
  return data;
}

const api = (method, path, body) => rawApi(method, machines.route(method, path, body), body);

const machines = window.FwHubMachines({
  $, el, icon, state, rawApi,
  clientId: CLIENT_ID,
  toast: (...args) => commands.toast(...args),
  confirmDialog: (options) => confirmDialog(options),
  currentView: () => currentView(),
  onChange: () => renderSoon(),
  onStatusChange: () => renderStatus(),
  onStatus: (message) => applyStatus(message),
  onEvent: (message, machine) => onPush(message, machine),
  onMachineFlywheel: (machine) => {
    flywheel.reloadMachine(machine);
    activity.onMachine(machine);
    fleet.onMachine(machine);
  },
  signedOut: (why) => window.location.replace("/?signed_out=" + why + window.location.hash),
});

const commands = window.FwHubCommands({
  $,
  el,
  icon,
  isAgent,
  toastsOn: () => settings.get("notifications.toasts", true) !== false,
  api,
  state,
  sessionById,
  workspaceById,
  keyOf: (id) => keyHint(id),
  openSession: (id) => openSession(id),
  flipTo: (id, from) => flipTo(id, from),
  refresh: () => refresh(),
  termSize: () => sizeHint(),
  focusTerminal: () => focusTerminal(),
  onOpen: () => closeOverlays("commands"),
  handoff: () => handoff,
  replies: () => replies,
});

const replies = window.FwHubReplies({
  el,
  icon,
  api,
  state,
  sessionById,
  isAgent,
  toast: (...args) => commands.toast(...args),
  copyText: (text) => commands.copyText(text),
  onChange: (id) => commands.repliesChanged(id),
});

const files = window.FwHubFiles({
  el,
  icon,
  api,
  toast: (...args) => commands.toast(...args),
  copyText: (text) => commands.copyText(text),
  refresh: () => refresh(true),
});

function closeOverlays(keep) {
  if (keep !== "commands" && commands.isOpen()) commands.toggle();
  if (keep !== "flywheel") flywheel.close();
  if (keep !== "review") review.close();
  if (keep !== "queue") promptQueue.close();
  if (keep !== "work") work.closeDrawer();
  if (keep !== "decide") attention.closeDock();
  explain.close();
}

const flywheel = window.FwHubFlywheel({
  $, el, icon, api, age, span, state, store, workspaceById, sessionById, folderLabel,
  copyText: (text) => commands.copyText(text),
  keyOf: (id) => settings.keyOf(id),
  machinePrefix: (machine) => machines.prefix(machine),
  openSession: (id, place) => openSession(id, place),
  toast: commands.toast,
  confirmDialog: (options) => confirmDialog(options),
  refresh: () => refresh(),
  rerender: () => render(),
  onOpen: () => closeOverlays("flywheel"),
  focusTerminal: () => focusTerminal(),
  fanOutTask: (folder, workspaceId, taskId) => fanoutTask.fanOutTask(folder, workspaceId, taskId),
  termSize: () => sizeHint(),
  notifyGate: (folder, label, count) => notify.gate(folder, label, count),
});

const fanout = window.FwHubFanout({
  $, el, icon, api, state, age, sessionById, workspaceById, folderLabel,
  openSession: (id) => openSession(id),
  openReview: async (id) => {
    await openSession(id);
    review.open(id);
  },
  toast: (...args) => commands.toast(...args),
  refresh: () => refresh().catch(() => {}),
  termSize: () => sizeHint(),
  focusTerminal: () => focusTerminal(),
  onChange: () => render(),
  task: () => fanoutTask,
});
const fanoutTask = window.FwHubFanoutTask({
  el, api,
  toast: (...args) => commands.toast(...args),
  focusTerminal: () => focusTerminal(),
  openLaunch: (workspaceId, seed) => fanout.openLaunch(workspaceId, seed),
  openFlywheel: (folder, workspaceId) => {
    fanout.close();
    flywheel.open(folder, workspaceId);
  },
  startWorker: (folder, workspaceId, taskId) => {
    fanout.close();
    return flywheel.startWorkerIn(folder, workspaceId, taskId);
  },
  pendingTasks: (folder, except) => flywheel.pendingTasks(folder, except),
  onPromoted: () => fanout.reload(),
});

const pwa = window.FwHubPwa();
const attention = window.FwHubAttention({
  $, el, morph, icon, age, state, workspaceById, agentStatus, openSession: (id) => openSession(id),
  flywheel,
  fanout,
  queue: () => promptQueue,
  telemetryOf: (id) => sessionTelemetry.get(id) || null,
  machinePrefix: (machine) => machines.prefix(machine),
  api: (...args) => api(...args),
  refresh: () => refresh(),
  rerender: () => render(),
  tick: () => backgroundRender(),
  onOpen: () => closeOverlays("decide"),
  focusTerminal: () => focusTerminal(),
  toast: (...args) => commands.toast(...args),
  copyText: (text) => commands.copyText(text),
  confirm: (options) => confirmDialog(options),
  openSpec: (id) => specs.open(id),
  specSignature: () => specs.signature(),
  statusLook: (session) => statusLook(session),
  inspect: {
    hover: (id, node) => inspector.hover(id, node),
    leave: () => inspector.leave(),
    toggle: (id, node) => inspector.toggle(id, node),
  },
});
const notify = window.FwHubNotify({
  $, state, store, prefs: settings, sessionById, workspaceById, pwa, api, attention, toast: commands.toast,
  openSession: (id) => openSession(id),
  openFolder: (folder) => flywheel.open(folder),
  present: () => present(),
});
const worktrees = window.FwHubWorktree({ $, el, icon, api });
const launcher = window.FwHubLauncher({
  $, el, api, state, store, worktrees, age,
  defer: (key, fn) => net.defer(key, fn),
  agentDefaults: (kind) => ({
    model: settings.get(`agents.${kind}.model`, "") || "",
    ...Object.fromEntries(((window.FwHubAgents.of(kind) || {}).options || [])
      .filter((o) => !o.row)
      .map((o) => [o.key, settings.get(`agents.${kind}.${o.key}`, "") || ""])),
  }),
  hubDefault: (id) => settings.hubDefault(id),
  machinePrefix: (machine) => machines.prefix(machine),
  remoteUsage: () => machines.usage(),
  localLabel: () => (machines.any() ? machines.host() || "this hub" : ""),
  toast: (...args) => commands.toast(...args),
  sessionById: (id) => sessionById(id),
  workspaceById: (id) => workspaceById(id),
  selectedKind: () => selectedKind(),
  selectKind: (kind) => {
    const radio = sessionForm.querySelector(`input[name="kind"][value="${kind}"]`);
    if (!radio || radio.disabled) return false;
    radio.checked = true;
    updateSessionPlaceholder();
    return true;
  },
  programOf: (kind) => (kindsHere().find((k) => k.kind === kind) || {}).program || "",
  refresh: () => refresh(),
  createSession: (body, place) => createSession(body, place),
  onRollups: () => {
    const busy = $("#sidebar").contains(document.activeElement) &&
      document.activeElement.matches("input, select, textarea");
    if (!busy) backgroundRender();
  },
  onSessionUsage: (id) => {
    if (state.attached === id) launcher.renderHeader(sessionById(id));
    clearTimeout(state.usageRender);
    state.usageRender = setTimeout(() => {
      const busy = $("#sidebar").contains(document.activeElement) &&
        document.activeElement.matches("input, select, textarea");
      if (!busy) backgroundRender();
    }, 300);
  },
  confirmDialog: (options) => confirmDialog(options),
});
const pullRequests = window.FwHubPr({
  el, icon, api, age, sessionById,
  toast: (...args) => commands.toast(...args),
  confirmDialog: (options) => confirmDialog(options),
  openSession: (id) => openSession(id),
  openReview: (id) => review.open(id),
  attached: () => state.attached,
  notify: () => notify,
});
const review = window.FwHubReview({
  $, el, icon, api, state, sessionById, age,
  keyOf: (id) => keyHint(id),
  toast: commands.toast,
  copyText: (text) => commands.copyText(text),
  confirmDialog: (options) => confirmDialog(options),
  closeSession: (id) => closeSession(id),
  refresh: () => refresh(),
  focusTerminal: () => focusTerminal(),
  onOpen: () => closeOverlays("review"),
  openFanout: (id) => fanout.open(id),
  handoff: () => handoff,
  pr: () => pullRequests,
});
const legend = window.FwHubLegend({ el });
const explain = window.FwHubExplain({
  $, el, api, legend,
  allowAlways: (id) => perms.allowFor(id),
  lookOf: (id) => {
    const session = sessionById(id);
    return session ? statusLook(session) : null;
  },
});
const search = window.FwHubSearch({
  $, el, icon, api, rawApi, machines, state, sessionById, workspaceById, age, glyphFor,
  keyOf: (id) => settings.keyOf(id),
  toast: commands.toast,
  openSession: (id) => openSession(id),
  openCommandsAt: (id, seq, all) => {
    review.close();
    flywheel.close();
    commands.openAt(id, seq, all);
  },
  livePanes: () => livePanes(),
  focusTerminal: () => focusTerminal(),
  onOpen: () => explain.close(),
  handoff: () => handoff,
});

const handoff = window.FwHubHandoff({
  $, el, icon, api, age, state, sessionById, workspaceById, isAgent, agentStatus,
  toast: (...args) => commands.toast(...args),
  copyText: (text) => commands.copyText(text),
  keyOf: (id) => settings.keyOf(id),
  openSession: (id) => openSession(id),
  refresh: () => refresh().catch(() => {}),
  selection: () => {
    const term = focusedTerm();
    return term && term.hasSelection() ? term.getSelection() : "";
  },
});

const promptQueue = window.FwHubQueue({
  $, el, icon, api, age, state, sessionById, isAgent,
  toast: (...args) => commands.toast(...args),
  keyOf: (id) => settings.keyOf(id),
  confirmDialog: (options) => confirmDialog(options),
  openSession: (id) => openSession(id),
  refresh: () => refresh().catch(() => {}),
  focusTerminal: () => focusTerminal(),
  onOpen: () => closeOverlays("queue"),
});

const broadcast = window.FwHubBroadcast({
  $, el, icon, rawApi, machines, state, sessionById, workspaceById, isAgent, glyphFor,
  statusLook: (session) => statusLook(session),
  toast: (...args) => commands.toast(...args),
  render: () => render(),
  refresh: () => refresh().catch(() => {}),
  openSession: (id) => openSession(id),
  openQueue: (id) => promptQueue.open(id),
  relaunch: (ids) => relaunchAllDialog(ids),
});

const activity = window.FwHubActivity({
  $, el, icon, rawApi, state, sessionById, workspaceById, store,
  toast: (...args) => commands.toast(...args),
  openSession: (id) => openSession(id),
  openCommandsAt: (id, seq, all) => {
    review.close();
    flywheel.close();
    commands.openAt(id, seq, all);
  },
  openReview: (id) => review.open(id),
  openQueue: (id) => promptQueue.open(id),
  openFanout: (id) => fanout.open(id),
  openTranscript: (group, index) => search.openTranscript(group, index),
  onOpen: () => {
    if (search.isOpen()) search.close(false);
    explain.close();
  },
});

const work = window.FwHubWork({
  $, el, morph, icon, rawApi, span, state, sessionById, workspaceById, isAgent, store,
  toast: (...args) => commands.toast(...args),
  agentLook: AGENT_LOOK,
  shownOf: (snap) => {
    const own = snap && sessionTelemetry.get(snap.session);
    const session = own && own.host === snap.host ? sessionById(snap.session) : null;
    const agent = session ? agentStatus(session) : null;
    return agent ? { state: agent.state, look: statusLook(session) } : null;
  },
  machinePrefix: (machine) => machines.prefix(machine),
  focusTerminal: () => focusTerminal(),
  onOpen: () => closeOverlays("work"),
  openSession: (id) => openSession(id),
});

const lazyOpen = (module) => () =>
  module.get().then(
    (made) => made.open(),
    (error) => commands.toast(`Not opened: ${error.message}`, { tone: "bad" }),
  );

const fleetModule = window.FwHubLazy.module("fleet", () => window.FwHubFleet({
  $, el, rawApi, machines, sessionById, workspaceById, work,
  mapWorkspaces: () => ({ list: state.localWorkspaces || [], current: state.currentWorkspace }),
  openSession: (id) => openSession(id),
  openWork: (id) => work.open(id),
  showWork: (options) => work.show(options),
  onOpen: () => {
    if (search.isOpen()) search.close(false);
    explain.close();
  },
}));
const fleet = {
  open: lazyOpen(fleetModule),
  onSnapshot: (...args) => fleetModule.now() && fleetModule.now().onSnapshot(...args),
  onMachine: (name) => fleetModule.now() && fleetModule.now().onMachine(name),
  paletteItems: (cmd) =>
    cmd("Fleet board", "every agent session in lanes: needs you, moving, waiting, finished, idle", () => fleet.open(), "fleet"),
};

const loops = {
  open: lazyOpen(window.FwHubLazy.module("loops", () => window.FwHubLoops({
    el, icon, rawApi,
    openSession: (id) => openSession(id),
    toast: (...args) => commands.toast(...args),
  }))),
};

const digests = window.FwHubDigest({
  $, el, icon, rawApi, store, pwa, sessionById, prefs: settings,
  toast: (...args) => commands.toast(...args),
  openSession: (id) => openSession(id),
  openGate: (run) => flywheel.reload().catch(() => {}).then(() => flywheel.openGate(run)).then((found) => {
    if (!found) commands.toast("That gate is no longer waiting: it was decided, or its run moved on.", { timeout: 6000 });
  }),
  openActivity: (since) => activity.open({ since }),
});

const perms = window.FwHubPerms({
  el, rawApi, state, sessionById, workspaceById,
  toast: (...args) => commands.toast(...args),
});

const sharing = window.FwHubSharing({
  $, el, rawApi, sessionById, span,
  toast: (...args) => commands.toast(...args),
  copyText: (text) => commands.copyText(text),
  confirmDialog: (options) => confirmDialog(options),
  refresh: () => refresh().catch(() => {}),
});

const specs = window.FwHubSpecs({
  $, morph, rawApi, store, sessionById, NARROW,
  toast: (...args) => commands.toast(...args),
  confirm: (options) => confirmDialog(options),
  liveCount: () => state.sessions.filter(runningNow).length,
  folders: () => (state.localWorkspaces || []).flatMap((w) =>
    w.folders.filter((f) => !f.missing).map((f) => ({ workspace: w.name, name: folderLabel(f), path: f.path }))),
  defaultFolder: () => {
    const scoped = scopedWorkspace();
    const folder = scoped && (state.localWorkspaces || []).includes(scoped) && scoped.folders.find((f) => !f.missing);
    return folder ? folder.path : null;
  },
  rerender: () => render(),
  refresh: () => refresh().catch(() => {}),
});

const sessionTelemetry = new Map();
let telemetryPaint = null;

function shownOfTelemetry(t) {
  if (!t) return "";
  const ctx = t.context && t.context.pct >= 80 ? Math.round(t.context.pct) : 0;
  return JSON.stringify([t.status, t.ask, t.continued_by, t.plan, t.tool && [t.tool.name, t.tool.summary],
    t.last_call && [t.last_call.name, t.last_call.summary], t.background, t.blocked_tool,
    t.turn_title, ctx, t.context && t.context.exact, t.compacting]);
}

function noteTelemetry(snapshot, machine) {
  if (machine || !snapshot || !snapshot.session) return;
  const before = shownOfTelemetry(sessionTelemetry.get(snapshot.session));
  sessionTelemetry.set(snapshot.session, snapshot);
  if (shownOfTelemetry(snapshot) === before) return;
  if (telemetryPaint) return;
  telemetryPaint = setTimeout(() => {
    telemetryPaint = null;
    backgroundRender();
  }, 400);
}

async function loadTelemetry() {
  try {
    const page = await rawApi("GET", "/api/telemetry/fleet?host=local&hours=0&limit=1000");
    sessionTelemetry.clear();
    for (const snapshot of page.sessions || []) sessionTelemetry.set(snapshot.session, snapshot);
    render();
  } catch (_) {
  }
}

const BACKGROUND_TIMEOUT_MS = 10000;
function coalesceBackground(run) {
  let running = false;
  let dirty = false;
  return async () => {
    if (running) {
      dirty = true;
      return;
    }
    running = true;
    try {
      do {
        dirty = false;
        const controller = new AbortController();
        const timer = setTimeout(() => controller.abort(), BACKGROUND_TIMEOUT_MS);
        try {
          await run(controller.signal);
        } finally {
          clearTimeout(timer);
          controller.abort();
        }
      } while (dirty);
    } finally {
      running = false;
    }
  };
}

const refreshBackground = coalesceBackground((signal) => refresh(false, signal).catch(() => {}));
const syncMachines = coalesceBackground(async (signal) => {
  if (await machines.sync(signal)) renderSoon();
});

async function refresh(force = true, signal) {
  const seq = ++state.refreshSeq;
  let ws;
  let ss;
  try {
    [ws, ss] = await Promise.all([
      rawApi("GET", "/api/workspaces", undefined, signal),
      rawApi("GET", "/api/sessions", undefined, signal),
      force ? machines.reloadAll() : null,
    ]);
  } catch (error) {
    if (seq < state.refreshApplied) return;
    state.offline += 1;
    $("#offline").hidden = state.offline < 2;
    if (state.events && !state.refreshRetry) {
      state.refreshRetry = setTimeout(() => {
        state.refreshRetry = null;
        refreshBackground();
      }, 1000);
    }
    throw error;
  }
  if (seq < state.refreshApplied) return;
  state.refreshApplied = seq;
  state.offline = 0;
  $("#offline").hidden = true;
  state.localWorkspaces = ws.workspaces;
  state.localSessions = ss.sessions;
  mergeLists();
  mobile.pruneDrafts(state.sessions.map((s) => s.id));
  for (const workspace of state.workspaces) {
    if (!state.confirmed[workspace.id] && !state.layoutLoading.has(workspace.id)) {
      state.layoutLoading.add(workspace.id);
      loadLayout(workspace.id).catch(() => {}).finally(() => state.layoutLoading.delete(workspace.id));
    }
  }
  if (settleRemoved(seq, ws, ss)) return;
  rememberAttached();
  for (const pane of livePanes()) {
    if (pane.drawn) pane.counted = true;
    if (pane.term && pane.size && !pane.replaying && pane.claims() === pane.following) pane.claim();
  }
  const snapshot = JSON.stringify([ws, ss, machines.version()]);
  const busy = $("#sidebar").contains(document.activeElement) &&
    document.activeElement.matches("input, select, textarea");
  if (!force && snapshot === state.snapshot) return;
  if (!force && busy) {
    commands.render();
    return;
  }
  state.snapshot = snapshot;
  if (force) render();
  else backgroundRender();
  const tab = !phone() && state.view ? activeTab() : null;
  if (tab && L.panes(tab.root).some((leaf) => leaf.session && !state.panes.has(leaf.id) && sessionById(leaf.session))) renderStage();
  net.defer("usage", () => launcher.rollupsSoon());
}

function settleRemoved(seq, ws, ss) {
  const shown = livePanes().filter((p) => p.sessionId && seq > (p.shownSeq || 0));
  const gone = shown.filter((p) => !sessionById(p.sessionId));
  for (const pane of shown) {
    const session = sessionById(pane.sessionId);
    if (session && !session.live && !pane.socket && !pane.exited) pane.show(session.id, true);
    else if (session && session.live && session.live.epoch && pane.exited && !pane.socket &&
      session.live.epoch !== pane.epoch) {
      pane.show(session.id);
    }
  }
  if (!gone.length) return false;
  state.snapshot = JSON.stringify([ws, ss, machines.version()]);
  const meta = state.attachedMeta;
  const focused = focusedPane();
  const ours = gone.every((p) => state.closing.has(p.sessionId));
  let message = "";
  if (!ours && gone.includes(focused)) {
    message = `${meta ? meta.name : "That session"} was closed elsewhere (another browser or fw hub).`;
  } else if (!ours) {
    const names = gone.filter((p) => !state.closing.has(p.sessionId)).map((p) => p.lastName || "A session");
    message = `${names.join(", ")} ${names.length === 1 ? "was" : "were"} closed elsewhere (another browser or fw hub).`;
  }
  if (state.view && !workspaceById(state.view)) {
    const name = meta ? meta.workspaceName : "This workspace";
    detach(ours ? undefined : `Workspace ${name} was deleted, and ${meta ? meta.name : "its sessions"} with it.`, "Session removed.");
    return true;
  }
  if (phone()) {
    detach(message || undefined, "Session removed.");
    return true;
  }
  const known = new Set(state.sessions.map((s) => s.id));
  for (const id of [state.view]) {
    if (id && state.layouts[id]) L.prune(state.layouts[id], known);
    if (id && state.confirmed[id]) L.prune(state.confirmed[id], known);
  }
  renderStage();
  if (!state.attached && message) {
    state.notice = message;
    state.noticeTitle = "Session removed.";
    renderMain();
  } else if (message) {
    commands.toast(message, { timeout: 5000 });
  }
  if (state.view) loadLayout(state.view).then(() => renderStage()).catch(() => {});
  return true;
}

function mergeLists() {
  state.workspaces = [...(state.localWorkspaces || []), ...machines.workspaces()];
  state.sessions = [...(state.localSessions || []), ...machines.sessions()];
  noteRelaunches();
}

let lastStale = null;
function noteRelaunches() {
  const now = new Map(state.sessions.filter((s) => s.stale).map((s) => [s.id, s.stale]));
  if (lastStale) {
    for (const s of state.sessions) {
      const before = lastStale.get(s.id);
      if (!before) continue;
      const after = now.get(s.id);
      if (!after && s.state === "running") {
        commands.toast(`${s.name} relaunched${before.cause ? ` ${before.cause}` : ""}`, { timeout: 6000 });
      } else if (after && after.gave_up && after.gave_up !== before.gave_up) {
        commands.toast(`${s.name}: relaunch given up: ${after.gave_up}`, { tone: "bad", timeout: 12000 });
      }
    }
  }
  lastStale = now;
}

let renderTimer = 0;
function renderSoon() {
  clearTimeout(renderTimer);
  renderTimer = setTimeout(refreshBackground, 30);
}

const STALE_LINK = "The session this link points to no longer exists (it was closed, or its workspace deleted).";

const TERM_THEMES = {
  dark: {
    background: "#0c0d0c",
    foreground: "#e6e0cf",
    cursor: "#ff5a1f",
    cursorAccent: "#0c0d0c",
    selectionBackground: "rgba(255, 90, 31, 0.3)",
    black: "#22241f",
    red: "#ef5a4c",
    green: "#a3c76d",
    yellow: "#e3b341",
    blue: "#6fa3d6",
    magenta: "#c98bd1",
    cyan: "#62c2b5",
    white: "#d9d3c3",
    brightBlack: "#5d5a51",
    brightRed: "#ff7a66",
    brightGreen: "#bfe08a",
    brightYellow: "#f4cd68",
    brightBlue: "#93bff0",
    brightMagenta: "#e0a9e6",
    brightCyan: "#86ddd0",
    brightWhite: "#f6f1e4",
  },
  light: {
    background: "#f2eee4",
    foreground: "#23241f",
    cursor: "#e2470c",
    cursorAccent: "#f2eee4",
    selectionBackground: "rgba(226, 71, 12, 0.22)",
    black: "#23241f",
    red: "#bf3324",
    green: "#4b7419",
    yellow: "#8f6300",
    blue: "#245e9c",
    magenta: "#863890",
    cyan: "#0f7066",
    white: "#c9c2b0",
    brightBlack: "#6f6b60",
    brightRed: "#dc4430",
    brightGreen: "#5b8a22",
    brightYellow: "#a87700",
    brightBlue: "#2f72ba",
    brightMagenta: "#9f48aa",
    brightCyan: "#168a7e",
    brightWhite: "#fffdf7",
  },
};
const THEMES = ["auto", "dark", "light"];
const prefersLight = window.matchMedia("(prefers-color-scheme: light)");
const themePref = () => {
  const kept = settings.get("appearance.theme", "auto");
  return THEMES.includes(kept) ? kept : "auto";
};
let theme = themePref();
const resolvedTheme = () => (theme === "auto" ? (prefersLight.matches ? "light" : "dark") : theme);

function applyTheme(next, persist = true) {
  theme = next;
  if (persist && next !== themePref()) settings.set("appearance.theme", next);
  document.documentElement.dataset.theme = theme;
  $("#theme-label").textContent = theme;
  $("#theme-toggle").title = `Theme: ${theme} (click for the next)`;
  for (const pane of livePanes()) {
    if (!pane.term) continue;
    pane.term.options.theme = TERM_THEMES[resolvedTheme()];
    pane.term.options.minimumContrastRatio = contrastFloor();
  }
  sendTheme();
}
const ANSI_KEYS = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
  "brightBlack", "brightRed", "brightGreen", "brightYellow", "brightBlue", "brightMagenta",
  "brightCyan", "brightWhite"];
function themeMessage() {
  const colors = TERM_THEMES[resolvedTheme()];
  return JSON.stringify({
    type: "theme",
    foreground: colors.foreground,
    background: colors.background,
    cursor: colors.cursor,
    ansi: ANSI_KEYS.map((key) => colors[key]),
  });
}
function sendTheme() {
  for (const pane of livePanes()) pane.sendTheme();
}
window.addEventListener("focus", () => sendTheme());
const contrastFloor = () => (resolvedTheme() === "light" ? 4.5 : 1);
prefersLight.addEventListener("change", () => applyTheme(theme, false));

settings.onChange((ids) => {
  const has = (prefix) => ids.some((id) => id === prefix || id.startsWith(prefix));
  if (has("appearance.theme") && themePref() !== theme) applyTheme(themePref(), false);
  if (has("appearance.density")) document.body.classList.toggle("density-compact", settings.get("appearance.density") === "compact");
  if (has("terminal.transcript_ligatures")) document.body.classList.toggle("ligatures", settings.get("terminal.transcript_ligatures") === true);
  if (has("appearance.term_font") || has("appearance.font_size") || has("terminal.")) applyTermPrefs();
  if (has("keyboard.pane_prefix")) setPrefixOn(settings.get("keyboard.pane_prefix", false) === true);
  if (has("keyboard.key_bar")) mobile.render();
  if (has("notifications.alerts")) notify.renderChip();
});
document.body.classList.toggle("density-compact", settings.get("appearance.density") === "compact");
document.body.classList.toggle("ligatures", settings.get("terminal.transcript_ligatures") === true);
