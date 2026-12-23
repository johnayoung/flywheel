"use strict";

window.FwHubLauncher = function (ctx) {
  const { $, el, api, state, toast } = ctx;
  const Agents = window.FwHubAgents;

  const agentRows = $("#ns-agent");
  const permissionsRow = $("#ns-permissions");
  const resumeSelect = $("#agent-resume");
  const accountBox = $("#ao-account");
  const accountSelect = $("#agent-account");
  const promptInput = $("#agent-prompt");
  const Models = window.FwHubModels;
  const modelSelect = $("#agent-model");
  const modelNote = $("#agent-model-note");
  const warn = $("#agent-warn");
  const tplPick = $("#tpl-pick");
  const tplSelect = $("#tpl-select");
  const tplSave = $("#tpl-save");
  const tplName = $("#tpl-name");
  const tplError = $("#tpl-error");
  const tplNote = $("#tpl-note");
  const tplDelete = $("#tpl-delete");
  const tplSaveGo = $("#tpl-save-go");

  const optionFields = Agents.list.flatMap((agent) => agent.options.map((option) => {
    const select = el("select", { id: option.id }, option.choices.map(([value, label]) => el("option", { value, textContent: label })));
    const named = !option.row && agent.options.filter((o) => !o.row).length > 1;
    const field = el("label", { className: `ns-option${named ? " named" : ""}`, hidden: true }, el("span", { textContent: option.label }), select);
    select.addEventListener("change", () => {
      if (option.row) noteEffort("");
      updateWarning();
    });
    return { kind: agent.kind, key: option.key, row: option.row, choices: option.choices, field, select };
  }));
  $("#agent-options").append(...optionFields.filter((o) => !o.row).map((o) => o.field));
  $("#agent-efforts").append(...optionFields.filter((o) => o.row).map((o) => o.field));
  const chosen = () => Object.fromEntries(optionFields.filter((o) => o.kind === kind).map((o) => [o.key, o.select.value]));

  let kind = "shell";
  let workspaceId = null;
  let folder = null;

  const { tokens, dollars } = window.FwHubFmt;

  function costText(cost) {
    if (!cost) return "";
    if (cost.priced) return dollars(cost.cost_usd, cost.cost_estimated);
    return cost.cost_usd ? `${dollars(cost.cost_usd, cost.cost_estimated)}+` : `${tokens(cost.total_tokens)} tok`;
  }

  function costTitle(label, cost) {
    if (!cost) return "";
    const t = cost.tokens || {};
    const lines = [
      `${label}: ${tokens(cost.total_tokens)} tokens${cost.priced || cost.cost_usd ? `, ${dollars(cost.cost_usd, cost.cost_estimated)}` : ""}`,
      `  input ${tokens(t.input)} · output ${tokens(t.output)} · cache read ${tokens(t.cache_read)} · cache write ${tokens((t.cache_write_5m || 0) + (t.cache_write_1h || 0))}`,
    ];
    if (cost.cost_estimated) lines.push("  ~ is an estimate: this agent reports no cost, so its tokens are priced at list rates");
    if (!cost.priced) lines.push(`  no price known for ${(cost.unpriced_models || []).join(", ")} (tokens only)`);
    return lines.join("\n");
  }

  function usageTitle(usage) {
    if (!usage) return "";
    const lines = [costTitle(`${usage.turns} API call${usage.turns === 1 ? "" : "s"}`, usage)];
    lines.push("  at API list prices (a subscription plan bills differently)");
    if (usage.today && usage.today.total_tokens !== usage.total_tokens) lines.push(costTitle("today", usage.today));
    for (const m of usage.models || []) {
      lines.push(`${m.label}: ${tokens(totalOf(m.tokens))} tok${m.cost_usd == null ? " (no price)" : `, ${dollars(m.cost_usd, usage.cost_estimated)}`}`);
    }
    if (usage.last_turn) {
      const last = usage.last_turn;
      lines.push(`last call: ${last.model}, ${tokens(totalOf(last.tokens))} tok${last.cost_usd == null ? "" : `, ${dollars(last.cost_usd, usage.cost_estimated)}`}`);
    }
    return lines.join("\n");
  }

  const totalOf = (t) => (t ? (t.input || 0) + (t.output || 0) + (t.cache_read || 0) + (t.cache_write_5m || 0) + (t.cache_write_1h || 0) : 0);

  const shortModel = (id) => String(id || "").replace(/^claude-/, "").replace(/-\d{8}$/, "");

  function renderHeader(session) {
    const meter = $("#meter-usage");
    const usage = session && session.usage;
    meter.hidden = !usage;
    if (!usagePop.hidden) drawUsagePop(session);
    if (!usage) return;
    const models = [...new Set((usage.models || []).map((m) => m.model).filter(Boolean))];
    const primary = (usage.last_turn && usage.last_turn.model) || models[0];
    const model = primary ? `${shortModel(primary)}${models.length > 1 ? ` +${models.length - 1}` : ""}` : "";
    meter.replaceChildren(
      el("span", { className: "usage-tok", textContent: `${tokens(usage.total_tokens)} tok · ` }),
      el("span", { textContent: costText(usage) }),
      model ? el("span", { className: "usage-model", textContent: ` · ${model}` }) : "",
    );
    meter.title = usageTitle(usage);
    meter.setAttribute("aria-label", `usage: ${meter.textContent}. Show the breakdown`);
  }

  const usagePop = el("div", { className: "why-pop usage-pop", id: "usage-pop", role: "dialog", "aria-label": "Usage" });
  usagePop.hidden = true;
  document.body.append(usagePop);
  const usageMeter = $("#meter-usage");
  usageMeter.setAttribute("aria-haspopup", "dialog");
  usageMeter.setAttribute("aria-controls", "usage-pop");
  usageMeter.setAttribute("aria-expanded", "false");

  function drawUsagePop(session) {
    if (!session || !session.usage) {
      closeUsagePop();
      return;
    }
    usagePop.replaceChildren(
      el("div", { className: "why-head" },
        el("span", { className: "why-title", textContent: `usage · ${session.name}` }),
        el("button", { type: "button", className: "why-close", "aria-label": "Close", onclick: closeUsagePop }, "×")),
      el("div", { className: "usage-lines", textContent: usageTitle(session.usage) }),
    );
    window.FwHubFmt.placeUnder(usagePop, usageMeter, 460);
  }

  function closeUsagePop() {
    if (usagePop.hidden) return;
    usagePop.hidden = true;
    usageMeter.setAttribute("aria-expanded", "false");
  }

  usageMeter.addEventListener("click", (event) => {
    event.stopPropagation();
    if (!usagePop.hidden) {
      closeUsagePop();
      return;
    }
    const session = ctx.sessionById(state.attached);
    if (!session || !session.usage) return;
    usagePop.hidden = false;
    usageMeter.setAttribute("aria-expanded", "true");
    drawUsagePop(session);
  });
  document.addEventListener("pointerdown", (event) => {
    if (!usagePop.hidden && !usagePop.contains(event.target) && !usageMeter.contains(event.target)) closeUsagePop();
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !usagePop.hidden) {
      closeUsagePop();
      usageMeter.focus();
    }
  });
  window.addEventListener("resize", () => {
    if (!usagePop.hidden) window.FwHubFmt.placeUnder(usagePop, usageMeter, 460);
  });

  function rowChip(session) {
    const usage = session.usage;
    if (!usage) return null;
    return el("span", {
      className: `session-cost${usage.priced ? "" : " partial"}`,
      textContent: costText(usage),
      title: usageTitle(usage),
    });
  }

  let rollups = null;
  let rollupTimer = null;
  let rollupBusy = false;

  async function loadRollups() {
    if (rollupBusy) return;
    rollupBusy = true;
    try {
      const [local, remote] = await Promise.all([
        api("GET", "/api/usage"),
        ctx.remoteUsage ? ctx.remoteUsage() : [],
      ]);
      rollups = { ...local, workspaces: [...(local.workspaces || []), ...remote] };
      renderSpend();
      ctx.onRollups();
    } catch (_) {
    } finally {
      rollupBusy = false;
    }
  }

  function rollupsSoon() {
    clearTimeout(rollupTimer);
    rollupTimer = setTimeout(loadRollups, 800);
  }

  function renderSpend() {
    const strip = $("#spend");
    const hub = rollups;
    const any = hub && hub.total && hub.total.total_tokens > 0;
    strip.hidden = !any;
    if (!any) return;
    const here = ctx.localLabel ? ctx.localLabel() : "";
    strip.replaceChildren(
      here ? el("span", { className: "spend-k spend-here", textContent: here }) : "",
      el("span", { className: "spend-k", textContent: "today" }),
      el("b", { textContent: costText(hub.today) }),
      el("span", { className: "spend-k", textContent: "week" }),
      el("b", { textContent: costText(hub.week) }),
    );
    strip.title = [
      here ? `${here} only: other machines' spend is on their workspaces` : "",
      costTitle(`today (${hub.day})`, hub.today),
      costTitle(`this week (since ${hub.week_start})`, hub.week),
      costTitle("all time", hub.total),
      `prices: ${hub.price_source}`,
    ].filter(Boolean).join("\n");
  }

  function workspaceChip(id) {
    const w = rollups && (rollups.workspaces || []).find((x) => x.workspace_id === id);
    if (!w || !w.total || !w.total.total_tokens) return null;
    return el("span", {
      className: "ws-cost",
      textContent: w.today.total_tokens ? costText(w.today) : "",
      title: [costTitle("today", w.today), costTitle("this week", w.week), costTitle("all time", w.total)].join("\n"),
    });
  }

  const model = Models.picker(el, modelSelect, {
    other: $("#agent-model-other"),
    onPick: () => {
      noteEffort("");
      offerEfforts();
    },
  });
  let modelsKey = null;
  let modelsEntry = null;
  let droppedEffort = "";

  function drawModelNote() {
    const unlisted = modelsEntry && !modelsEntry.models.length && !accountsLoading;
    const list = unlisted ? `${Agents.label(kind)}'s model list could not be loaded; Other... takes any model id.` : "";
    modelNote.textContent = [list, droppedEffort].filter(Boolean).join(" ");
    modelNote.title = unlisted ? modelsEntry.error || "" : "";
    modelNote.hidden = !modelNote.textContent;
  }
  function noteEffort(text) {
    droppedEffort = text;
    drawModelNote();
  }

  function offerEfforts() {
    const effort = optionFields.find((o) => o.kind === kind && o.row);
    if (!effort) return;
    const of = kind;
    const id = model.value() || ctx.hubDefault(`agents.${kind}.model`) || "";
    const untouched = filled.has(of) && same(picksOf(of), filled.get(of));
    Models.offerEfforts(el, effort.select, effort.choices, [Models.effortsOf(modelsEntry, id)], (was) => {
      if (untouched) filled.set(of, picksOf(of));
      if (of === kind) noteEffort(`${id} has no ${was} effort: CLI default instead.`);
      mark();
    });
  }

  function showModels(entry) {
    modelsEntry = entry;
    model.show(entry);
    drawModelNote();
    offerEfforts();
  }

  function loadModels() {
    const workspace = ctx.workspaceById(workspaceId);
    const account = accountsLoading ? window.FwHubAccounts.remembered(workspaceId, kind) : chosenAccount();
    const from = { base: ctx.machinePrefix(workspace && workspace.machine), kind, account };
    const key = Agents.is(kind) && workspace ? Models.key(from) : "";
    if (key === modelsKey) {
      drawModelNote();
      return;
    }
    modelsKey = key;
    showModels(key ? Models.peek(from) : null);
    if (!key) return;
    Models.load(api, from, (entry) => {
      if (modelsKey !== key) return false;
      showModels(entry);
      return true;
    });
  }

  const optionsOf = (of) => optionFields.filter((o) => o.kind === of);
  const typedModels = new Map();
  const filled = new Map();
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

  const picksOf = (of) => ({
    model: of === kind ? model.value() : typedModels.get(of) || "",
    options: Object.fromEntries(optionsOf(of).map((o) => [o.key, o.select.value])),
  });
  function setPicks(of, { model: wanted, options }) {
    if (of === kind) model.set(wanted);
    else typedModels.set(of, wanted);
    for (const o of optionsOf(of)) {
      if (o.row) Models.offerEfforts(el, o.select, o.choices, []);
      const want = options[o.key] || "";
      o.select.value = [...o.select.options].some((x) => x.value === want) ? want : "";
    }
  }

  const permissionsOf = ({ effort: _effort, ...permissions }) => permissions;

  function defaultsOf(of) {
    const { model, ...options } = ctx.agentDefaults(of);
    return { model, options };
  }
  const lastKey = (of) => `launch.${of}.${workspaceId}`;
  function lastPicks(of) {
    const defaults = defaultsOf(of);
    const last = ctx.store.get(lastKey(of), null);
    return last && last.picks && same(last.defaults, defaults) ? last.picks : defaults;
  }
  function fill(of) {
    setPicks(of, lastPicks(of));
    filled.set(of, picksOf(of));
  }

  function remember() {
    if (!Agents.is(kind) || tplSelect.value) return;
    const defaults = defaultsOf(kind);
    const picks = picksOf(kind);
    if (Agents.of(kind).warning(picks.options)) picks.options = { ...defaults.options, effort: picks.options.effort };
    ctx.store.set(lastKey(kind), { defaults, picks });
  }

  function mark() {
    const agent = Agents.of(kind);
    const now = agent ? picksOf(kind) : null;
    const defaults = agent ? defaultsOf(kind) : null;
    const set = (id, on) => $(id).classList.toggle("set", !!on);
    set("#ns-model", agent && now.model !== defaults.model);
    set("#ns-effort", agent && now.options.effort);
    set("#ns-permissions", agent && !same(permissionsOf(now.options), defaults.options));
    set("#ns-login", agent && chosenAccount());
    set("#ns-resume", agent && resumeSelect.value);
    set("#ns-name", $("#session-name").value.trim() || (!$("#place-pick").hidden && $("#session-place").value !== "pane"));
  }
  $("#session-form").addEventListener("input", mark);
  $("#session-form").addEventListener("change", mark);

  const ASK = "What should it do?";
  let heldPrompt = null;
  const promptText = () => (heldPrompt === null ? promptInput.value : heldPrompt);
  function setPrompt(text) {
    if (heldPrompt === null) promptInput.value = text;
    else heldPrompt = text;
  }
  function syncPrompt() {
    const why = !Agents.is(kind) ? "A shell takes no prompt: type in it once it opens."
      : resumeSelect.value ? "Resumed: it picks up where it left off; send a prompt once it is up"
        : "";
    const text = promptText();
    heldPrompt = why ? text : null;
    promptInput.value = why ? "" : text;
    promptInput.disabled = !!why;
    promptInput.placeholder = why || ASK;
  }

  function setKind(next) {
    if (Agents.is(kind)) typedModels.set(kind, model.value());
    kind = next;
    noteEffort("");
    const agent = Agents.of(kind);
    agentRows.classList.toggle("none", !agent);
    const program = ctx.programOf(kind);
    $("#ns-shell").hidden = !!agent;
    $("#ns-shell").textContent = `A shell has no model, permissions, login or conversation to pick.${program ? ` It opens ${program}.` : ""}`;
    for (const o of optionFields) o.field.hidden = o.kind !== kind;
    const effortNote = (agent && agent.effortNote) || "";
    $("#ns-effort-fixed").textContent = effortNote;
    $("#ns-effort-fixed").hidden = !effortNote;
    $("#agent-efforts").hidden = !!effortNote;
    $("#tpl-save-toggle").hidden = !agent;
    if (!agent) showTemplateSave(false);
    const fromHub = agent ? ctx.hubDefault(`agents.${kind}.model`) : null;
    model.setDefault(fromHub !== null ? `hub default: ${fromHub}` : "CLI default");
    modelSelect.title = agent && program ? `Runs ${program}` : "";
    if (agent && !filled.has(kind)) fill(kind);
    else model.set(typedModels.get(kind));
    updateWarning();
    loadConversations();
    loadAccounts();
  }

  const accountNote = $("#agent-account-note");
  const loginFixed = $("#ns-login-fixed");
  let accountsOf = null;
  let accountsLoading = false;
  let accountsSeq = 0;
  async function loadAccounts() {
    const seq = ++accountsSeq;
    accountsOf = null;
    window.FwHubAccounts.fill(accountSelect, el, [], "");
    accountBox.hidden = true;
    accountsLoading = Agents.is(kind) && !!workspaceId;
    accountChanged();
    await null;
    if (seq !== accountsSeq || !accountsLoading) return;
    const agents = await window.FwHubAccounts.agents(api, "", kind);
    if (seq !== accountsSeq) return;
    accountsLoading = false;
    accountsOf = agents.find((a) => a.kind === kind) || null;
    if (accountsOf && accountsOf.accounts.length) {
      window.FwHubAccounts.fill(accountSelect, el, accountsOf.accounts, window.FwHubAccounts.remembered(workspaceId, kind));
      accountBox.hidden = false;
    }
    accountChanged();
  }
  function chosenAccount() {
    if (!accountBox.hidden) return accountSelect.value;
    return accountsLoading && kind !== "claude" ? window.FwHubAccounts.remembered(workspaceId, kind) : "";
  }
  const quotaRow = $("#ns-quota");
  const quotaLine = $("#ns-quota-text");
  function drawQuota() {
    const name = chosenAccount();
    const login = !accountsOf ? null : name ? accountsOf.accounts.find((a) => a.name === name) : accountsOf;
    const quota = login ? window.FwHubAccounts.quotaLeft(login.quota || [], accountsOf.quota_refuse_pct) : null;
    quotaRow.classList.toggle("full", !!quota && quota.full);
    quotaLine.title = quota ? quota.title : "";
    if (!quota) quotaLine.textContent = accountsLoading || !accountsOf ? "" : "no reading yet";
    else if (quota.full) quotaLine.replaceChildren(el("b", { textContent: quota.text }), quota.note);
    else quotaLine.textContent = quota.text;
  }
  function accountChanged() {
    const expected = chosenAccount();
    const only = !!accountsOf && !accountsOf.supported;
    loginFixed.hidden = !accountBox.hidden;
    loginFixed.textContent = only ? "CLI login, the only one it can use" : expected && accountBox.hidden ? `${expected}, checking its sign-in` : "CLI login";
    loginFixed.title = !accountsOf ? "" : only ? accountsOf.note : "Add another in Settings > Agents";
    accountNote.textContent = accountsOf && accountSelect.value ? accountsOf.note : "";
    accountNote.hidden = !accountNote.textContent;
    drawQuota();
    renderConversations();
    loadModels();
    mark();
  }
  accountSelect.addEventListener("change", () => {
    window.FwHubAccounts.remember(workspaceId, accountSelect.value, kind);
    accountChanged();
  });

  let conversations = [];
  let conversationsSeq = 0;
  async function loadConversations() {
    const seq = ++conversationsSeq;
    conversations = [];
    const agent = Agents.of(kind);
    const fresh = el("option", { value: "", textContent: "New conversation" });
    resumeSelect.replaceChildren(fresh);
    resumeSelect.disabled = true;
    syncPrompt();
    mark();
    await null;
    if (seq !== conversationsSeq || !agent || !workspaceId) return;
    const query = new URLSearchParams({ kind, limit: "30" });
    if (folder) query.set("folder", folder);
    let list = [];
    try {
      list = (await api("GET", `/api/workspaces/${workspaceId}/conversations?${query}`)).conversations || [];
    } catch (error) {
      if (seq === conversationsSeq) fresh.textContent = `New conversation (could not list past ones: ${error.message})`;
      return;
    }
    if (seq !== conversationsSeq) return;
    conversations = list;
    fresh.textContent = list.length ? "New conversation" : "New conversation (none to resume here)";
    renderConversations();
  }

  function renderConversations() {
    const fresh = resumeSelect.options[0];
    if (!fresh) return;
    const was = resumeSelect.value;
    const held = (c) => !!accountsOf && !!accountsOf.binds_conversations && (c.account || "") !== accountSelect.value;
    const open = (c) => {
      if (c.open_in) return ` (open in ${c.open_in.name})`;
      return held(c) ? ` (held under ${c.account ? `@${c.account}` : "the CLI login"})` : "";
    };
    const about = (c) => c.title || c.prompt || c.id;
    const options = conversations.map((c) => el("option", {
      value: c.id,
      textContent: `${ctx.age(c.modified)} ago · ${about(c)}${open(c)}`,
      title: [c.title, c.prompt, c.id, held(c) ? "Another login may not be able to read its history: pick its own login, or hand its session over to a new one" : ""].filter(Boolean).join("\n"),
      disabled: !!c.open_in || held(c),
    }));
    const latest = conversations[0];
    if (latest && !latest.open_in && !held(latest)) {
      options.unshift(el("option", { value: "latest", textContent: `Continue the latest: ${about(latest)}` }));
    }
    resumeSelect.replaceChildren(fresh, ...options);
    resumeSelect.disabled = !conversations.length;
    resumeSelect.value = options.some((o) => o.value === was && !o.disabled) ? was : "";
    syncPrompt();
  }
  resumeSelect.addEventListener("change", syncPrompt);

  function setFolder(path) {
    if (path === folder) return;
    folder = path || null;
    loadConversations();
  }

  function updateWarning() {
    const agent = Agents.of(kind);
    const text = agent ? agent.warning(chosen()) : "";
    if (warn.textContent !== text) warn.textContent = text;
    warn.hidden = !text;
    permissionsRow.classList.toggle("risk", !!text);
    mark();
  }

  function request() {
    const agent = Agents.of(kind);
    if (!agent) return {};
    const body = {};
    const prompt = promptText();
    if (resumeSelect.value) body.resume = resumeSelect.value;
    else if (prompt.trim()) body.prompt = prompt;
    if (model.value()) body.model = model.value();
    for (const [key, value] of Object.entries(chosen())) if (value) body[key] = value;
    const account = chosenAccount();
    if (account) body.account = account;
    return body;
  }

  function reset(id) {
    workspaceId = id;
    folder = null;
    appliedPrompt = "";
    heldPrompt = null;
    typedModels.clear();
    filled.clear();
    kind = "shell";
    modelsKey = null;
    model.set("");
    for (const o of optionFields) o.select.value = "";
    promptInput.value = "";
    clearTemplate();
  }

  function draft() {
    const text = promptText();
    return text.trim() && text !== appliedPrompt ? { kind, prompt: text } : null;
  }

  function setWorkspace(id) {
    const untouched = [...filled.keys()].filter((of) => same(picksOf(of), filled.get(of)));
    workspaceId = id;
    folder = null;
    noteEffort("");
    untouched.forEach(fill);
    modelsKey = null;
    clearTemplate();
    updateWarning();
    loadConversations();
    loadAccounts();
  }

  function clearTemplate() {
    showTemplateSave(false);
    tplName.value = "";
    tplError.textContent = "";
    note("");
    renderTemplates();
  }

  function focus() {
    const typing = !promptInput.disabled && !window.matchMedia("(pointer: coarse)").matches;
    const target = typing ? promptInput : $('#kind-picker input:checked');
    if (target) target.focus();
  }

  function note(text) {
    tplNote.textContent = text;
  }

  function armed(button, armedText) {
    if (button.dataset.armed === "1") {
      disarm(button);
      return true;
    }
    button.dataset.label = button.dataset.label || button.textContent;
    button.dataset.armed = "1";
    button.textContent = armedText;
    button.classList.add("armed");
    clearTimeout(button._disarm);
    button._disarm = setTimeout(() => disarm(button), 5000);
    return false;
  }

  function disarm(button) {
    clearTimeout(button._disarm);
    if (button.dataset.armed !== "1") return;
    button.dataset.armed = "";
    button.textContent = button.dataset.label;
    button.classList.remove("armed");
  }

  const templatesOf = (id) => (ctx.workspaceById(id)?.templates || []);

  function renderTemplates(selected) {
    const list = templatesOf(workspaceId);
    tplPick.hidden = !list.length;
    tplSelect.replaceChildren(
      el("option", { value: "", textContent: "no template" }),
      ...list.map((t) => el("option", {
        value: t.name,
        textContent: `${t.name} · ${t.kind}${t.model ? ` ${t.model}` : ""}${t.worktree ? " · worktree" : ""}`,
        selected: t.name === selected,
      })),
    );
    disarm(tplDelete);
    tplDelete.hidden = !tplSelect.value;
  }

  let appliedPrompt = "";
  function apply(name) {
    const template = templatesOf(workspaceId).find((t) => t.name === name);
    disarm(tplDelete);
    tplDelete.hidden = !template;
    note("");
    tplError.textContent = "";
    if (!template) return;
    if (!ctx.selectKind(template.kind)) {
      tplError.textContent = `${template.name} runs ${Agents.label(template.kind)}, which is not installed here.`;
      tplSelect.value = "";
      tplDelete.hidden = true;
      return;
    }
    setKind(template.kind);
    if (template.prompt || promptText() === appliedPrompt) setPrompt(template.prompt || "");
    appliedPrompt = template.prompt || "";
    setPicks(kind, { model: template.model || "", options: template });
    if (template.worktree && !ctx.worktrees.use(true, taskFrom(template.name))) {
      tplError.textContent = "This template runs in a worktree; pick a git folder.";
    } else {
      if (!template.worktree) ctx.worktrees.use(false);
    }
    const gone = optionFields.filter((o) => o.kind === kind && template[o.key] && o.select.value !== template[o.key]);
    noteEffort("");
    offerEfforts();
    if (gone.length) {
      note(`${gone.map((o) => `${o.key} ${template[o.key]}`).join(" and ")} is no longer offered for ${kind}: CLI default instead. Save the template again to keep that.`);
    }
    updateWarning();
  }
  tplSelect.addEventListener("change", () => apply(tplSelect.value));

  function taskFrom(name) {
    const slug = name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40).replace(/-+$/, "");
    const suffix = Math.random().toString(16).slice(2, 6).padEnd(4, "0");
    return `${slug || "agent"}-${suffix}`;
  }

  async function saveTemplate() {
    const name = tplName.value.trim();
    tplError.textContent = "";
    if (!name) {
      tplName.focus();
      tplError.textContent = "Name the template.";
      return;
    }
    const kindNow = ctx.selectedKind();
    if (!Agents.is(kindNow)) {
      tplError.textContent = `A template starts an agent: pick ${Agents.names("label", "or")}.`;
      return;
    }
    const exists = templatesOf(workspaceId).some((t) => t.name === name);
    if (exists && !armed(tplSaveGo, `Replace ${name}`)) {
      note(`A template named ${name} exists. Click Replace to overwrite every option it has with this form's.`);
      return;
    }
    const body = { name, kind: kindNow, worktree: $("#wt-on").checked, replace: exists, ...request() };
    try {
      await api("POST", `/api/workspaces/${workspaceId}/templates`, body);
      await ctx.refresh();
      renderTemplates(name);
      showTemplateSave(false);
      note(`${exists ? "Replaced" : "Saved"} template ${name}.`);
    } catch (error) {
      tplError.textContent = error.message;
    }
  }

  async function deleteTemplate() {
    const name = tplSelect.value;
    if (!name) return;
    if (!armed(tplDelete, "delete?")) {
      note(`Click delete again to delete template ${name}.`);
      return;
    }
    try {
      await api("DELETE", `/api/workspaces/${workspaceId}/templates/${encodeURIComponent(name)}`);
      await ctx.refresh();
      renderTemplates();
      note(`Deleted template ${name}.`);
    } catch (error) {
      tplError.textContent = error.message;
    }
  }

  function showTemplateSave(on) {
    tplSave.hidden = !on;
    $("#tpl-save-toggle").textContent = on ? "cancel template" : "save as template";
  }
  $("#tpl-save-toggle").addEventListener("click", () => {
    showTemplateSave(tplSave.hidden);
    tplError.textContent = "";
    note("");
    disarm(tplSaveGo);
    if (!tplSave.hidden) {
      tplName.value = tplSelect.value || "";
      tplName.focus();
    }
  });
  $("#tpl-save-go").addEventListener("click", saveTemplate);
  tplName.addEventListener("input", () => disarm(tplSaveGo));
  tplName.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      event.stopPropagation();
      saveTemplate();
    }
  });
  tplDelete.addEventListener("click", deleteTemplate);

  const unchecked = (t) => t.unchecked === true || Agents.list.some((agent) => agent.unchecked(t));

  async function quickLaunch(workspace, template) {
    if (unchecked(template)) {
      const ok = await ctx.confirmDialog({
        kicker: "no permission checks",
        title: `Launch ${template.name} unchecked?`,
        body: (Agents.of(template.kind) || Agents.fallback).uncheckedText,
        ok: "Launch unchecked",
      });
      if (!ok) return;
    }
    const folders = workspace.folders.filter((f) => !f.missing);
    const last = folders.find((f) => f.path === state.repoChoice[workspace.id]);
    const folder = template.worktree
      ? (last && last.git ? last : folders.find((f) => f.git))
      : (last || folders[0]);
    if (!folder) {
      toast(template.worktree
        ? `${template.name} runs in a worktree, and ${workspace.name} has no git folder.`
        : `${workspace.name} has no folder to open.`, { tone: "bad", timeout: 5000 });
      return;
    }
    const body = { workspace_id: workspace.id, kind: template.kind, repo: folder.path };
    for (const key of ["prompt", "model", ...Agents.list.flatMap((a) => a.options.map((o) => o.key))]) {
      if (template[key]) body[key] = template[key];
    }
    if (template.worktree) body.worktree = { task: taskFrom(template.name) };
    try {
      await ctx.createSession(body, {});
      toast(`Started ${template.name}${template.worktree ? ` in worktree ${body.worktree.task}` : ""}.`, { timeout: 3000 });
    } catch (error) {
      toast(`${template.name}: ${error.message}`, { tone: "bad", timeout: 6000 });
    }
  }

  const PALETTE_PREFIX = "New agent from template";

  function eachTemplate(each) {
    for (const workspace of state.workspaces) {
      for (const template of workspace.templates || []) {
        if (!Agents.is(template.kind)) continue;
        const opts = [template.kind, template.model, template.worktree ? "worktree" : null].filter(Boolean);
        const hint = `${unchecked(template) ? "NO CHECKS · " : ""}${workspace.name} · ${opts.join(" · ")}`;
        each(workspace, template, hint);
      }
    }
  }

  function paletteItems(cmd) {
    eachTemplate((workspace, template, hint) => {
      cmd(`${PALETTE_PREFIX}: ${template.name}`, hint, () => quickLaunch(workspace, template), "plus", { warn: unchecked(template) });
    });
  }

  function templateItems() {
    const items = [];
    eachTemplate((workspace, template, hint) => {
      items.push({
        group: "Templates", glyph: "plus", label: template.name, hint,
        warn: unchecked(template), run: () => quickLaunch(workspace, template),
      });
    });
    return items.sort((a, b) => Number(a.warn) - Number(b.warn));
  }

  const anyTemplates = () => state.workspaces.some((w) => (w.templates || []).length);

  function render() {
    $("#from-template").hidden = !anyTemplates();
    if (rollups) renderSpend();
  }

  function onUsage(message) {
    const session = ctx.sessionById(message.session_id);
    if (session) session.usage = message.usage;
    ctx.onSessionUsage(message.session_id);
    ctx.defer("usage", () => rollupsSoon());
  }

  return {
    setKind, setFolder, setWorkspace, reset, draft, setPrompt, request, remember, focus, kind: () => kind, hasPrompt: () => !!promptText().trim(), renderHeader, rowChip, workspaceChip, paletteItems, templateItems, render, onUsage,
    loadRollups, rollupsSoon, PALETTE_PREFIX, tokens, costText, taskFrom,
  };
};

