"use strict";

function confirmDialog({ kicker, title, body, ok, alt, tone }) {
  const dialog = $("#dlg-confirm");
  $("#confirm-kicker").textContent = kicker || "confirm";
  $("#confirm-title").textContent = title;
  $("#confirm-body").textContent = body;
  $("#confirm-ok").textContent = ok || "Confirm";
  $("#confirm-alt").textContent = alt || "";
  $("#confirm-alt").hidden = !alt;
  $("#confirm-ok").classList.toggle("danger", tone !== "plain");
  dialog.returnValue = "";
  if (document.body.lastElementChild !== dialog) document.body.append(dialog);
  dialog.showModal();
  $("#confirm-ok").focus();
  return new Promise((resolve) => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "alt" ? "alt" : dialog.returnValue === "ok"), { once: true });
  });
}

async function relaunchAllDialog(ids) {
  document.body.classList.remove("side-open");
  const dialog = $("#dlg-relaunch-all");
  const running = (s) => s && s.state === "running" && isAgent(s) && !s.fallback_command;
  const all = !ids;
  const agents = all
    ? state.sessions.filter((s) => running(s) && !s.machine)
    : ids.map(sessionById).filter(running);
  const updated = window.FwHubAgents.list.filter((a) => a.update && ((all && a.kind === "claude") || agents.some((s) => s.kind === a.kind)));
  const n = agents.length;
  const skipped = all ? 0 : ids.length - n;
  const one = !all && n === 1 ? agents[0] : null;
  $("#rla-title").textContent = all
    ? "Relaunch every agent session"
    : one ? `Relaunch ${one.name}` : `Relaunch ${n} sessions`;
  const where = all ? " on this machine" : one ? "" : `: ${agents.map((s) => s.name).join(", ")}`;
  const how = one
    ? "It relaunches in place and resumes its conversation once it is at rest: never mid-turn."
    : "Each relaunches in place and resumes its conversation once it is at rest: one at a time, never mid-turn.";
  $("#rla-body").textContent = n
    ? `${one ? "" : `${n} running agent session${n === 1 ? "" : "s"}${where}. `}${how}`
    : "No running agent session to relaunch.";
  if (skipped) $("#rla-body").textContent += ` ${skipped} selected ${skipped === 1 ? "is" : "are"} not running an agent: relaunch ${skipped === 1 ? "it" : "them"} in place instead.`;
  $("#rla-kicker").textContent = all ? "relaunch all" : "relaunch";
  $("#rla-ok").textContent = all ? "Relaunch all" : "Relaunch";
  $("#rla-ok").disabled = !n;
  $("#rla-update").checked = false;
  $("#rla-update-what").textContent = `update ${updated.map((a) => a.product).join(", ")} first: runs ${updated.map((a) => a.update).join(", ")} on this machine`;
  dialog.returnValue = "";
  dialog.showModal();
  const ok = await new Promise((resolve) => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "ok"), { once: true });
  });
  if (!ok) return;
  const update = $("#rla-update").checked;
  if (update) commands.toast(`Updating ${updated.map((a) => a.product).join(", ")}...`);
  const byMachine = new Map();
  for (const s of agents) {
    const m = s.machine || "";
    if (!byMachine.has(m)) byMachine.set(m, []);
    byMachine.get(m).push(s.id);
  }
  if (all) byMachine.set("", []);
  await Promise.all([...byMachine].map(async ([machine, list]) => {
    const on = machine ? `${machine}: ` : "";
    try {
      const done = await rawApi("POST", `${machine ? machines.prefix(machine) : ""}/api/sessions/relaunch-all`, { update, ids: list });
      commands.toast(`${on}${done.message}`, { tone: done.relaunched && (done.updates || []).every((u) => u.ok) ? "" : "bad", timeout: 9000 });
    } catch (err) {
      commands.toast(`${on}relaunch failed: ${err.message}`, { tone: "bad" });
    }
  }));
  refresh();
}

