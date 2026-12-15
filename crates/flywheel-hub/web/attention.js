"use strict";

window.FwHubAttention = function (ctx) {
  const { $, el, morph, icon, age, state, workspaceById, agentStatus, openSession, flywheel, fanout } = ctx;

  function askOf(session, agent) {
    const snap = ctx.telemetryOf ? ctx.telemetryOf(session.id) : null;
    return agent.state === "asking" && snap && snap.ask ? snap.ask : null;
  }

  function needLine(session, agent, ask) {
    const snap = ctx.telemetryOf ? ctx.telemetryOf(session.id) : null;
    const said = (kind, rest) => [`${kind}: `, el("span", { className: "muted", textContent: rest || "" })];
    if (agent.status === "blocked") {
      if (snap && snap.blocked_tool) {
        const call = snap.tool && snap.tool.name === snap.blocked_tool ? snap.tool.summary : "";
        return said("permission", call ? `${snap.blocked_tool} ${call}` : snap.blocked_tool);
      }
      return agent.detail || "waiting on you";
    }
    if (ask) return said(ASK_WORD[ask.kind] || "asks", ask.text);
    if (agent.state === "failed") return said("failed", snap && snap.last_error);
    return said("done", (snap && snap.turn_title) || "finished its turn");
  }
  const ASK_WORD = { answer: "asks", decide: "decide", run: "run this", handoff: "hand off" };
  let mode = "side";
  const box = (className, ...kids) => (mode === "side" ? null : el("div", { className }, ...kids));
  const HANDOFF_PREVIEW = 4;
  const handoffs = new Map();
  const drafts = new Map();

  function entries() {
    const out = [];
    const graded = fanout ? fanout.candidateSessions() : new Set();
    for (const session of state.sessions) {
      const agent = agentStatus(session);
      if (!agent || (agent.status !== "blocked" && agent.status !== "done")) continue;
      if (agent.status === "done" && graded.has(session.id)) continue;
      const snap = agent.status === "done" && ctx.telemetryOf ? ctx.telemetryOf(session.id) : null;
      if (snap && snap.continued_by) continue;
      const ask = agent.status === "done" ? askOf(session, agent) : null;
      out.push({ session, agent, ask, level: agent.status === "blocked" ? 0 : ask ? 1 : 2 });
    }
    const time = (e) => (e.ask ? e.ask.since : Date.parse(e.agent.since)) || 0;
    out.sort((a, b) => a.level - b.level || (a.level < 2 ? time(a) - time(b) : time(b) - time(a)));
    return out;
  }

  function handoffEntries() {
    const out = [];
    for (const session of state.sessions) {
      for (const handoff of session.handoffs || []) out.push({ session, handoff });
    }
    out.sort((a, b) => Date.parse(a.handoff.created_at) - Date.parse(b.handoff.created_at) || (a.handoff.id < b.handoff.id ? -1 : 1));
    return out;
  }

  function startEntries() {
    const out = [];
    for (const session of state.sessions) {
      for (const start of session.start_requests || []) out.push({ session, start });
    }
    out.sort((a, b) => Date.parse(a.start.created_at) - Date.parse(b.start.created_at) || (a.start.id < b.start.id ? -1 : 1));
    return out;
  }

  function endEntries() {
    const out = [];
    for (const session of state.sessions) {
      for (const end of session.end_requests || []) out.push({ session, end });
    }
    out.sort((a, b) => Date.parse(a.end.created_at) - Date.parse(b.end.created_at) || (a.end.id < b.end.id ? -1 : 1));
    return out;
  }

  const KIND_WORD = { needs_input: "needs input", awaiting_approval: "approval", permission: "permission", gate: "gate", spec: "spec" };
  let holdGroups = [];
  let leaseHolds = [];
  let specHolds = [];
  const isCred = (h) => /^cred:/.test(h.id);
  let previousByHold = new Map();
  let snoozedHolds = [];
  const snoozedIds = () => new Set(snoozedHolds.map((h) => h.id));
  let holdsSig = "";
  let holdsAt = 0;
  let holdsBusy = false;
  const leftOut = new Set();
  const ownAnswer = new Map();
  const groupDrafts = new Map();
  const groupKey = (g) => `${g.kind}\u0000${g.cause}`;

  function refreshHolds(sig) {
    if (holdsBusy || (sig === holdsSig && Date.now() - holdsAt < 20000)) return;
    holdsBusy = true;
    holdsSig = sig;
    ctx
      .api("GET", "/api/holds")
      .then((listed) => {
        const isLease = (h) => /^(lease|cred):/.test(h.id);
        const isSpec = (h) => /^spec(-build)?:/.test(h.id);
        const leases = (listed.groups || []).flatMap((g) => (g.holds || []).filter(isLease));
        const specs = (listed.groups || []).flatMap((g) => (g.holds || []).filter(isSpec));
        const next = (listed.groups || [])
          .map((g) => ({ ...g, holds: (g.holds || []).filter((h) => !isLease(h) && !isSpec(h)) }))
          .filter((g) => g.holds.length > 1);
        const previous = new Map();
        for (const g of listed.groups || []) if (g.previous) for (const h of g.holds || []) previous.set(h.id, g.previous);
        const changed =
          JSON.stringify(next) !== JSON.stringify(holdGroups) ||
          JSON.stringify(leases) !== JSON.stringify(leaseHolds) ||
          JSON.stringify(specs) !== JSON.stringify(specHolds) ||
          JSON.stringify([...previous]) !== JSON.stringify([...previousByHold]) ||
          JSON.stringify(listed.snoozed || []) !== JSON.stringify(snoozedHolds);
        snoozedHolds = listed.snoozed || [];
        holdGroups = next;
        leaseHolds = leases;
        specHolds = specs;
        previousByHold = previous;
        if (!changed) return;
        if (ctx.rerender) ctx.rerender();
        else render();
      })
      .catch(() => {})
      .finally(() => {
        holdsAt = Date.now();
        holdsBusy = false;
      });
  }

  function grouped() {
    const ids = new Set();
    const blocked = new Set();
    for (const g of holdGroups) {
      for (const h of g.holds) {
        ids.add(h.id);
        if (h.kind === "permission" && h.session) blocked.add(h.session);
      }
    }
    return { ids, blocked };
  }

  function previousLine(previous, give) {
    if (!previous) return null;
    const who = previous.session_name ? ` for ${previous.session_name}` : "";
    return el(
      "div",
      { className: "attn-prev", title: `Asked then: ${previous.question}` },
      el("span", { className: "attn-prev-text" }, `You answered this ${age(new Date(previous.at).toISOString())} ago${who}: `, el("b", { textContent: previous.answer })),
      el("button", { type: "button", className: "chip attn-option", textContent: "Same answer", title: `Reply "${previous.answer}"`, onclick: give }),
    );
  }

  async function snooze(ids, minutes = 60) {
    try {
      await ctx.api("POST", "/api/holds/snooze", { holds: ids, minutes });
      ctx.toast(minutes ? `Snoozed for ${minutes} min` : "Back in Needs you");
    } catch (e) {
      ctx.toast(`Not snoozed: ${e.message}`, { tone: "bad" });
      return;
    }
    holdsSig = "";
    holdsAt = 0;
    if (ctx.rerender) ctx.rerender();
    else render();
  }
  const laterButton = (ids) =>
    el("button", { type: "button", className: "chip attn-later", textContent: "Later", title: "Snooze for an hour, on every device", onclick: () => snooze(ids) });

  function snoozedRow() {
    const n = snoozedHolds.length;
    return el(
      "li",
      { dataset: { id: "snoozed" }, className: "attn-snoozed" },
      el("span", { className: "muted", textContent: `${n} snoozed`, title: snoozedHolds.map((h) => `${h.session_name || h.cause}: ${h.question}`).join("\n") }),
      el("button", { type: "button", className: "chip", textContent: "Wake", title: "Put them back in Needs you", onclick: () => snooze(snoozedHolds.map((h) => h.id), 0) }),
    );
  }

  async function answerGroup(g, answer, node) {
    const text = String(answer || "").trim();
    if (!text) return;
    const overrides = {};
    for (const h of g.holds) {
      if (leftOut.has(h.id)) overrides[h.id] = "skip";
      else if (ownAnswer.get(h.id)) overrides[h.id] = ownAnswer.get(h.id);
    }
    if (g.holds.every((h) => overrides[h.id] === "skip")) {
      ctx.toast("Every hold in the group is left out");
      return;
    }
    if (node) node.classList.add("busy");
    try {
      const done = await ctx.api("POST", "/api/holds/answer", { holds: g.holds.map((h) => h.id), answer: text, overrides });
      const results = done.results || [];
      const failed = results.filter((r) => !r.ok);
      const answered = results.filter((r) => r.ok && r.said !== "skipped").length;
      for (const h of g.holds) {
        leftOut.delete(h.id);
        ownAnswer.delete(h.id);
      }
      groupDrafts.delete(groupKey(g));
      ctx.toast(
        failed.length ? `Answered ${answered}; ${failed.length} not: ${failed[0].error}` : `Answered ${answered} as one decision`,
        { tone: failed.length ? "bad" : "" },
      );
    } catch (error) {
      ctx.toast(`Not answered: ${error.message}`, { tone: "bad" });
    } finally {
      if (node) node.classList.remove("busy");
      holdsAt = 0;
      refreshHolds(holdsSig);
    }
  }

  function memberChoice(g, h) {
    if (g.kind === "permission") return null;
    if (g.kind === "needs_input") {
      return el("input", {
        type: "text",
        className: "attn-reply-input attn-own",
        placeholder: "own reply",
        "aria-label": `Own reply to ${h.session_name || h.id}`,
        value: ownAnswer.get(h.id) || "",
        oninput: (event) => (event.target.value.trim() ? ownAnswer.set(h.id, event.target.value) : ownAnswer.delete(h.id)),
      });
    }
    const no = g.kind === "gate" ? "deny" : "decline";
    return el(
      "select",
      {
        className: "attn-own",
        "aria-label": `Answer for ${h.session_name || h.id}`,
        onchange: (event) => (event.target.value ? ownAnswer.set(h.id, event.target.value) : ownAnswer.delete(h.id)),
      },
      ["", "approve", no].map((v) => el("option", { value: v, selected: (ownAnswer.get(h.id) || "") === v, textContent: v || "as group" })),
    );
  }

  function memberText(g, h) {
    const sessions = new Set(g.holds.map((m) => m.session || m.folder || ""));
    const name = sessions.size > 1 ? h.session_name || (h.folder || "").split("/").pop() : null;
    let text = h.question || "";
    if (h.session_name && text.startsWith(`${h.session_name} asks to `)) text = text.slice(`${h.session_name} asks to `.length);
    text = text.replace(/^start an? \S+ session /, "");
    return { name, text };
  }


  function groupRow(g) {
    const key = groupKey(g);
    const open = mode !== "side";
    const oldest = Math.min(...g.holds.map((h) => h.since || Date.now()));
    const recommended = g.holds.map((h) => h.recommendation).filter(Boolean);
    const who = g.holds.map((h) => {
      const m = memberText(g, h);
      return m.name || (m.text.match(/"([^"]+)"/) || [])[1] || h.session_name || h.id;
    });
    const detail = recommended.length && recommended.every((r) => r === recommended[0]) ? `recommended: ${recommended[0]}` : who.join(", ");
    const head = el(
      "button",
      {
        type: "button",
        className: `attn-row group ${g.kind}`,
        title: open ? g.cause : `${g.holds.length} like holds, answered as one: open Needs you`,
        onclick: () => {
          if (!open) openQueue();
        },
      },
      el("span", { className: "glyph count", textContent: String(g.holds.length) }),
      el(
        "span",
        { className: "attn-text" },
        el("span", { className: "attn-line" }, el("b", { className: "attn-name", textContent: g.cause, title: g.cause })),
        el("span", { className: "attn-detail", textContent: detail, title: detail }),
      ),
      el(
        "span",
        { className: "attn-meta" },
        el("span", { className: `attn-status group ${g.kind}`, textContent: KIND_WORD[g.kind] || g.kind }),
        el("span", { className: "attn-age", textContent: age(new Date(oldest).toISOString()) }),
      ),
    );
    if (!open) return el("li", { dataset: { id: `group:${key}` }, className: "attn-group" }, head);
    const members = el(
      "ul",
      { className: "attn-members" },
      g.holds.map((h) =>
        el(
          "li",
          { dataset: { id: h.id }, className: leftOut.has(h.id) ? "out" : "" },
          el(
            "label",
            { className: "attn-member", title: h.question },
            el("input", {
              type: "checkbox",
              checked: !leftOut.has(h.id),
              "aria-label": `Include ${h.session_name || h.id}`,
              onchange: (event) => {
                if (event.target.checked) leftOut.delete(h.id);
                else leftOut.add(h.id);
                event.target.closest("li").classList.toggle("out", !event.target.checked);
              },
            }),
            memberText(g, h).name ? el("b", { textContent: memberText(g, h).name }) : null,
            el("span", { className: "muted", textContent: memberText(g, h).text }),
          ),
          memberChoice(g, h),
        ),
      ),
    );
    const button = (label, answer, ghost) =>
      el("button", { type: "button", className: `slab${ghost ? " ghost" : ""} attn-group-answer`, textContent: label, onclick: (event) => answerGroup(g, answer, event.target.closest(".attn-group")) });
    let actions;
    if (g.kind === "awaiting_approval" && g.holds.every((h) => (h.answers || []).includes("approve"))) {
      actions = el("div", { className: "attn-handoff-actions" }, button("Decline all", "decline", true), button("Approve all", "approve"));
    } else if (g.kind === "gate") {
      actions = el("div", { className: "attn-handoff-actions" }, button("Deny all", "deny", true), button("Approve all", "approve"));
    } else if (g.kind === "permission") {
      actions = el("div", { className: "attn-handoff-actions" }, button("Yes to all (once)", "yes"));
    } else {
      const field = replyArea({
        placeholder: "Reply to all",
        "aria-label": `Reply to all ${g.holds.length}`,
        value: groupDrafts.get(key) || "",
        oninput: (event) => groupDrafts.set(key, event.target.value),
      });
      const shared = (g.holds[0].answers || []).filter((a) => g.holds.every((h) => (h.answers || []).includes(a)));
      const form = el(
        "form",
        {
          className: "attn-reply",
          onsubmit: (event) => {
            event.preventDefault();
            const input = event.currentTarget.querySelector(".attn-reply-input");
            answerGroup(g, input ? input.value : field.value, event.currentTarget);
          },
        },
        field,
        el("button", { type: "submit", className: "slab attn-send", textContent: "Send all" }),
      );
      actions = el(
        "div",
        { className: "attn-group-reply" },
        previousLine(g.previous, () => answerGroup(g, g.previous.answer, null)),
        g.holds.every((h) => /^ask:/.test(h.id)) ? el("div", { className: "attn-options" }, laterButton(g.holds.map((h) => h.id))) : null,
        shared.length ? el("div", { className: "attn-options" }, shared.map((a) => el("button", { type: "button", className: "chip attn-option", textContent: a, title: `Reply "${a}" to all`, onclick: () => answerGroup(g, a, null) }))) : null,
        form,
      );
    }
    return el("li", { dataset: { id: `group:${key}` }, className: "attn-group open" }, head, box("attn-ask attn-pending", members, actions));
  }

  const branchOf = (session) =>
    session.worktree ? (session.git && session.git.branch) || session.worktree.branch : null;

  async function reply(session, text, form) {
    const prompt = String(text || "").replace(/^(\s*\n)+/, "").replace(/\s+$/, "");
    if (!prompt.trim()) return;
    if (form) form.classList.add("busy");
    try {
      const done = await ctx.api("POST", "/api/broadcast", { targets: [session.id], text: prompt });
      const result = (done.results || [])[0] || {};
      if (result.result === "refused") {
        ctx.toast(`Not sent to ${session.name}: ${result.why || "refused"}`, { tone: "bad" });
        return;
      }
      for (const key of drafts.keys()) if (key.startsWith(`${session.id}:`)) drafts.delete(key);
      if (form && form.contains(document.activeElement)) document.activeElement.blur();
      ctx.toast(result.result === "queued" ? `Queued for ${session.name}` : `Sent to ${session.name}`);
    } catch (error) {
      ctx.toast(`Not sent to ${session.name}: ${error.message}`, { tone: "bad" });
    } finally {
      if (form) form.classList.remove("busy");
    }
  }

  async function startSuccessor(session, pending, edits, button) {
    if (button) button.disabled = true;
    try {
      const body = {};
      if (pending) body.handoff = pending.id;
      if (edits && edits.prompt != null && (!pending || edits.prompt !== pending.prompt)) body.prompt = edits.prompt;
      if (edits && edits.name && (!pending || edits.name !== (pending.name || ""))) body.name = edits.name;
      const url = `/api/sessions/${encodeURIComponent(session.id)}/continue`;
      let next;
      try {
        next = await ctx.api("POST", url, body);
      } catch (error) {
        if (error.status !== 409 || !ctx.confirm) throw error;
        const sure = await ctx.confirm({
          kicker: "handoff",
          title: `${session.name} already has a running successor`,
          body: `${error.message}. Start a second session on the same work anyway?`,
          ok: "Start another",
        });
        if (!sure) return false;
        next = await ctx.api("POST", url, { ...body, another: true });
      }
      handoffs.delete(session.id);
      ctx.toast(`Started ${next.name}, continuing ${session.name}`);
      if (ctx.refresh) await ctx.refresh();
      openSession(next.id);
      return true;
    } catch (error) {
      ctx.toast(`Not started: ${error.message}`, { tone: "bad" });
      return false;
    } finally {
      if (button) button.disabled = false;
    }
  }

  async function dismiss(session, pending, button) {
    const sure = ctx.confirm
      ? await ctx.confirm({
          kicker: "handoff",
          title: `Dismiss ${session.name}'s handoff?`,
          body: `The proposed session${pending.name ? ` "${pending.name}"` : ""} is not started and its prompt is dropped.`,
          ok: "Dismiss",
        })
      : true;
    if (!sure) return;
    if (button) button.disabled = true;
    try {
      await ctx.api("DELETE", `/api/sessions/${encodeURIComponent(session.id)}/handoffs/${encodeURIComponent(pending.id)}`);
      if (ctx.refresh) await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not dismissed: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  function sheet(kicker, title, startTitle) {
    const dialog = $("#dlg-successor");
    if (!dialog) return null;
    dialog.querySelector(".sheet-kicker").textContent = kicker;
    $("#sc-title").textContent = title;
    $("#sc-start").title = startTitle;
    return dialog;
  }

  function review(session, pending) {
    const dialog = sheet("handoff", "Start the new session", "Start it here with this prompt; it continues the old session's work");
    if (!dialog) return;
    $("#sc-from").textContent = `${session.name} proposes${pending.reason ? `: ${pending.reason}` : " a new session"}`;
    const name = $("#sc-name");
    const text = $("#sc-text");
    name.value = pending.name || "";
    name.placeholder = `${session.name} 2`;
    text.value = pending.prompt;
    const size = () => {
      $("#sc-size").textContent = `${text.value.length.toLocaleString()} chars`;
    };
    size();
    text.oninput = size;
    const start = $("#sc-start");
    start.onclick = async () => {
      const prompt = text.value;
      if (!prompt.trim()) {
        ctx.toast("The prompt is empty", { tone: "bad" });
        return;
      }
      const started = await startSuccessor(session, pending, { prompt, name: name.value.trim() }, start);
      if (started) dialog.close("ok");
    };
    dialog.showModal();
    text.focus();
    text.setSelectionRange(0, 0);
    text.scrollTop = 0;
  }

  async function approveStart(session, pending, edits, button) {
    if (button) button.disabled = true;
    try {
      const body = {};
      if (edits && edits.prompt != null && edits.prompt !== (pending.prompt || "")) body.prompt = edits.prompt;
      if (edits && edits.name && edits.name !== (pending.name || "")) body.name = edits.name;
      const next = await ctx.api("POST", `/api/sessions/${encodeURIComponent(session.id)}/starts/${encodeURIComponent(pending.id)}`, body);
      ctx.toast(`Started ${next.name} for ${session.name}`);
      if (ctx.refresh) await ctx.refresh();
      return true;
    } catch (error) {
      ctx.toast(`Not started: ${error.message}`, { tone: "bad" });
      return false;
    } finally {
      if (button) button.disabled = false;
    }
  }

  async function declineStart(session, pending, button) {
    const sure = ctx.confirm
      ? await ctx.confirm({
          kicker: "start request",
          title: `Decline ${session.name}'s request?`,
          body: `The session${pending.name ? ` "${pending.name}"` : ""} is not started; ${session.name} is told.`,
          ok: "Decline",
        })
      : true;
    if (!sure) return;
    if (button) button.disabled = true;
    try {
      await ctx.api("DELETE", `/api/sessions/${encodeURIComponent(session.id)}/starts/${encodeURIComponent(pending.id)}`);
      if (ctx.refresh) await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not declined: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  function startWhere(session, pending) {
    const dir = (path) => String(path || "").split("/").filter(Boolean).pop() || path;
    const bits = [pending.folder ? `in ${dir(pending.folder)}` : `in ${session.name}'s folder`];
    if (pending.worktree) bits.push(`new worktree ${pending.worktree.task}`);
    if (pending.launch && pending.launch.model) bits.push(pending.launch.model);
    return bits.join(", ");
  }

  function reviewStart(session, pending) {
    const dialog = sheet("start request", "Start the requested session", `Start it; ${session.name} is told`);
    if (!dialog) return;
    $("#sc-from").textContent = `${session.name} asks to start a ${pending.kind} session ${startWhere(session, pending)}`;
    const name = $("#sc-name");
    const text = $("#sc-text");
    name.value = pending.name || "";
    name.placeholder = "";
    text.value = pending.prompt || "";
    const size = () => {
      $("#sc-size").textContent = `${text.value.length.toLocaleString()} chars`;
    };
    size();
    text.oninput = size;
    const start = $("#sc-start");
    start.onclick = async () => {
      const started = await approveStart(session, pending, { prompt: text.value, name: name.value.trim() }, start);
      if (started) dialog.close("ok");
    };
    dialog.showModal();
    text.focus();
    text.setSelectionRange(0, 0);
    text.scrollTop = 0;
  }

  function startRow({ session, start: pending }) {
    const workspace = workspaceById(session.workspace_id);
    const active = state.attached === session.id;
    const lines = (pending.prompt || "").split("\n");
    const preview = lines.slice(0, HANDOFF_PREVIEW).join("\n") + (lines.length > HANDOFF_PREVIEW ? `\n... ${lines.length - HANDOFF_PREVIEW} more lines` : "");
    const start = el("button", {
      type: "button",
      className: "slab attn-start",
      textContent: "Start",
      title: `Start ${pending.name ? `"${pending.name}"` : "the session"} as ${session.name} asked; it is told`,
      onclick: () => approveStart(session, pending, null, start),
    });
    const drop = el("button", {
      type: "button",
      className: "slab ghost attn-dismiss",
      textContent: "Decline",
      title: `Do not start it; ${session.name} is told`,
      onclick: () => declineStart(session, pending, drop),
    });
    return el(
      "li",
      { dataset: { start: pending.id } },
      el(
        "button",
        {
          type: "button",
          className: `attn-row handoff${active ? " active" : ""}`,
          dataset: { id: session.id },
          title: `Open ${session.name}`,
          onclick: () => openSession(session.id),
        },
        el("span", { className: `glyph ${session.kind}` }, icon(session.kind === "codex" ? "codex" : "claude")),
        el(
          "span",
          { className: "attn-text" },
          el(
            "span",
            { className: "attn-line" },
            el("b", { className: "attn-name", textContent: session.name }),
            pending.name ? el("span", { className: "attn-next", textContent: `+ ${pending.name}`, title: "The new session's name" }) : null,
            el("span", { className: "attn-ws", textContent: workspace ? workspace.name : "" }),
          ),
          el("span", {
            className: "attn-detail",
            textContent: `new session ${startWhere(session, pending)}`,
            title: `${session.name} asks to start a ${pending.kind} session ${startWhere(session, pending)}`,
          }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: "attn-status handoff", textContent: "start" }),
          el("span", { className: "attn-age", textContent: age(pending.created_at) }),
        ),
      ),
      box("attn-ask attn-pending",
        preview.trim() ? el("pre", { className: "attn-handoff-preview", textContent: preview }) : null,
        el(
          "div",
          { className: "attn-handoff-actions" },
          drop,
          el("button", {
            type: "button",
            className: "slab ghost attn-review",
            textContent: "Review",
            title: "Read and edit the whole prompt and the name, then start",
            onclick: () => reviewStart(session, pending),
          }),
          start,
        ),
      ),
    );
  }

  function leaseRow(h) {
    const side = mode === "side";
    const resource = h.cause.replace(/^lease /, "").replace(/ stuck$/, "");
    const keep = el("button", {
      type: "button",
      className: "slab ghost attn-dismiss",
      textContent: "Keep waiting",
      title: "Leave the lease be; asked again after another threshold",
      onclick: () => answerLease(h, resource, "keep waiting", keep),
    });
    const release = el("button", {
      type: "button",
      className: "slab attn-start",
      textContent: "Release",
      title: "Break the lease and send SIGTERM to its holder's process group",
      onclick: () => answerLease(h, resource, "release", release),
    });
    return el(
      "li",
      { dataset: { hold: h.id } },
      el(
        "button",
        {
          type: "button",
          className: "attn-row handoff",
          dataset: { id: h.session || "" },
          title: side ? `${h.cause}: open Needs you to answer it` : h.session ? `Open ${h.session_name || "the waiting session"}` : h.cause,
          onclick: () => (side ? openQueue() : h.session && openSession(h.session)),
        },
        el("span", { className: "glyph count", textContent: "!" }),
        el(
          "span",
          { className: "attn-text" },
          el("span", { className: "attn-line" }, el("b", { className: "attn-name", textContent: h.cause, title: h.cause })),
          el("span", { className: "attn-detail", textContent: h.session_name ? `${h.session_name} waits` : "", title: h.question }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: "attn-status group awaiting_approval", textContent: "lease" }),
          el("span", { className: "attn-age", textContent: age(new Date(h.since).toISOString()) }),
        ),
      ),
      box("attn-ask attn-pending",
        el("pre", { className: "attn-handoff-preview", textContent: h.question }),
        el("div", { className: "attn-handoff-actions" }, keep, release),
      ),
    );
  }

  function specRow(h) {
    const id = h.id.replace(/^spec:/, "");
    const open = parseInt(h.question, 10);
    return el(
      "li",
      { dataset: { hold: h.id } },
      el(
        "button",
        {
          type: "button",
          className: "attn-row asking",
          title: "Answer in the Specs view",
          onclick: () => ctx.openSpec && ctx.openSpec(id),
        },
        el("span", { className: "glyph count", textContent: Number.isFinite(open) ? String(open) : "?" }),
        el(
          "span",
          { className: "attn-text" },
          el("span", { className: "attn-line" }, el("b", { className: "attn-name", textContent: h.cause, title: h.cause })),
          el("span", { className: "attn-detail", textContent: h.question, title: h.question }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: "attn-status asking", textContent: KIND_WORD.spec }),
          el("span", { className: "attn-age", textContent: age(new Date(h.since).toISOString()) }),
        ),
      ),
    );
  }

  function buildRow(h) {
    const side = mode === "side";
    const id = h.id.replace(/^spec-build:/, "");
    const withdraw = el("button", {
      type: "button",
      className: "slab ghost attn-dismiss",
      textContent: "Withdraw",
      title: "No further task starts; the files of its unlanded tasks are removed",
      onclick: async () => {
        const sure = ctx.confirm
          ? await ctx.confirm({
              kicker: "withdraw",
              title: `Withdraw the build of ${h.cause}?`,
              body: "No further task starts and the files of its unlanded tasks are removed. What landed stays.",
              ok: "Withdraw",
              tone: "plain",
            })
          : true;
        if (sure) answerCred(h, "withdraw", withdraw);
      },
    });
    const retry = el("button", {
      type: "button",
      className: "slab attn-start",
      textContent: "Retry",
      title: "Start a fresh builder for the stopped task",
      onclick: () => answerCred(h, "retry", retry),
    });
    return el(
      "li",
      { dataset: { hold: h.id } },
      el(
        "button",
        {
          type: "button",
          className: "attn-row handoff",
          title: side ? `${h.cause}: open Needs you to retry or withdraw` : "Open the spec",
          onclick: () => (side ? openQueue() : ctx.openSpec && ctx.openSpec(id)),
        },
        el("span", { className: "glyph count", textContent: "!" }),
        el(
          "span",
          { className: "attn-text" },
          el("span", { className: "attn-line" }, el("b", { className: "attn-name", textContent: h.cause, title: h.cause })),
          el("span", { className: "attn-detail", textContent: h.question, title: h.question }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: "attn-status group needs_input", textContent: "build stopped" }),
          el("span", { className: "attn-age", textContent: age(new Date(h.since).toISOString()) }),
        ),
      ),
      box("attn-ask attn-pending",
        el("pre", { className: "attn-handoff-preview", textContent: h.question }),
        el("div", { className: "attn-handoff-actions" }, withdraw, retry),
      ),
    );
  }

  function credRow(h) {
    const side = mode === "side";
    const stop = el("button", {
      type: "button",
      className: "slab ghost attn-dismiss",
      textContent: "Stop watching",
      title: "Disarm the check watch",
      onclick: () => answerCred(h, "stop watching", stop),
    });
    const retry = el("button", {
      type: "button",
      className: "slab attn-start",
      textContent: "Logged in",
      title: "You logged in again: the hub runs the check now",
      onclick: () => answerCred(h, "logged in", retry),
    });
    return el(
      "li",
      { dataset: { hold: h.id } },
      el(
        "button",
        {
          type: "button",
          className: "attn-row handoff",
          dataset: { id: h.session || "" },
          title: side ? `${h.cause}: open Needs you to answer it` : h.session ? `Open ${h.session_name || "its session"}` : h.cause,
          onclick: () => (side ? openQueue() : h.session && openSession(h.session)),
        },
        el("span", { className: "glyph count", textContent: "!" }),
        el(
          "span",
          { className: "attn-text" },
          el("span", { className: "attn-line" }, el("b", { className: "attn-name", textContent: h.cause.replace(/^credentials: /, ""), title: h.cause })),
          el("span", { className: "attn-detail", textContent: h.session_name ? `${h.session_name}'s check` : "", title: h.question }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: "attn-status group needs_input", textContent: "login" }),
          el("span", { className: "attn-age", textContent: age(new Date(h.since).toISOString()) }),
        ),
      ),
      box("attn-ask attn-pending",
        el("pre", { className: "attn-handoff-preview", textContent: h.question }),
        el("div", { className: "attn-handoff-actions" }, stop, retry),
      ),
    );
  }

  async function answerCred(h, answer, button) {
    if (button) button.disabled = true;
    try {
      const done = await ctx.api("POST", "/api/holds/answer", { holds: [h.id], answer });
      const result = (done.results || [])[0] || {};
      if (result.ok === false) ctx.toast(`Not done: ${result.error}`, { tone: "bad" });
      else ctx.toast(result.said || "Done");
    } catch (error) {
      ctx.toast(`Not done: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
      holdsAt = 0;
      setTimeout(() => {
        holdsAt = 0;
        refreshHolds(holdsSig);
      }, 2500);
      refreshHolds(holdsSig);
    }
  }

  async function answerLease(h, resource, answer, button) {
    if (answer === "release") {
      const sure = ctx.confirm
        ? await ctx.confirm({
            kicker: "lease",
            title: `Release ${resource}?`,
            body: "This breaks the lease and sends SIGTERM to its holder's process group: the run holding it stops, and the next in line gets it.",
            ok: "Release",
          })
        : true;
      if (!sure) return;
    }
    if (button) button.disabled = true;
    try {
      const done = await ctx.api("POST", "/api/holds/answer", { holds: [h.id], answer });
      const result = (done.results || [])[0] || {};
      if (result.ok === false) ctx.toast(`Not done: ${result.error}`, { tone: "bad" });
      else ctx.toast(result.said || (answer === "release" ? `Released ${resource}` : `Keeping ${resource}`));
    } catch (error) {
      ctx.toast(`Not done: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
      holdsAt = 0;
      refreshHolds(holdsSig);
    }
  }

  const END_WHY = {
    not_owner: "not its owner",
    start_policy_ask: "its start policy asks you",
    both: "not its owner; its start policy asks you",
  };

  async function approveEnd(session, pending, target, button) {
    if (button) button.disabled = true;
    try {
      await ctx.api("POST", `/api/sessions/${encodeURIComponent(session.id)}/ends/${encodeURIComponent(pending.id)}`, {});
      ctx.toast(`${pending.replace ? "Replacing" : "Ending"} ${target} for ${session.name}`);
      if (ctx.refresh) await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not approved: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  async function declineEnd(session, pending, target, button) {
    if (button) button.disabled = true;
    try {
      await ctx.api("DELETE", `/api/sessions/${encodeURIComponent(session.id)}/ends/${encodeURIComponent(pending.id)}`);
      ctx.toast(`Declined; ${target} keeps running`);
      if (ctx.refresh) await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not declined: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  function endRow({ session, end: pending }) {
    const workspace = workspaceById(session.workspace_id);
    const active = state.attached === session.id;
    const targetSession = state.sessions.find((s) => s.id === pending.target);
    const target = targetSession ? targetSession.name : pending.target.slice(0, 8);
    const verb = pending.replace ? `replace ${target} with ${pending.replace.name}` : `end ${target}`;
    const text = pending.replace
      ? `${pending.final_prompt || ""}\n\n-- ${pending.replace.name}'s prompt --\n${pending.replace.prompt}`
      : pending.final_prompt || (pending.mode === "at_rest" ? "(at its next rest, no final prompt)" : "");
    const lines = text.split("\n");
    const preview = lines.slice(0, HANDOFF_PREVIEW).join("\n") + (lines.length > HANDOFF_PREVIEW ? `\n... ${lines.length - HANDOFF_PREVIEW} more lines` : "");
    const approve = el("button", {
      type: "button",
      className: "slab attn-start",
      textContent: "Approve",
      title: `${pending.replace ? "Replace" : "End"} ${target} as ${session.name} asks: once its turn is over and nothing runs; ${session.name} is told`,
      onclick: () => approveEnd(session, pending, target, approve),
    });
    const drop = el("button", {
      type: "button",
      className: "slab ghost attn-dismiss",
      textContent: "Decline",
      title: `${target} keeps running; ${session.name} is told`,
      onclick: () => declineEnd(session, pending, target, drop),
    });
    return el(
      "li",
      { dataset: { end: pending.id } },
      el(
        "button",
        {
          type: "button",
          className: `attn-row handoff${active ? " active" : ""}`,
          dataset: { id: session.id },
          title: `Open ${session.name}`,
          onclick: () => openSession(session.id),
        },
        el("span", { className: `glyph ${session.kind}` }, icon(session.kind === "codex" ? "codex" : "claude")),
        el(
          "span",
          { className: "attn-text" },
          el(
            "span",
            { className: "attn-line" },
            el("b", { className: "attn-name", textContent: session.name }),
            el("span", { className: "attn-next", textContent: `\u00d7 ${target}`, title: "The session it would end" }),
            el("span", { className: "attn-ws", textContent: workspace ? workspace.name : "" }),
          ),
          el("span", {
            className: "attn-detail",
            textContent: `${verb} (${END_WHY[pending.why] || pending.why})`,
            title: `${session.name} asks to ${verb}`,
          }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: "attn-status handoff", textContent: pending.replace ? "replace" : "end" }),
          el("span", { className: "attn-age", textContent: age(pending.created_at) }),
        ),
      ),
      box("attn-ask attn-pending",
        preview.trim() ? el("pre", { className: "attn-handoff-preview", textContent: preview }) : null,
        el("div", { className: "attn-handoff-actions" }, drop, approve),
      ),
    );
  }

  function handoffRow({ session, handoff: pending }) {
    const workspace = workspaceById(session.workspace_id);
    const active = state.attached === session.id;
    const lines = pending.prompt.split("\n");
    const preview = lines.slice(0, HANDOFF_PREVIEW).join("\n") + (lines.length > HANDOFF_PREVIEW ? `\n... ${lines.length - HANDOFF_PREVIEW} more lines` : "");
    const start = el("button", {
      type: "button",
      className: "slab attn-start",
      textContent: "Start",
      title: `Start ${pending.name ? `"${pending.name}"` : "the new session"} here with this prompt; it continues ${session.name}'s work`,
      onclick: () => startSuccessor(session, pending, null, start),
    });
    const drop = el("button", {
      type: "button",
      className: "slab ghost attn-dismiss",
      textContent: "Dismiss",
      title: "Drop this handoff without starting it",
      onclick: () => dismiss(session, pending, drop),
    });
    return el(
      "li",
      { dataset: { handoff: pending.id } },
      el(
        "button",
        {
          type: "button",
          className: `attn-row handoff${active ? " active" : ""}`,
          dataset: { id: session.id },
          title: `Open ${session.name}`,
          onclick: () => openSession(session.id),
        },
        el("span", { className: `glyph ${session.kind}` }, icon(session.kind === "codex" ? "codex" : "claude")),
        el(
          "span",
          { className: "attn-text" },
          el(
            "span",
            { className: "attn-line" },
            el("b", { className: "attn-name", textContent: session.name }),
            pending.name ? el("span", { className: "attn-next", textContent: `\u2192 ${pending.name}`, title: "The new session's name" }) : null,
            el("span", { className: "attn-ws", textContent: workspace ? workspace.name : "" }),
          ),
          el("span", {
            className: "attn-detail",
            textContent: pending.reason || "continue this work in a new session",
            title: pending.reason || "",
          }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: "attn-status handoff", textContent: "hand off" }),
          el("span", { className: "attn-age", textContent: age(pending.created_at) }),
        ),
      ),
      box("attn-ask attn-pending",
        el("pre", { className: "attn-handoff-preview", textContent: preview }),
        el(
          "div",
          { className: "attn-handoff-actions" },
          drop,
          el("button", {
            type: "button",
            className: "slab ghost attn-review",
            textContent: "Review",
            title: "Read and edit the whole prompt and the name, then start",
            onclick: () => review(session, pending),
          }),
          start,
        ),
      ),
    );
  }

  function handoffBox(session, ask) {
    const area = el("textarea", {
      className: "attn-handoff-text",
      rows: 5,
      spellcheck: false,
      "aria-label": `${session.name}'s prompt for the new session`,
      value: handoffs.has(session.id) ? handoffs.get(session.id) : ask.prompt || "",
      oninput: (event) => handoffs.set(session.id, event.target.value),
    });
    const start = el("button", {
      type: "button",
      className: "slab attn-start",
      textContent: "Start session",
      title: "Start a new session here with this prompt; it continues this one's work",
      onclick: () => startSuccessor(session, null, { prompt: area.value }, start),
    });
    return el("div", { className: "attn-handoff attn-reply" }, area, start);
  }

  const kindOf = (q) => q.type || "choice";
  const optionsOf = (q) => (q.options || []).map((o) => (typeof o === "string" ? { label: o } : o));
  const redraw = () => (ctx.rerender ? ctx.rerender() : render());
  const markdown = (text) => window.FwHubFmt.markdown(text);
  const flows = new Map();
  const contextOpen = new Set();
  const keyOf = (j) => (j < 9 ? String(j + 1) : "");
  const NO_ANSWER = "(no answer)";

  function freshAnswer(q) {
    const t = kindOf(q);
    if (t === "multi") return { set: [...(q.recommended_set || [])], own: "" };
    if (t === "text") return { text: q.default || "" };
    if (t === "output") return { text: "" };
    return { pick: q.recommended ?? null, own: "", mine: false };
  }

  function hasRecommendation(q) {
    const t = kindOf(q);
    if (t === "multi") return Array.isArray(q.recommended_set);
    if (t === "text") return !!q.default;
    if (t === "output") return false;
    return q.recommended != null;
  }

  function answered(q, a) {
    const t = kindOf(q);
    if (t === "multi") return true;
    if (t === "text" || t === "output") return !!a.text.trim();
    if (t === "confirm") return a.pick != null;
    return a.mine ? !!a.own.trim() : a.pick != null;
  }

  function flowOf(session, ask) {
    const key = `${session.id}:${ask.since}`;
    let f = flows.get(key);
    if (!f || f.answers.length !== ask.questions.length) {
      f = { key, step: 0, answers: ask.questions.map(freshAnswer), seen: new Set([0]), error: null };
      flows.set(key, f);
    }
    return f;
  }

  function answerLine(q, a) {
    const t = kindOf(q);
    const opts = optionsOf(q);
    if (t === "multi") {
      const picked = [...a.set].sort((x, y) => x - y);
      const said = picked.map((j) => opts[j] && opts[j].label).filter(Boolean);
      const own = a.own.trim();
      if (own) said.push(own);
      const rec = Array.isArray(q.recommended_set) && !own && picked.join(",") === [...q.recommended_set].sort((x, y) => x - y).join(",");
      return { said: said.length ? said.join(", ") : "none", rec };
    }
    if (t === "confirm") return a.pick == null ? { said: NO_ANSWER } : { said: a.pick === 0 ? "Yes" : "No", rec: a.pick === q.recommended };
    if (t === "output") {
      const text = a.text.replace(/^(\s*\n)+/, "").replace(/\s+$/, "");
      return text ? { said: text, block: true } : { said: NO_ANSWER };
    }
    if (t === "text") {
      const text = a.text.trim();
      return { said: text || NO_ANSWER, rec: !!text && text === String(q.default || "").trim() };
    }
    if (a.mine) return { said: a.own.trim() || NO_ANSWER };
    const o = opts[a.pick];
    return o ? { said: o.label, rec: a.pick === q.recommended } : { said: NO_ANSWER };
  }

  function fenced(text) {
    const runs = text.match(/`{3,}/g) || [];
    const bar = "`".repeat(Math.max(3, ...runs.map((r) => r.length + 1)));
    return `${bar}\n${text}\n${bar}`;
  }

  function questionsReply(ask, f, note) {
    const said = ask.questions.map((q, i) => {
      const label = `${i + 1}. ${q.theme || q.text}:`;
      const { said: text, rec, block } = answerLine(q, f.answers[i]);
      if (block) return `${label}\n${fenced(text)}`;
      if (text.includes("\n")) return `${label}\n${text}`;
      return `${label} ${text}${rec ? " (recommended)" : ""}`;
    });
    const extra = String(note || "").trim();
    if (extra) said.push(`Note: ${extra}`);
    return said.join("\n");
  }

  const FIELD = {
    plain: { type: "text" },
    email: { type: "email", inputMode: "email", autocomplete: "email", spellcheck: false, autocapitalize: "off" },
    url: { type: "url", inputMode: "url", spellcheck: false, autocapitalize: "off" },
    phone: { type: "tel", inputMode: "tel", autocomplete: "tel" },
    number: { type: "number", inputMode: "decimal", step: "any" },
    date: { type: "date" },
    path: { type: "text", spellcheck: false, autocapitalize: "off", autocomplete: "off" },
  };

  function problem(q, a, field) {
    if (kindOf(q) !== "text") return null;
    const format = q.format || "plain";
    if (field && field.validity && field.validity.badInput) return format === "number" ? "Enter a number, like 42 or 3.5." : format === "date" ? "Enter a full date." : "Check this value.";
    const v = a.text.trim();
    if (!v) return null;
    if (format === "email" && !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(v)) return "Enter an email address, like name@example.com.";
    if (format === "url" && !/^[a-z][a-z0-9+.-]*:\/\/\S+$/i.test(v)) return "Enter a full URL, starting with https://.";
    if (format === "phone" && (!/^\+?[\d\s().-]+$/.test(v) || v.replace(/\D/g, "").length < 6)) return "Enter a phone number: digits, spaces and + ( ) - only.";
    if (format === "number" && !Number.isFinite(Number(v))) return "Enter a number, like 42 or 3.5.";
    if (format === "date" && !/^\d{4}-\d{2}-\d{2}$/.test(v)) return "Enter a full date.";
    return null;
  }

  function commandBlock(command) {
    return el(
      "div",
      { className: "attn-cmd" },
      el("pre", { textContent: command }),
      el("button", {
        type: "button",
        className: "slab ghost attn-copy",
        textContent: "Copy",
        title: "Copy the command; run it, then paste its output",
        onclick: async () => {
          const ok = await ctx.copyText(command);
          ctx.toast(ok ? "Command copied" : "Could not copy", { tone: ok ? "" : "bad" });
        },
      }),
    );
  }

  function replyArea(props) {
    return el("textarea", {
      rows: 1,
      ...props,
      className: `attn-reply-input${props.className ? ` ${props.className}` : ""}`,
      onkeydown: (event) => {
        if (event.key !== "Enter" || event.shiftKey || event.isComposing || event.altKey) return;
        event.preventDefault();
        event.stopPropagation();
        const form = event.target.closest("form");
        if (form) form.requestSubmit();
        else if (props.onenter) props.onenter(event);
      },
    });
  }

  function contextBox(id, text) {
    const long = text.length > 700 || text.split("\n").length > 10;
    const open = !long || contextOpen.has(id);
    return el(
      "div",
      { className: "attn-context-wrap" },
      el("div", { className: `attn-context md${open ? "" : " clipped"}`, tabIndex: 0 }, markdown(text)),
      long
        ? el("button", {
            type: "button",
            className: "text-btn attn-more",
            textContent: open ? "Less" : "More",
            "aria-expanded": String(open),
            onclick: () => {
              if (contextOpen.has(id)) contextOpen.delete(id);
              else contextOpen.add(id);
              redraw();
            },
          })
        : null,
    );
  }

  function refocus(root, selector) {
    if (!root || !root.isConnected) return;
    const target = (selector && root.querySelector(selector)) || root;
    target.focus({ preventScroll: true });
    root.scrollIntoView({ block: "nearest" });
  }

  function stepFocus(q) {
    const t = kindOf(q);
    return t === "text" || t === "output" ? ".attn-field" : null;
  }

  function go(ask, f, k, root) {
    f.error = null;
    f.step = k;
    f.seen.add(k);
    redraw();
    const q = ask.questions[k];
    refocus(root, q && !window.matchMedia("(pointer: coarse)").matches ? stepFocus(q) : null);
  }

  function invalid(ask, f, root) {
    for (let i = 0; i < ask.questions.length; i++) {
      const field = i === f.step && root ? root.querySelector(".attn-field") : null;
      const bad = problem(ask.questions[i], f.answers[i], field);
      if (bad) return { i, bad };
    }
    return null;
  }

  function sendFlow(session, ask, f, root) {
    const wrong = invalid(ask, f, root);
    if (wrong) {
      f.step = wrong.i;
      f.error = wrong.bad;
      redraw();
      refocus(root, ".attn-field");
      return;
    }
    reply(session, questionsReply(ask, f, noted(ask) ? drafts.get(f.key) : ""), root);
  }

  function next(session, ask, f, root) {
    const n = ask.questions.length;
    if (f.step < n) {
      const bad = problem(ask.questions[f.step], f.answers[f.step], root && root.querySelector(".attn-field"));
      if (bad) {
        f.error = bad;
        redraw();
        refocus(root, ".attn-field");
        return;
      }
    }
    if (n === 1 || f.step >= n) sendFlow(session, ask, f, root);
    else go(ask, f, f.step + 1, root);
  }

  function takeAll(session, ask, f, root) {
    ask.questions.forEach((q, i) => {
      if (hasRecommendation(q)) f.answers[i] = freshAnswer(q);
    });
    const open = ask.questions.findIndex((q, i) => !answered(q, f.answers[i]));
    if (open < 0) {
      sendFlow(session, ask, f, root);
      return;
    }
    go(ask, f, open, root);
    f.error = "Recommended answers are in; this one has none, so it needs you.";
    redraw();
  }

  function choose(session, ask, f, i, j, root, advance) {
    const q = ask.questions[i];
    const a = f.answers[i];
    const t = kindOf(q);
    if (t === "multi") {
      a.set = a.set.includes(j) ? a.set.filter((x) => x !== j) : [...a.set, j];
      redraw();
      return;
    }
    a.pick = j;
    a.mine = false;
    f.error = null;
    if (advance && ask.questions.length > 1) next(session, ask, f, root);
    else redraw();
  }

  function choiceRows(session, ask, f, i) {
    const q = ask.questions[i];
    const a = f.answers[i];
    const multi = kindOf(q) === "multi";
    const opts = optionsOf(q);
    const name = `nq-${f.key}-${i}`;
    const recs = multi ? q.recommended_set || [] : [q.recommended];
    const rows = opts.map((o, j) =>
      el(
        "label",
        { className: "pm-choice sp-choice attn-choice", dataset: { row: String(j) } },
        el("input", {
          type: multi ? "checkbox" : "radio",
          name,
          checked: multi ? a.set.includes(j) : !a.mine && a.pick === j,
          onchange: (event) => choose(session, ask, f, i, j, event.target.closest(".attn-flow"), false),
        }),
        el(
          "span",
          { className: "sp-opt" },
          el("b", {}, o.label, recs.includes(j) ? el("span", { className: "sp-rec", textContent: "recommended" }) : null),
          o.detail ? el("small", { textContent: o.detail }) : null,
        ),
        keyOf(j) ? el("kbd", { className: "attn-key", textContent: keyOf(j) }) : null,
      ),
    );
    const own = el("input", {
      type: "text",
      className: "sp-owntext attn-own-text",
      placeholder: "Something else",
      "aria-label": `Something else for ${q.theme || q.text}`,
      value: a.own,
      onfocus: (event) => {
        if (multi || a.mine) return;
        a.mine = true;
        const radio = event.target.closest(".sp-own").querySelector("input[type=radio]");
        if (radio) radio.checked = true;
      },
      oninput: (event) => {
        a.own = event.target.value;
        if (multi) event.target.closest(".sp-own").querySelector("input[type=checkbox]").checked = !!a.own.trim();
      },
    });
    rows.push(
      el(
        "label",
        { className: "pm-choice sp-choice sp-own attn-choice" },
        el("input", {
          type: multi ? "checkbox" : "radio",
          name,
          tabIndex: -1,
          "aria-label": "Something else",
          checked: multi ? !!a.own.trim() : a.mine,
          onchange: (event) => {
            const text = event.target.closest(".sp-own").querySelector(".sp-owntext");
            if (multi && !event.target.checked) {
              a.own = "";
              text.value = "";
              return;
            }
            a.mine = !multi;
            text.focus();
          },
        }),
        own,
        keyOf(opts.length) ? el("kbd", { className: "attn-key", textContent: keyOf(opts.length) }) : null,
      ),
    );
    return el("div", { className: "pm-choices attn-choices", role: multi ? "group" : "radiogroup", "aria-label": q.theme || q.text }, rows);
  }

  function confirmButtons(session, ask, f, i) {
    const q = ask.questions[i];
    const a = f.answers[i];
    return el(
      "div",
      { className: "attn-big-row", role: "radiogroup", "aria-label": q.theme || q.text },
      ["Yes", "No"].map((word, j) =>
        el(
          "button",
          {
            type: "button",
            role: "radio",
            className: `slab attn-big${a.pick === j ? " picked" : " ghost"}`,
            "aria-checked": String(a.pick === j),
            onclick: (event) => {
              const root = event.currentTarget.closest(".attn-flow");
              a.pick = j;
              f.error = null;
              next(session, ask, f, root);
            },
          },
          el("b", { textContent: word }),
          q.recommended === j ? el("span", { className: "sp-rec", textContent: "recommended" }) : null,
          el("kbd", { className: "attn-key", textContent: j ? "N" : "Y" }),
        ),
      ),
    );
  }

  function textField(f, i, q) {
    const a = f.answers[i];
    const format = q.format || "plain";
    const common = {
      className: `attn-field${format === "path" ? " mono" : ""}`,
      placeholder: q.placeholder || "",
      value: a.text,
      "aria-label": q.theme || q.text,
      "aria-invalid": f.error && f.step === i ? "true" : undefined,
      oninput: (event) => {
        a.text = event.target.value;
        if (f.error) {
          f.error = null;
          const err = event.target.closest(".attn-flow").querySelector(".attn-step-err");
          if (err) err.remove();
          event.target.removeAttribute("aria-invalid");
        }
      },
    };
    if (format === "long") return el("textarea", { ...common, rows: 4 });
    return el("input", { ...(FIELD[format] || FIELD.plain), ...common });
  }

  function questionBody(session, ask, f, i) {
    const q = ask.questions[i];
    const t = kindOf(q);
    const a = f.answers[i];
    let input;
    if (t === "multi" || t === "choice") input = choiceRows(session, ask, f, i);
    else if (t === "confirm") input = confirmButtons(session, ask, f, i);
    else if (t === "text") input = textField(f, i, q);
    else
      input = [
        q.command ? commandBlock(q.command) : null,
        el("textarea", {
          className: "attn-field attn-paste mono",
          rows: 6,
          spellcheck: false,
          placeholder: q.placeholder || "Paste the output here",
          "aria-label": q.theme || q.text,
          value: a.text,
          oninput: (event) => (a.text = event.target.value),
        }),
      ];
    return el(
      "div",
      { className: `attn-q attn-q-${t}`, dataset: { id: `q:${f.key}:${i}` } },
      el("p", { className: "attn-q-head" }, ask.questions.length > 1 ? el("span", { className: "attn-q-n", textContent: String(i + 1) }) : null, el("b", { textContent: q.theme || q.text })),
      q.theme ? el("div", { className: "attn-q-text md" }, markdown(q.text)) : null,
      q.why ? el("p", { className: "attn-q-why", textContent: q.why }) : null,
      t === "multi" ? el("p", { className: "attn-q-hint", textContent: "Pick any" }) : null,
      input,
      t === "text" && (q.format || "plain") === "long" ? el("p", { className: "attn-q-hint", textContent: "Ctrl+Enter for next" }) : null,
    );
  }

  function reviewBody(session, ask, f) {
    return [
      el(
        "ol",
        { className: "attn-review" },
        ask.questions.map((q, i) => {
          const { said, rec, block } = answerLine(q, f.answers[i]);
          return el(
            "li",
            {},
            el(
              "button",
              {
                type: "button",
                className: "attn-review-row",
                title: "Change this answer",
                onclick: (event) => go(ask, f, i, event.currentTarget.closest(".attn-flow")),
              },
              el("span", { className: "attn-q-n", textContent: String(i + 1) }),
              el("span", { className: "attn-review-label", textContent: q.theme || q.text }),
              el(
                "span",
                { className: `attn-review-said${said === NO_ANSWER ? " none" : ""}${block ? " mono" : ""}` },
                said,
                rec ? el("span", { className: "sp-rec", textContent: "recommended" }) : null,
              ),
            ),
          );
        }),
      ),
      noteBox(session, ask, f),
    ];
  }

  function noted(ask) {
    const t = kindOf(ask.questions[0]);
    return ask.questions.length > 1 || (t !== "text" && t !== "output");
  }

  function noteBox(session, ask, f) {
    return el(
      "div",
      { className: "attn-reply attn-note" },
      replyArea({
        placeholder: "Add a note (optional)",
        "aria-label": `Note to ${session.name}`,
        value: drafts.get(f.key) || "",
        oninput: (event) => drafts.set(f.key, event.target.value),
        onenter: (event) => sendFlow(session, ask, f, event.target.closest(".attn-flow")),
      }),
    );
  }

  function flowKeys(event, session, ask, f) {
    if (event.altKey || ((event.ctrlKey || event.metaKey) && event.key !== "Enter")) return;
    const root = event.currentTarget;
    const n = ask.questions.length;
    const target = event.target;
    const textual = target.matches("textarea, input:not([type=radio]):not([type=checkbox])");
    const done = () => {
      event.preventDefault();
      event.stopPropagation();
    };
    if (event.key === "Tab" && event.shiftKey && n > 1 && f.step > 0) {
      done();
      go(ask, f, f.step - 1, root);
      return;
    }
    if (event.key === "Enter") {
      if (target.tagName === "TEXTAREA" && !(event.ctrlKey || event.metaKey)) return;
      if (target.tagName === "BUTTON" && !(event.ctrlKey || event.metaKey)) return;
      done();
      next(session, ask, f, root);
      return;
    }
    if (event.key === "Escape" && textual) {
      done();
      root.focus({ preventScroll: true });
      return;
    }
    if (textual || event.ctrlKey || event.metaKey || f.step >= n) return;
    const q = ask.questions[f.step];
    const t = kindOf(q);
    const k = event.key.toLowerCase();
    if (t === "confirm") {
      const j = k === "y" || k === "1" ? 0 : k === "n" || k === "2" ? 1 : -1;
      if (j < 0) return;
      done();
      f.answers[f.step].pick = j;
      if (n > 1) next(session, ask, f, root);
      else redraw();
      return;
    }
    if (t !== "choice" && t !== "multi") return;
    const count = optionsOf(q).length;
    const j = /^[1-9]$/.test(k) ? Number(k) - 1 : /^[a-f]$/.test(k) ? k.charCodeAt(0) - 97 : -1;
    if (j < 0 || j > count) return;
    done();
    if (j === count) {
      const own = root.querySelector(".attn-own-text");
      if (own) own.focus();
      return;
    }
    choose(session, ask, f, f.step, j, root, true);
  }

  function flowBox(session, ask) {
    const f = flowOf(session, ask);
    const n = ask.questions.length;
    const single = n === 1;
    if (single) f.step = 0;
    const review = !single && f.step >= n;
    const anyRec = ask.questions.some(hasRecommendation);
    const take = anyRec
      ? el("button", {
          type: "button",
          className: "text-btn attn-take",
          textContent: "Take all recommended",
          title: "Use every recommended answer and send; stops on a question that has none",
          onclick: (event) => takeAll(session, ask, f, event.currentTarget.closest(".attn-flow")),
        })
      : null;
    const progress = single
      ? null
      : el(
          "div",
          { className: "sp-progress" },
          el("span", { className: "sp-pcount", textContent: review ? `Review ${n} answers` : `Question ${f.step + 1} of ${n}` }),
          el(
            "span",
            { className: "sp-segs" },
            ask.questions.map((q, k) =>
              el("button", {
                type: "button",
                className: `sp-seg${f.seen.has(k) && answered(q, f.answers[k]) ? " done" : ""}${k === f.step ? " on" : ""}`,
                title: q.theme || q.text,
                "aria-label": `Question ${k + 1}: ${q.theme || q.text}`,
                onclick: (event) => go(ask, f, k, event.currentTarget.closest(".attn-flow")),
              }),
            ),
            el("button", {
              type: "button",
              className: `sp-seg attn-seg-review${review ? " on" : ""}`,
              title: "Review and send",
              "aria-label": "Review and send",
              onclick: (event) => go(ask, f, n, event.currentTarget.closest(".attn-flow")),
            }),
          ),
        );
    const t = review ? null : kindOf(ask.questions[f.step]);
    const sendLabel = single ? "Send" : "Send answers";
    const nav = el(
      "div",
      { className: "attn-flow-nav" },
      !single && f.step > 0
        ? el("button", { type: "button", className: "slab ghost attn-back", textContent: "Back", title: "Previous question (Shift+Tab)", onclick: (event) => go(ask, f, f.step - 1, event.currentTarget.closest(".attn-flow")) })
        : null,
      take,
      el("span", { className: "sp-spacer" }),
      single && t === "confirm"
        ? null
        : el("button", {
            type: "button",
            className: `slab ${review || single ? "attn-send" : "attn-step-next"}`,
            textContent: review || single ? sendLabel : "Next",
            title: review || single ? "Send every answer in one reply (Enter)" : "Next question (Enter)",
            onclick: (event) => next(session, ask, f, event.currentTarget.closest(".attn-flow")),
          }),
    );
    return el(
      "section",
      {
        className: `attn-flow${single ? " single" : ""}`,
        dataset: { id: `flow:${f.key}` },
        tabIndex: -1,
        "aria-label": single ? "Question" : `Questions from ${session.name}`,
        onkeydown: (event) => flowKeys(event, session, ask, f),
      },
      progress,
      review ? reviewBody(session, ask, f) : questionBody(session, ask, f, f.step),
      f.error ? el("p", { className: "attn-step-err", role: "alert", textContent: f.error }) : null,
      single && t !== "text" && t !== "output" ? noteBox(session, ask, f) : null,
      nav,
    );
  }

  function approvalBox(session, ask) {
    const opts = (ask.options || []).length ? ask.options : ["Approve", "Reject"];
    const rec = (ask.recommendation || "").trim();
    return el(
      "div",
      { className: "attn-big-row attn-approve" },
      opts.map((option) => {
        const on = !!rec && option.trim() === rec;
        return el(
          "button",
          { type: "button", className: `slab attn-big${on ? " picked" : " ghost"}`, title: `Reply "${option}"`, onclick: () => reply(session, option) },
          el("b", { textContent: option }),
          on ? el("span", { className: "sp-rec", textContent: "recommended" }) : null,
        );
      }),
    );
  }

  function askBox(session, ask) {
    const asked = !!(ask.questions && ask.questions.length);
    const approval = !asked && ask.kind !== "handoff" && (ask.hold === "awaiting_approval" || (ask.kind === "decide" && (ask.options || []).length === 2));
    const id = `ask:${session.id}:${ask.since}`;
    const recommended = (ask.recommendation || "").trim();
    const shownRec = approval && (ask.options || []).some((o) => o.trim() === recommended);
    const field = replyArea({
      placeholder: asked ? "Add a note (optional)" : ask.kind === "run" ? "Paste the output, or reply" : approval ? "Or say something else" : "Reply",
      "aria-label": `Reply to ${session.name}`,
      className: ask.kind === "run" ? "mono" : "",
      value: drafts.get(`${session.id}:${ask.since}`) || "",
      oninput: (event) => drafts.set(`${session.id}:${ask.since}`, event.target.value),
    });
    const form = asked
      ? null
      : el(
          "form",
          {
            className: "attn-reply",
            onsubmit: (event) => {
              event.preventDefault();
              const live = event.currentTarget;
              const input = live.querySelector(".attn-reply-input");
              reply(session, input ? input.value : field.value, live);
            },
          },
          field,
          el("button", { type: "submit", className: "slab attn-send", textContent: "Send", title: "Send the reply (Enter; Shift+Enter for a new line)" }),
        );
    const aboutSession = ask.about
      ? state.sessions.find((s) => s.id === ask.about || s.name === ask.about)
      : null;
    return box("attn-ask",
      el("div", { className: "attn-question md" }, markdown(ask.text)),
      ask.about
        ? el(
            "p",
            { className: "attn-about" },
            "about ",
            aboutSession
              ? el("button", {
                  type: "button",
                  className: "attn-about-link",
                  textContent: aboutSession.name,
                  title: `Open ${aboutSession.name}`,
                  onclick: () => openSession(aboutSession.id),
                })
              : el("b", { textContent: ask.about }),
          )
        : null,
      ask.context ? contextBox(id, ask.context) : null,
      recommended && !asked && !shownRec ? el("p", { className: "attn-rec" }, "Recommended: ", el("b", { textContent: recommended })) : null,
      (() => {
        const previous = previousByHold.get(id);
        return previousLine(previous, () => reply(session, previous.answer));
      })(),
      ask.command ? commandBlock(ask.command) : null,
      ask.kind === "handoff" && ask.prompt ? handoffBox(session, ask) : null,
      approval ? approvalBox(session, ask) : null,
      asked ? flowBox(session, ask) : null,
      form,
      el(
        "div",
        { className: "attn-options" },
        approval
          ? null
          : (ask.options || []).map((option) =>
              el("button", {
                type: "button",
                className: `chip attn-option${recommended && option.trim() === recommended ? " recommended" : ""}`,
                textContent: option,
                title: `Reply "${option}"`,
                onclick: () => reply(session, option),
              }),
            ),
        laterButton([id]),
      ),
    );
  }

  function row({ session, agent, ask }) {
    const active = state.attached === session.id;
    const look = ctx.statusLook ? ctx.statusLook(session) : { dot: ask ? "asking" : agent.state };
    return el(
      "li",
      { dataset: { id: `need:${session.id}` } },
      el(
        "button",
        {
          type: "button",
          className: `attn-row ${ask ? "asking" : agent.state}${active ? " active" : ""}`,
          dataset: { id: session.id },
          "aria-current": active ? "true" : undefined,
          onclick: () => openSession(session.id),
          onmouseenter: (event) => ctx.inspect && ctx.inspect.hover(session.id, event.currentTarget),
          onmouseleave: () => ctx.inspect && ctx.inspect.leave(),
          onkeydown: (event) => {
            if ((event.key === "i" || event.key === "I") && ctx.inspect) {
              event.preventDefault();
              ctx.inspect.toggle(session.id, event.currentTarget);
            }
          },
        },
        el("span", { className: "glyph state" }, el("span", { className: `dot ${look.dot}`, "aria-hidden": "true" })),
        el(
          "span",
          { className: "attn-text" },
          el("span", { className: "attn-line" }, el("b", { className: "attn-name", textContent: session.name })),
          el("span", {
            className: "attn-detail",
            title: ask ? ask.text : agent.detail || "",
          }, needLine(session, agent, ask)),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: `attn-status ${ask ? "asking" : agent.state}`, textContent: ask ? ASK_WORD[ask.kind] || "asks" : agent.state }),
          el("span", { className: "attn-age", textContent: age(ask ? new Date(ask.since).toISOString() : agent.since) }),
        ),
      ),
      ask ? askBox(session, ask) : null,
    );
  }

  let finishedOpen = false;
  function finishedRows(done) {
    if (!done.length) return [];
    const names = done.map((e) => e.session.name).join(", ");
    return [
      el("li", { dataset: { id: "finished" } },
        el("button", {
          type: "button",
          className: "attn-finished",
          "aria-expanded": String(finishedOpen),
          title: finishedOpen ? "Fold the finished turns" : `Finished, not looked at yet: ${names}`,
          onclick: () => {
            finishedOpen = !finishedOpen;
            if (ctx.rerender) ctx.rerender();
            else render();
          },
        },
        el("span", { className: "dot agent-done", "aria-hidden": "true" }),
        el("b", { textContent: `${done.length} finished` }),
        el("span", { className: "attn-finished-names", textContent: finishedOpen ? "" : names }))),
      ...(finishedOpen ? done.map((e) => row(e)) : []),
    ];
  }

  function flywheelRow({ folder, label, alert, count }) {
    return el(
      "li",
      {},
      el(
        "button",
        {
          type: "button",
          className: `attn-row fw ${alert.kind}`,
          onclick: () => flywheel.open(folder),
          title: count > 1
            ? `${label}: ${alert.detail}. Open its Flywheel panel.`
            : `${alert.subject} in ${label}: ${alert.detail}`,
        },
        el("span", { className: "glyph fw" }, icon("wheel")),
        el(
          "span",
          { className: "attn-text" },
          el(
            "span",
            { className: "attn-line" },
            el("b", { className: "attn-name", textContent: alert.subject }),
            el("span", { className: "attn-ws", textContent: label }),
          ),
          el("span", { className: "attn-detail", textContent: alert.detail }),
        ),
        el(
          "span",
          { className: "attn-meta" },
          el("span", { className: `attn-status fw ${alert.kind}`, textContent: alert.kind }),
        ),
      ),
    );
  }

  let held = false;
  let shown = new Set();
  let pendingCount = 0;
  const typing = () => !!(document.activeElement && document.activeElement.closest(".attn-reply"));
  document.addEventListener("focusout", (event) => {
    if (!held || !event.target.closest || !event.target.closest(".attn-reply")) return;
    setTimeout(() => {
      if (held && !typing()) {
        held = false;
        if (ctx.rerender) ctx.rerender();
        else render();
      }
    }, 0);
  });

  function render() {
    if (typing()) {
      held = true;
      return;
    }
    held = false;
    const all = entries();
    const passed = handoffEntries();
    const allStarts = startEntries();
    const allEnds = endEntries();
    refreshHolds(
      [
        ...all.filter((e) => e.level < 2).map((e) => `${e.session.id}:${e.ask ? e.ask.since : e.agent.since}`),
        ...allStarts.map((e) => e.start.id),
        ...allEnds.map((e) => e.end.id),
        ...state.sessions.flatMap((s) => ((s.leases && s.leases.stuck) || []).map((x) => x.lease.id)),
        ...state.sessions.flatMap((s) => s.lapsed || []),
        flywheel ? flywheel.attention().length : 0,
        ctx.specSignature ? ctx.specSignature() : "",
      ].join(","),
    );
    const inGroup = grouped();
    const asleep = snoozedIds();
    const away = (id) => inGroup.ids.has(id) || asleep.has(id);
    const list = all.filter((e) =>
      e.level === 0 ? !inGroup.blocked.has(e.session.id) : e.level === 1 ? !away(`ask:${e.session.id}:${e.ask.since}`) : true,
    );
    const starts = allStarts.filter((e) => !away(`start:${e.session.id}:${e.start.id}`));
    const ends = allEnds.filter((e) => !away(`end:${e.session.id}:${e.end.id}`));
    const groups = holdGroups;
    shown = new Set(list.map((e) => e.session.id));
    for (const g of groups) for (const h of g.holds) if (h.session && !/^(start|end):/.test(h.id)) shown.add(h.session);
    pendingCount = leaseHolds.length + passed.length + starts.length + ends.length + groups.reduce((n, g) => n + g.holds.filter((h) => /^(start|end):/.test(h.id)).length, 0);
    const loop = flywheel ? flywheel.attention() : [];
    const graded = fanout ? fanout.attention() : [];
    const queues = ctx.queue ? ctx.queue().attention() : [];
    const any = leaseHolds.length || specHolds.length || groups.length || list.length || passed.length || starts.length || ends.length || loop.length || graded.length || queues.length || snoozedHolds.length;
    const roots = [[$("#attention"), "side"], [$("#empty-attention"), "queue"]];
    if (queueSheet.open) roots.push([queueBody, "queue"]);
    for (const [root, as] of roots) {
      if (!root) continue;
      mode = as;
      root.hidden = !any && as === "side";
      morph(
        root,
        any
          ? content(list, passed, starts, ends, loop, graded, queues, groups, leaseHolds, specHolds)
          : as === "queue"
            ? [el("p", { className: "attn-caught-up", textContent: "All caught up: nothing waits on you." })]
            : [],
      );
    }
    const asked = new Set(list.filter((e) => e.ask).map((e) => `${e.session.id}:${e.ask.since}`));
    for (const key of flows.keys()) if (!asked.has(key)) flows.delete(key);
    mode = "dock";
    renderDock(list, passed, starts, ends);
    mode = "side";
  }

  const dockShut = new Set();
  let dockKeys = [];
  function dockItems(list, passed, starts, ends) {
    const id = state.attached;
    if (!id) return [];
    return [
      ...list.filter((e) => e.level === 1 && e.session.id === id).map((e) => ({ key: `ask:${id}:${e.ask.since}`, node: () => row(e) })),
      ...passed.filter((e) => e.session.id === id).map((e) => ({ key: `handoff:${e.handoff.id}`, node: () => handoffRow(e) })),
      ...starts.filter((e) => e.session.id === id).map((e) => ({ key: `start:${e.start.id}`, node: () => startRow(e) })),
      ...ends.filter((e) => e.session.id === id).map((e) => ({ key: `end:${e.end.id}`, node: () => endRow(e) })),
    ];
  }

  function nextUp(list, passed, starts, ends) {
    const id = state.attached;
    const waiting = [
      ...list.filter((e) => e.level < 2).map((e) => ({ session: e.session, what: e.ask ? e.ask.text : needText(e) })),
      ...passed.map((e) => ({ session: e.session, what: "hand off to a new session" })),
      ...starts.map((e) => ({ session: e.session, what: `start ${e.start.name || "a session"}` })),
      ...ends.map((e) => ({ session: e.session, what: `end ${e.end.name || "a session"}` })),
    ].filter((w) => w.session.id !== id);
    return { first: waiting[0] || null, count: waiting.length };
  }

  const needText = (e) => {
    const snap = ctx.telemetryOf ? ctx.telemetryOf(e.session.id) : null;
    return snap && snap.blocked_tool ? `permission: ${snap.blocked_tool}` : e.agent.detail || "waits on you";
  };

  function renderDock(list, passed, starts, ends) {
    const drawer = $("#decide");
    if (!drawer) return;
    const items = dockItems(list, passed, starts, ends);
    const pill = $("#decide-toggle");
    pill.hidden = !items.length;
    $("#decide-count").textContent = items.length > 1 ? String(items.length) : "";
    $("#decide-count").hidden = items.length < 2;
    dockKeys = items.map((i) => i.key);
    if (!items.length) {
      if (!drawer.hidden) closeDock();
      return;
    }
    const otherOpen = [...document.querySelectorAll("aside.commands")].some((d) => d !== drawer && !d.hidden);
    const open = drawer.hidden && !otherOpen && !document.querySelector("dialog[open]") && items.some((i) => !dockShut.has(i.key));
    if (open) drawer.hidden = false;
    pill.setAttribute("aria-pressed", String(!drawer.hidden));
    if (drawer.hidden) return;
    const session = state.sessions.find((x) => x.id === state.attached);
    $("#decide-title").textContent = session ? session.name : "";
    morph($("#decide-body"), [el("ul", { className: "attn-list" }, items.map((i) => i.node()))]);
    const next = nextUp(list, passed, starts, ends);
    const foot = $("#decide-next");
    foot.hidden = !next.first;
    if (next.first) {
      morph(foot, [
        el("button", {
          type: "button",
          className: "decide-next-btn",
          title: `Open ${next.first.session.name}`,
          onclick: () => openSession(next.first.session.id),
        }, el("span", { className: "decide-next-k", textContent: "next" }), el("b", { textContent: next.first.session.name }), el("span", { className: "decide-next-what", textContent: next.first.what })),
        next.count > 1 ? el("button", { type: "button", className: "text-btn", textContent: `all ${next.count + items.length}`, title: "Everything that needs you", onclick: () => openQueue() }) : null,
      ]);
    }
  }

  function openDock() {
    const drawer = $("#decide");
    if (!drawer) return;
    if (ctx.onOpen) ctx.onOpen();
    for (const key of dockKeys) dockShut.delete(key);
    drawer.hidden = false;
    if (ctx.rerender) ctx.rerender();
    else render();
    drawer.focus({ preventScroll: true });
  }

  function closeDock(byYou = false) {
    const drawer = $("#decide");
    if (!drawer || drawer.hidden) return;
    if (byYou) for (const key of dockKeys) dockShut.add(key);
    drawer.hidden = true;
    $("#decide-toggle").setAttribute("aria-pressed", "false");
    if (ctx.focusTerminal && drawer.contains(document.activeElement)) ctx.focusTerminal();
  }

  function toggleDock() {
    const drawer = $("#decide");
    if (!drawer) return false;
    if (drawer.hidden) openDock();
    else closeDock(true);
    return true;
  }

  const queueBody = el("section", { className: "attention needs-queue", "aria-label": "Everything that needs you" });
  const queueSheet = el(
    "dialog",
    { className: "sheet needs-sheet", id: "dlg-needs", "aria-label": "Needs you" },
    el(
      "header",
      { className: "needs-sheet-head" },
      el("h2", { textContent: "Needs you" }),
      el("button", { type: "button", className: "icon", title: "Close (Esc)", "aria-label": "Close", onclick: () => queueSheet.close() }, icon("x")),
    ),
    queueBody,
  );
  document.body.append(queueSheet);
  queueSheet.addEventListener("click", (event) => {
    if (event.target === queueSheet) return queueSheet.close();
    const opened = event.target.closest && event.target.closest('.attn-row[data-id]:not([data-id=""])');
    if (opened) setTimeout(() => queueSheet.close(), 0);
  });

  function openQueue() {
    if (ctx.onOpen) ctx.onOpen();
    document.body.classList.remove("side-open");
    if (!queueSheet.open) queueSheet.showModal();
    if (ctx.rerender) ctx.rerender();
    else render();
    const first = queueBody.querySelector(".attn-list > li button");
    if (first) first.focus({ preventScroll: true });
  }

  function cardKeys(event) {
    if (event.key !== "j" && event.key !== "k") return;
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    if (event.target.closest && event.target.closest("input, textarea, select")) return;
    const cards = [...event.currentTarget.querySelectorAll(".attn-list > li")].filter((li) => li.querySelector("button"));
    if (!cards.length) return;
    const at = cards.findIndex((li) => li.contains(document.activeElement));
    const to = cards[Math.max(0, Math.min(cards.length - 1, at < 0 ? 0 : at + (event.key === "j" ? 1 : -1)))];
    event.preventDefault();
    to.querySelector("button").focus();
    to.scrollIntoView({ block: "nearest" });
  }
  queueBody.addEventListener("keydown", cardKeys);
  const emptyRoot = $("#empty-attention");
  if (emptyRoot) emptyRoot.addEventListener("keydown", cardKeys);
  const dockRoot = $("#decide");
  if (dockRoot) {
    dockRoot.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && !document.querySelector("dialog[open]")) {
        event.stopPropagation();
        closeDock(true);
      }
    });
  }

  function content(list, passed, starts, ends, loop, graded, queues, groups, leases = [], specs = []) {
    const blocked = list.filter((e) => e.level === 0).length;
    const asking = list.filter((e) => e.level === 1).length;
    const failed = list.filter((e) => e.level === 2 && e.agent.state === "failed").length;
    const alerts = loop.reduce((n, e) => n + (e.count || 1), 0);
    const said = [
      specs.filter((h) => !/^spec-build:/.test(h.id)).length ? `${specs.filter((h) => !/^spec-build:/.test(h.id)).length} spec${specs.filter((h) => !/^spec-build:/.test(h.id)).length === 1 ? "" : "s"} asking` : "",
      specs.filter((h) => /^spec-build:/.test(h.id)).length ? `${specs.filter((h) => /^spec-build:/.test(h.id)).length} build${specs.filter((h) => /^spec-build:/.test(h.id)).length === 1 ? "" : "s"} stopped` : "",
      leases.filter(isCred).length ? `${leases.filter(isCred).length} login${leases.filter(isCred).length === 1 ? "" : "s"} lapsed` : "",
      leases.filter((h) => !isCred(h)).length ? `${leases.filter((h) => !isCred(h)).length} lease${leases.filter((h) => !isCred(h)).length === 1 ? "" : "s"} stuck` : "",
      groups.length ? `${groups.reduce((n, g) => n + g.holds.length, 0)} in ${groups.length} group${groups.length === 1 ? "" : "s"}` : "",
      blocked ? `${blocked} blocked` : "",
      passed.length ? `${passed.length} handoff${passed.length === 1 ? "" : "s"}` : "",
      starts.length ? `${starts.length} start${starts.length === 1 ? "" : "s"}` : "",
      ends.length ? `${ends.length} end${ends.length === 1 ? "" : "s"}` : "",
      asking ? `${asking} asking` : "",
      failed ? `${failed} failed` : "",
      alerts ? `${alerts} flywheel` : "",
      graded.length ? `${graded.length} fan-out${graded.length === 1 ? "" : "s"}` : "",
      queues.length ? `${queues.length} queue${queues.length === 1 ? "" : "s"} stalled` : "",
      snoozedHolds.length ? `${snoozedHolds.length} snoozed` : "",
    ]
      .filter(Boolean)
      .join(" · ");
    return [
      el(
        "header",
        { className: "attn-head" },
        mode === "side"
          ? el("button", { type: "button", className: "attn-title attn-open", textContent: "Needs you", title: "Everything that needs you, as cards (J K to move)", onclick: () => openQueue() })
          : el("span", { className: "attn-title", textContent: "Needs you" }),
        el("span", { className: "attn-count", textContent: said, title: said }),
      ),
      el(
        "ul",
        { className: "attn-list" },
        leases.map((h) => (isCred(h) ? credRow(h) : leaseRow(h))),
        specs.map((h) => (/^spec-build:/.test(h.id) ? buildRow(h) : specRow(h))),
        groups.map((g) => groupRow(g)),
        list.filter((e) => e.level === 0).map((e) => row(e)),
        passed.map(handoffRow),
        starts.map(startRow),
        ends.map(endRow),
        list.filter((e) => e.level === 1).map((e) => row(e)),
        queues.map((s) => ctx.queue().attentionRow(s)),
        graded.map((f) => fanout.attentionRow(f)),
        list.filter((e) => e.level === 2 && e.agent.state === "failed").map((e) => row(e)),
        finishedRows(list.filter((e) => e.level === 2 && e.agent.state !== "failed")),
        loop.map(flywheelRow),
        snoozedHolds.length ? snoozedRow() : null,
      ),
    ];
  }

  setInterval(() => {
    if (document.visibilityState === "visible" && !$("#attention").hidden) {
      if (ctx.tick) ctx.tick();
      else if (ctx.rerender) ctx.rerender();
      else render();
    }
  }, 30000);

  return { render, entries, branchOf, shownIds: () => shown, handoffCount: () => pendingCount, openQueue, toggleDock, closeDock };
};