window.FwHubAccounts = {
  key: (workspaceId, kind = "claude") => (kind === "claude" ? `fw-hub.claude-account.${workspaceId}` : `fw-hub.account.${kind}.${workspaceId}`),
  async agents(api, base = "", kind = "") {
    if (kind === "claude") return this.claude(api, base);
    try {
      return (await api("GET", `${base}/api/accounts`)).agents || [];
    } catch (_) {
      return this.claude(api, base);
    }
  },
  async claude(api, base = "") {
    try {
      const listed = await api("GET", `${base}/api/claude-accounts`);
      return [{ kind: "claude", label: "Claude", supported: true, note: listed.note || "", quota: listed.quota || [], quota_refuse_pct: listed.quota_refuse_pct, accounts: listed.accounts || [] }];
    } catch (_) {
      return [];
    }
  },
  ready: (account) => account.signed_in !== false,
  options(el, accounts) {
    return accounts.map((a) => el("option", {
      value: a.name,
      textContent: this.ready(a) ? a.name : `${a.name} (signed out)`,
      disabled: !this.ready(a),
    }));
  },
  windowLabel: (name) => ({ five_hour: "5h", seven_day: "7d" })[name] || name.replace(/_/g, " "),
  quotaText(account) {
    return (account.quota || []).map((w) => `${this.windowLabel(w.window)} ${Math.round(w.used_pct)}%`).join(" · ");
  },
  quotaLeft(windows, refusePct) {
    if (!windows.length) return null;
    const left = (w) => `${this.windowLabel(w.window)} ${Math.max(0, Math.round(100 - w.used_pct))}% left`;
    const back = (w) => {
      const minutes = w.resets_at ? Math.ceil((w.resets_at * 1000 - Date.now()) / 6e4) : 0;
      if (minutes <= 0) return "";
      return minutes < 90 ? `${minutes}m` : minutes < 48 * 60 ? `${Math.round(minutes / 60)}h` : `${Math.round(minutes / 1440)}d`;
    };
    const top = windows.reduce((a, b) => (b.used_pct > a.used_pct ? b : a));
    const full = top.used_pct >= (refusePct || Infinity);
    const all = windows.map((w) => `${left(w)}${back(w) ? `, resets in ${back(w)}` : ""}`).join("\n");
    return {
      full,
      text: full ? left(top) : windows.slice(0, 2).map(left).join(" · "),
      note: full ? `: too low to start${back(top) ? `, back in ${back(top)}` : ""}` : "",
      title: `${all}\nLast read from this login's sessions.${full ? " An agent's start on it is refused; yours would open and stop on the limit." : ""}`,
    };
  },
  read(key) {
    try {
      return localStorage.getItem(key);
    } catch (_) {
      return null;
    }
  },
  write(key, value) {
    try {
      localStorage.setItem(key, value);
    } catch (_) {
    }
  },
  remembered(workspaceId, kind) {
    return this.read(this.key(workspaceId, kind)) || "";
  },
  remember(workspaceId, name, kind) {
    this.write(this.key(workspaceId, kind), name);
  },
  fill(select, el, accounts, want) {
    select.replaceChildren(el("option", { value: "", textContent: "CLI login" }), ...this.options(el, accounts));
    select.value = accounts.some((a) => a.name === want && this.ready(a)) ? want : "";
  },
};