document.querySelectorAll("dialog").forEach((dialog) => {
  dialog.addEventListener("click", (event) => {
    if (event.target.closest("[data-close]")) dialog.close("cancel");
    if (event.target === dialog) dialog.close("cancel");
  });
  dialog.addEventListener("close", () => returnFocus());
});

function returnFocus() {
  if (document.querySelector("dialog[open]")) return;
  const drawer = review.isOpen() ? $("#review") : flywheel.isOpen() ? $("#flywheel") : commands.isOpen() ? $("#commands") : null;
  if (drawer) drawer.focus({ preventScroll: true });
  else focusTerminal();
}

const wsForm = $("#workspace-form");
const importer = window.FwHubImport({ $, el, api, refresh, rememberWorkspace, basename, workspaceById });
const onboarding = window.FwHubOnboarding({
  $, el, icon, api, refresh, rememberWorkspace, basename,
  prefs: settings,
  openWorkspaceDialog: () => openWorkspaceDialog(),
  toast: (...args) => commands.toast(...args),
  keyOf: (id) => settings.keyOf(id),
  rerender: () => renderMain(),
  focusTerminal: () => focusTerminal(),
});
settings.onChange((ids) => {
  if (ids.includes("keyboard.tour")) renderMain();
});
let wsEditing = null;
let checkSeq = 0;
const folders = window.FwHubFolders({
  $, el, icon, api, basename,
  rows: () => [...$("#repo-rows").children],
  machine: () => (wsEditing ? wsEditing.machine || null : $("#ws-machine").value || null),
  addFolders: (paths, origin) => addFolders(paths, origin),
});

function repoRow(value) {
  const folder = typeof value === "object" && value ? value : { path: value || "" };
  const input = el("input", {
    type: "text",
    value: folder.path || "",
    placeholder: "~/code/project",
    autocomplete: "off",
    spellcheck: false,
    "aria-label": "Folder path",
  });
  const label = el("input", {
    type: "text",
    className: "folder-label",
    value: folder.name || "",
    placeholder: "label",
    maxLength: 100,
    autocomplete: "off",
    spellcheck: false,
    "aria-label": "Folder label (optional; shown instead of the directory name)",
    title: "Label (optional): shown instead of the directory name",
  });
  const browse = iconButton("folder", "Browse folders on the hub's machine", () => folders.browse(row));
  browse.classList.add("browse");
  const verdict = icon("check");
  verdict.classList.add("verdict");
  const note = el("span", { className: "note" });
  const row = el(
    "li",
    { className: "repo-row", dataset: { state: "empty" } },
    el("span", { className: "input-wrap" }, input, verdict),
    browse,
    label,
    iconButton("x", "Remove folder", () => {
      row.remove();
      if (!$("#repo-rows").children.length) addRepoRow("");
      markDuplicates();
    }),
    note,
  );
  folders.attach(input);
  let timer = 0;
  row.check = () => checkRow(row);
  input.addEventListener("input", () => {
    clearTimeout(timer);
    row.dataset.state = input.value.trim() ? "checking" : "empty";
    setVerdict(row, true);
    row.result = null;
    row.pending = null;
    row.seq = ++checkSeq;
    note.textContent = "";
    timer = setTimeout(row.check, 280);
  });
  input.addEventListener("paste", (event) => {
    const text = (event.clipboardData || window.clipboardData).getData("text");
    const lines = text.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
    if (lines.length < 2) return;
    event.preventDefault();
    input.value = lines[0];
    input.dispatchEvent(new Event("input"));
    let after = row;
    for (const line of lines.slice(1)) {
      const next = repoRow(line);
      after.after(next);
      after = next;
      next.check();
    }
  });
  row.input = input;
  row.label = label;
  row.note = note;
  if (folder.path) {
    row.dataset.state = "checking";
    row.check();
  }
  return row;
}

function addRepoRow(value) {
  const row = repoRow(value);
  $("#repo-rows").append(row);
  return row;
}

function addFolders(paths, origin) {
  const rows = [...$("#repo-rows").children];
  let empty = origin && (!origin.input.value.trim() || paths.length === 1) ? origin : null;
  if (!origin) empty = rows.find((row) => !row.input.value.trim()) || null;
  const listed = new Set();
  for (const row of rows) {
    if (row === empty) continue;
    if (row.result && row.result.ok) listed.add(row.result.path);
    if (row.input.value.trim()) listed.add(folders.expand(row.input.value));
  }
  let after = origin || rows[rows.length - 1] || null;
  let skipped = 0;
  let last = null;
  for (const path of paths) {
    const full = folders.expand(path);
    if (listed.has(full)) {
      skipped += 1;
      continue;
    }
    listed.add(full);
    if (empty) {
      empty.input.value = path;
      empty.input.dispatchEvent(new Event("input"));
      after = empty;
      last = empty;
      empty = null;
      continue;
    }
    const row = repoRow(path);
    if (after) after.after(row);
    else $("#repo-rows").append(row);
    after = row;
    last = row;
  }
  if (last) last.input.focus();
  markDuplicates();
  if (skipped) {
    commands.toast(skipped === 1 ? "That folder is already in the list." : `${skipped} folders were already in the list.`);
  }
}

async function checkRow(row) {
  const raw = row.input.value.trim();
  if (!raw) {
    row.dataset.state = "empty";
    row.result = null;
    return null;
  }
  const seq = ++checkSeq;
  row.seq = seq;
  row.dataset.state = "checking";
  row.pendingRaw = raw;
  row.pending = api("GET", `/api/folders/check?path=${encodeURIComponent(raw)}`)
    .then((result) => {
      if (row.seq !== seq) return row.pending;
      const kept = wsEditing && wsEditing.folders.find((f) => f.path === raw);
      if (!result.ok && kept && kept.missing) {
        result = { ok: true, path: raw, git: false, missing: true };
      }
      row.result = { ...result, raw };
      row.dataset.state = result.ok ? "ok" : "bad";
      setVerdict(row, result.ok);
      row.note.textContent = result.ok ? okNote(result, raw) : result.error;
      markDuplicates();
      return result;
    })
    .catch((error) => {
      if (row.seq !== seq) return row.pending;
      row.result = { ok: false, error: error.message, raw };
      row.dataset.state = "bad";
      setVerdict(row, false);
      row.note.textContent = error.message;
      return row.result;
    });
  return row.pending;
}

function currentCheck(row) {
  const raw = row.input.value.trim();
  if (row.result && row.result.raw === raw) return row.result;
  if (row.pending && row.pendingRaw === raw) return row.pending;
  return row.check();
}

function okNote(result, raw) {
  if (result.missing) return "missing on disk (moved or deleted?); kept until you remove it";
  const where = result.path !== raw ? result.path : "";
  if (result.git !== false) return where;
  return where ? `${where} · plain folder (no git)` : "plain folder (no git)";
}

function setVerdict(row, ok) {
  row.querySelector(".verdict use").setAttribute("href", ok ? "#i-check" : "#i-x");
}

function markDuplicates() {
  const seen = new Map();
  [...$("#repo-rows").children].forEach((row, i) => {
    if (!row.result || !row.result.ok) return;
    const first = seen.get(row.result.path);
    if (first !== undefined) {
      row.note.textContent = `same folder as ${pad2(first + 1)}; listed once`;
    } else {
      seen.set(row.result.path, i);
      if (row.note.textContent.startsWith("same folder as")) {
        row.note.textContent = okNote(row.result, row.input.value.trim());
      }
    }
  });
  folders.renderSuggestions();
}

function openWorkspaceDialog(workspace) {
  wsEditing = workspace || null;
  wsForm.reset();
  $("#workspace-error").textContent = "";
  $("#dlg-workspace-title").textContent = workspace ? `Edit ${workspace.name}` : "New workspace";
  $("#workspace-kicker").textContent = workspace ? "edit workspace" : "workspace";
  $("#workspace-submit").textContent = workspace ? "Save" : "Create";
  wsForm.name.value = workspace ? workspace.name : "";
  $("#repo-rows").replaceChildren();
  const field = $("#ws-machine-field");
  field.hidden = !machines.any();
  const select = $("#ws-machine");
  const current = workspace ? workspace.machine || "" : (machineOfView() || "");
  select.replaceChildren(
    el("option", { value: "", textContent: `${machines.host() || "this machine"} (this hub)` }),
    ...machines.names().map((name) => el("option", { value: name, textContent: name })),
  );
  select.value = current;
  select.disabled = !!workspace;
  if (workspace) workspace.folders.forEach((f) => addRepoRow(f));
  else addRepoRow("");
  importer.reset(!workspace);
  $("#ws-import").hidden = !!workspace || !!select.value;
  folders.reset();
  $("#dlg-workspace").showModal();
  folders.loadSuggestions();
  wsForm.name.focus();
}

$("#add-repo").addEventListener("click", () => addRepoRow("").input.focus());
$("#browse-repo").addEventListener("click", () => {
  folders.browse([...$("#repo-rows").children].find((row) => !row.input.value.trim()) || null);
});
$("#ws-machine").addEventListener("change", () => {
  $("#ws-import").hidden = !!$("#ws-machine").value;
  folders.reset();
  folders.loadSuggestions();
  for (const row of $("#repo-rows").children) if (row.input.value.trim()) checkRow(row);
});

const machineOfView = () => (workspaceById(state.view) || {}).machine || null;

machines.setContext(() => {
  if ($("#dlg-workspace").open) return wsEditing ? wsEditing.machine || null : $("#ws-machine").value || null;
  if ($("#dlg-session").open) return (workspaceById($("#session-workspace").value) || {}).machine || null;
  return null;
});
wsForm.addEventListener("input", () => {
  $("#workspace-error").textContent = "";
});

wsForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  const error = $("#workspace-error");
  error.textContent = "";
  const name = wsForm.name.value.trim();
  if (!name) {
    error.textContent = "Give the workspace a name.";
    wsForm.name.focus();
    return;
  }
  const rows = [...$("#repo-rows").children].filter((row) => row.input.value.trim());
  if (!rows.length) {
    error.textContent = "Add at least one folder.";
    $("#repo-rows .repo-row input").focus();
    return;
  }
  const submit = $("#workspace-submit");
  submit.disabled = true;
  try {
    const results = await Promise.all(rows.map(currentCheck));
    const bad = rows.find((row, i) => !results[i] || !results[i].ok);
    if (bad) {
      error.textContent = "Fix the highlighted folder paths.";
      bad.input.focus();
      return;
    }
    const folders = results.map((r, i) => ({ path: r.path, name: rows[i].label.value.trim() }));
    const saved = wsEditing
      ? await api("PATCH", `/api/workspaces/${wsEditing.id}`, { name, folders })
      : await api("POST", "/api/workspaces", { name, folders });
    rememberWorkspace(saved.id);
    $("#dlg-workspace").close("ok");
    await refresh();
  } catch (e) {
    error.textContent = e.message;
  } finally {
    submit.disabled = false;
  }
});

const sessionForm = $("#session-form");

const kindsKey = () => ($("#dlg-session").open ? (workspaceById($("#session-workspace").value) || {}).machine : null) || "";
async function loadKinds() {
  const key = kindsKey();
  state.kindsBy = state.kindsBy || {};
  try {
    state.kindsBy[key] = (await api("GET", "/api/kinds")).kinds;
  } catch (_) {
    state.kindsBy[key] = state.kindsBy[key] || [{ kind: "shell", available: true, program: null }];
  }
  if (!key) state.kinds = state.kindsBy[key];
  return state.kindsBy[key];
}

function selectedKind() {
  const checked = sessionForm.querySelector('input[name="kind"]:checked');
  return checked ? checked.value : "shell";
}

const kindsHere = () => {
  const workspace = workspaceById($("#session-workspace").value);
  return (state.kindsBy && state.kindsBy[(workspace && workspace.machine) || ""]) || state.kinds || [{ kind: "shell", available: true, program: null }];
};

function renderKinds(kinds, preferred) {
  const usable = kinds.filter((k) => k.available).map((k) => k.kind);
  const pick = usable.includes(preferred) ? preferred : usable[0] || "shell";
  const cards = kinds.map((k) =>
    el(
      "label",
      { className: `kind-card ${k.kind}`, title: k.available ? (k.program || "") : `${k.kind} is not on the hub's PATH` },
      el("input", {
        type: "radio",
        name: "kind",
        value: k.kind,
        checked: k.kind === pick,
        disabled: !k.available,
        onchange: updateSessionPlaceholder,
      }),
      icon(glyphFor(k.kind)),
      el("span", { className: "kind-name", textContent: window.FwHubAgents.label(k.kind) }),
      k.available ? null : el("span", { className: "kind-missing", textContent: "not installed" }),
    ));
  $("#kind-picker").replaceChildren(...cards);
  if (launcher.kind() !== selectedKind()) launcher.setKind(selectedKind());
}
$("#kind-picker").addEventListener("change", () => launcher.setKind(selectedKind()));

const folderPop = $("#ns-folder-pop");
const folderButton = $("#ns-folder");

function placeFolderPop() {
  const rect = folderButton.closest(".ns-row").getBoundingClientRect();
  const view = window.visualViewport;
  const height = view ? view.height + view.offsetTop : window.innerHeight;
  const below = height - rect.bottom - 8;
  const above = rect.top - 8;
  const up = above > below && below < 320;
  folderPop.style.left = `${rect.left}px`;
  folderPop.style.width = `${rect.width}px`;
  folderPop.style.top = up ? "auto" : `${rect.bottom + 2}px`;
  folderPop.style.bottom = up ? `${window.innerHeight - rect.top + 2}px` : "auto";
  folderPop.style.maxHeight = `${Math.max(160, Math.min(420, up ? above : below))}px`;
}
folderPop.addEventListener("beforetoggle", (event) => {
  if (event.newState === "open") placeFolderPop();
});
folderPop.addEventListener("toggle", (event) => {
  if (event.newState !== "open") return;
  const checked = folderPop.querySelector('input[name="repo"]:checked');
  const filter = window.matchMedia("(pointer: coarse)").matches ? null : folderPop.querySelector(".repo-filter");
  if (checked) checked.scrollIntoView({ block: "nearest" });
  const target = filter || checked || $("#session-workspace");
  target.focus({ preventScroll: true });
});
window.addEventListener("resize", () => {
  if (folderPop.matches(":popover-open")) placeFolderPop();
});
if (window.visualViewport) window.visualViewport.addEventListener("resize", () => {
  if (folderPop.matches(":popover-open")) placeFolderPop();
});
folderPop.addEventListener("click", (event) => {
  if (!event.pointerType || !event.target.closest(".repo-choice:not(.missing)")) return;
  setTimeout(() => folderPop.hidePopover(), 0);
});

function showFolder(workspace, folder) {
  const label = folder ? folderLabel(folder) : "";
  const name = !workspace ? "" : !folder ? `${workspace.name}: no folder here` : label === workspace.name ? label : `${workspace.name} / ${label}`;
  $("#ns-folder-name").textContent = name;
  $("#ns-folder-path").textContent = folder ? window.FwHubFmt.pathTail(folder.path) : "";
  folderButton.title = folder ? folder.path : "";
}

function renderRepoPicker() {
  const workspace = workspaceById($("#session-workspace").value);
  const picker = $("#repo-picker");
  if (!workspace) {
    picker.replaceChildren();
    return;
  }
  const attached = sessionById(state.attached);
  const paths = workspace.folders.map((f) => f.path);
  const chosen = [
    attached && attached.workspace_id === workspace.id ? (attached.worktree ? attached.worktree.repo : attached.cwd) : null,
    state.repoChoice[workspace.id],
  ].find((path) => path && paths.includes(path)) || paths[0];
  const usable = workspace.folders.filter((f) => !f.missing).map((f) => f.path);
  const pick = usable.includes(chosen) ? chosen : usable[0];
  const choices = workspace.folders.map((folder) => {
    const tag = folder.missing ? "missing" : folder.git ? null : "no git";
    const choice = el(
      "label",
      { className: `repo-choice${folder.missing ? " missing" : ""}`, title: folder.path },
      el("input", {
        type: "radio",
        name: "repo",
        value: folder.path,
        checked: folder.path === pick,
        disabled: !!folder.missing,
      }),
      el("b", {}, folderLabel(folder), tag ? el("span", { className: "folder-tag", textContent: tag }) : null),
      el("small", { className: "path-tail", textContent: window.FwHubFmt.pathTail(folder.path) }),
    );
    choice.dataset.match = `${folderLabel(folder)} ${folder.path}`.toLowerCase();
    return choice;
  });
  const list = el("div", { className: "repo-list" }, choices);
  const filter = workspace.folders.length > 5
    ? el("input", {
      type: "search",
      className: "repo-filter",
      placeholder: `filter ${workspace.folders.length} folders`,
      autocomplete: "off",
      spellcheck: false,
      "aria-label": "Filter folders",
      ...window.FwHubModels.NOT_FOR_PASSWORD_MANAGERS,
      oninput: (event) => {
        const q = event.target.value.trim().toLowerCase();
        let first = null;
        for (const choice of choices) {
          const shown = !q || choice.dataset.match.includes(q);
          choice.hidden = !shown;
          const radio = choice.querySelector("input");
          if (shown && !radio.disabled && !first) first = radio;
        }
        const checked = choices.find((c) => c.querySelector("input").checked);
        if (first && (!checked || checked.hidden)) first.checked = true;
      },
      onkeydown: (event) => {
        if (event.key === "Escape" && event.target.value) {
          event.preventDefault();
          event.stopPropagation();
          event.target.value = "";
          event.target.dispatchEvent(new Event("input"));
        }
      },
    })
    : null;
  list.classList.toggle("long", !!filter);
  picker.replaceChildren(...(filter ? [filter] : []), list);
  pickedFolderChanged();
}

function pickedFolderChanged() {
  const workspace = workspaceById($("#session-workspace").value);
  const checked = sessionForm.querySelector('input[name="repo"]:checked');
  const folder = workspace && checked ? workspace.folders.find((f) => f.path === checked.value) : null;
  showFolder(workspace, folder);
  worktrees.setFolder(folder || null);
  launcher.setFolder(folder ? folder.path : null);
  updateSessionPlaceholder();
}

function defaultSessionName(workspaceId, kind) {
  const workspace = workspaceById(workspaceId);
  const found = kindsHere().find((k) => k.kind === kind);
  const shown = (window.FwHubAgents.of(kind) || {}).sessionName;
  const program = shown || (found && found.program ? basename(found.program) : kind);
  const machine = (workspace && workspace.machine) || "";
  const sessions = state.sessions.filter((s) => (s.machine || "") === machine);
  let n = sessions.filter((s) => s.workspace_id === workspaceId && s.name.startsWith(`${program} `)).length + 1;
  while (sessions.some((s) => s.name === `${program} ${n}`)) n++;
  return `${program} ${n}`;
}

function updateSessionPlaceholder() {
  const kind = selectedKind();
  const workspaceId = $("#session-workspace").value;
  $("#session-name").placeholder = worktrees.taskName() || defaultSessionName(workspaceId, kind);
}

function showSessionDialog() {
  const dialog = $("#dlg-session");
  dialog.returnValue = "";
  dialog.showModal();
  launcher.focus();
}

async function openSessionDialog(workspaceId, place) {
  if (!state.workspaces.length) {
    openWorkspaceDialog();
    return;
  }
  const target = workspaceById(workspaceId) ||
    workspaceById(sessionById(state.attached)?.workspace_id) ||
    workspaceById(state.currentWorkspace) ||
    state.workspaces[0];
  const draft = $("#dlg-session").returnValue === "" ? launcher.draft() : null;
  sessionForm.reset();
  worktrees.reset();
  $("#session-error").textContent = "";
  $("#session-workspace").replaceChildren(
    ...state.workspaces.map((w) => el("option", {
      value: w.id,
      textContent: w.machine ? `${w.name} (${w.machine})` : w.name,
      selected: w.id === target.id,
    })),
  );
  launcher.reset(target.id);
  const lastKind = draft ? draft.kind : store.get("kind", "shell");
  renderKinds(kindsHere(), lastKind);
  launcher.setKind(selectedKind());
  if (draft) launcher.setPrompt(draft.prompt);
  renderRepoPicker();
  $("#session-place").value = place || "pane";
  placePickChanged();
  showSessionDialog();
  await reloadKinds(state.kinds ? null : lastKind);
}

async function reloadKinds(preferred) {
  const before = JSON.stringify(kindsHere());
  const kinds = await loadKinds();
  if (!$("#dlg-session").open || (JSON.stringify(kinds) === before && $("#kind-picker input"))) return;
  const focused = $("#kind-picker").contains(document.activeElement);
  renderKinds(kinds, preferred || selectedKind());
  updateSessionPlaceholder();
  if (focused || !sessionForm.contains(document.activeElement)) launcher.focus();
}

function placePickChanged() {
  const usable = !phone() && !!state.view && $("#session-workspace").value === state.view &&
    !!activeTab() && !!focusedPane();
  $("#place-pick").hidden = !usable;
}
$("#session-workspace").addEventListener("change", () => {
  const keep = selectedKind();
  launcher.setWorkspace($("#session-workspace").value);
  renderRepoPicker();
  placePickChanged();
  renderKinds(kindsHere(), keep);
  reloadKinds(keep);
});
$("#dlg-session").addEventListener("click", (event) => {
  if (event.target === event.currentTarget && launcher.hasPrompt()) event.stopImmediatePropagation();
}, true);
$("#session-submit kbd").textContent = IS_MAC ? "\u2318 Enter" : "Ctrl Enter";
$("#repo-picker").addEventListener("change", pickedFolderChanged);
$("#repo-picker").addEventListener("input", (event) => {
  if (event.target.matches(".repo-filter")) pickedFolderChanged();
});
$("#wt-pick").addEventListener("input", updateSessionPlaceholder);
sessionForm.addEventListener("keydown", (event) => {
  if (event.key !== "Enter" || event.isComposing || event.target.closest("#tpl-save")) return;
  if (!(event.ctrlKey || event.metaKey)) {
    if (event.target.matches("button, select, textarea")) return;
    if (folderPop.contains(event.target)) {
      event.preventDefault();
      folderPop.hidePopover();
      return;
    }
  }
  event.preventDefault();
  sessionForm.requestSubmit();
});

sessionForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  if (worktrees.blocked()) return;
  const workspaceId = $("#session-workspace").value;
  const repoInput = sessionForm.querySelector('input[name="repo"]:checked');
  const kind = selectedKind();
  const name = $("#session-name").value.trim();
  const submit = $("#session-submit");
  submit.disabled = true;
  $("#session-error").textContent = "";
  try {
    const body = { workspace_id: workspaceId, kind, ...launcher.request() };
    if (repoInput) body.repo = repoInput.value;
    const worktree = worktrees.request();
    if (worktree) body.worktree = worktree;
    if (name) body.name = name;
    if (repoInput) {
      state.repoChoice[workspaceId] = repoInput.value;
      store.set("repo-choice", state.repoChoice);
    }
    store.set("kind", kind);
    launcher.remember();
    const pick = $("#place-pick").hidden ? "pane" : $("#session-place").value;
    const place = pick === "tab" ? { newTab: true } : pick === "right" || pick === "down" ? { split: pick } : {};
    $("#dlg-session").close("ok");
    await createSession(body, place);
  } catch (error) {
    if (!$("#dlg-session").open) showSessionDialog();
    $("#session-error").textContent = error.message;
  } finally {
    submit.disabled = worktrees.blocked();
  }
});
