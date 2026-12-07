// flywheel hub: the Specs view (spec 00096 M1). A second top-level view
// beside Sessions (the tabs under the brand; ` switches): type a request,
// a spec session reads the code and asks what it cannot settle
// (spec_ask), one question at a time; your answers go back to it as its
// next prompt; it writes the spec (spec_draft), shown inline; Approve
// locks and exports it. Everything shown comes from the hub: the page
// keeps only what you are looking at (which spec, which question, an open
// discussion). A session that stopped shows as one line in the header,
// with Resume. Protocol: GET/POST /api/specs, GET /api/specs/{id},
// POST /api/specs/{id}/{answer|discuss|submit|approve|resume}; the
// events socket's {type:"spec", id} says one changed.
"use strict";

window.FwHubSpecs = function (ctx) {
  const { $, morph, rawApi, store, sessionById, toast, confirm } = ctx;
  const esc = (s) => String(s ?? "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
  const svg = (n) => `<svg aria-hidden="true"><use href="#i-${n}"></use></svg>`;
  const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;

  const ui = {
    // Sessions first on every load: a restored session opens there.
    view: "sessions",
    // The spec shown: its id, `pending:<session>` (started, no question
    // yet), or null (a new spec).
    active: store.get("specs-active", null),
    list: [],
    records: new Map(),
    // Per spec: answers given here and not yet saved (qid -> answer).
    saving: new Map(),
    // Specs started from this browser whose session has not asked yet.
    pending: store.get("specs-pending", []),
    // Per spec: the question showing, spec or questions, editing answers.
    tab: {},
    pane: {},
    edit: {},
    // Per spec: the last delivery to its session that failed (its error).
    undelivered: {},
    discuss: null,
    cursor: null,
    focusThread: false,
    request: "",
    folder: null,
    busy: false,
  };

  // --- mount ------------------------------------------------------------

  const tabs = document.createElement("nav");
  tabs.className = "rv-tabs sp-switch";
  tabs.setAttribute("role", "tablist");
  tabs.setAttribute("aria-label", "Views");
  $("#side-list .list-head").after(tabs);
  const side = document.createElement("div");
  side.id = "sp-side";
  side.className = "side-scroll";
  $("#side-scroll").after(side);
  const main = document.createElement("div");
  main.id = "sp-main";
  $("#main").append(main);

  const frag = (html) => {
    const t = document.createElement("template");
    t.innerHTML = html;
    return [...t.content.childNodes];
  };
  const paint = (root, html) => morph(root, frag(html));

  // --- data -------------------------------------------------------------

  const pendingKey = (p) => `pending:${p.session}`;
  const pendingOf = (key) => ui.pending.find((p) => pendingKey(p) === key) || null;
  const savePending = () => store.set("specs-pending", ui.pending);
  const setActive = (key) => {
    ui.active = key;
    store.set("specs-active", key);
  };

  async function loadList() {
    try {
      const rows = await rawApi("GET", "/api/specs");
      ui.list = Array.isArray(rows) ? rows : [];
    } catch (_) {
      return;
    }
    // A started spec's first question makes its row: the pending entry goes.
    const before = ui.pending.length;
    ui.pending = ui.pending.filter((p) => {
      const row = ui.list.find((s) => s.session === p.session);
      if (row && ui.active === pendingKey(p)) setActive(row.id);
      return !row;
    });
    if (ui.pending.length !== before) savePending();
    if (ui.active && !ui.active.startsWith("pending:") && !ui.list.some((s) => s.id === ui.active)) setActive(null);
    // A spec shown that this page has not read yet (a pending one that
    // just asked): read it.
    if (ui.active && !ui.active.startsWith("pending:") && !ui.records.has(ui.active)) loadRecord(ui.active);
    render();
    if (ctx.rerender) ctx.rerender();
  }

  async function loadRecord(id) {
    try {
      keep(id, await rawApi("GET", `/api/specs/${encodeURIComponent(id)}`));
    } catch (e) {
      if (e.status === 404) ui.records.delete(id);
      return;
    }
    render();
  }

  // Store a spec as the hub sent it, over the answers still queued to
  // save (so a reply to an earlier answer never blanks a later pick), and
  // keeping the size's landed-spec history if a verb's reply omits it.
  function keep(id, out) {
    const prev = ui.records.get(id);
    if (out.history === undefined && prev && prev.history !== undefined) out.history = prev.history;
    const queued = ui.saving.get(id);
    if (queued) {
      for (const q of out.questions || []) {
        const local = queued.get(q.qid);
        if (local) Object.assign(q, { answer: local.answer, answered_at: local.answered_at });
      }
    }
    ui.records.set(id, out);
  }

  const record = () => (ui.active && !ui.active.startsWith("pending:") ? ui.records.get(ui.active) || null : null);
  const questions = (r) => r.questions || [];
  const openBatch = (r) => (r.batches || []).find((b) => b.submitted_at == null) || null;
  const submittedAt = (r, q) => {
    const b = (r.batches || []).find((x) => x.batch === q.batch);
    return b ? b.submitted_at : null;
  };
  // The questions on the card: the open batch's, or every answered one
  // while you edit answers.
  function current(r) {
    if (ui.edit[r.spec.id]) return questions(r).filter((q) => q.answer);
    const b = openBatch(r);
    return b ? questions(r).filter((q) => q.batch === b.batch) : [];
  }
  // Answers changed since their batch was sent: what Send changes sends.
  const changed = (r) => questions(r).filter((q) => q.answer && submittedAt(r, q) != null && q.answered_at > submittedAt(r, q));
  const answerText = (q) => {
    const a = q.answer;
    if (!a) return null;
    if (a.own != null) return a.own;
    const o = (q.options || [])[a.choice];
    return o ? o.label : null;
  };
  const sourceWord = (a) => (a.source === "recommended" ? "recommended" : a.own != null ? "your words" : "you");

  function phase(r) {
    if (r.spec.state === "approved") return "approved";
    if (r.spec.state === "withdrawn") return "withdrawn";
    if (ui.edit[r.spec.id] || openBatch(r)) return "asking";
    if (r.spec.state === "ready" && r.draft) return "ready";
    return "writing";
  }
  function sessionLive(id, fallback) {
    const s = id && sessionById(id);
    if (s) return s.state === "running";
    return !!fallback;
  }
  // A spec's session gone from the list (removed) is not running either.
  const live = (r) => sessionLive(r.spec.session_id, false);
  const needsYou = (row) => row.state === "asking" && row.open > 0;

  function folderName(path) {
    const hit = (ctx.folders() || []).find((f) => f.path === path);
    return hit ? hit.workspace : String(path || "").replace(/\/+$/, "").split("/").pop();
  }

  // --- view switch --------------------------------------------------------

  function setView(view) {
    if (view === "specs" && window.matchMedia(ctx.NARROW).matches) view = "sessions";
    ui.view = view;
    document.body.classList.toggle("sp-specs", view === "specs");
    if (view === "specs") {
      loadList();
      if (ui.active && !ui.active.startsWith("pending:")) loadRecord(ui.active);
    }
    render();
  }

  function renderSwitch() {
    const asking = ui.list.filter(needsYou).length;
    const live = ctx.liveCount();
    paint(
      tabs,
      `<button type="button" role="tab" class="rv-tab${ui.view === "sessions" ? " on" : ""}" aria-selected="${ui.view === "sessions"}" data-view="sessions" title="Sessions (\` switches)">Sessions <span class="sp-n">${live}</span></button>` +
        `<button type="button" role="tab" class="rv-tab${ui.view === "specs" ? " on" : ""}" aria-selected="${ui.view === "specs"}" data-view="specs" title="Specs (\` switches)">Specs ${
          asking ? `<span class="sp-n hot" title="${plural(asking, "spec")} asking you">${asking}</span>` : `<span class="sp-n">${ui.list.length + ui.pending.length}</span>`
        }</button>`,
    );
  }

  // --- rendering ----------------------------------------------------------

  function render() {
    renderSwitch();
    if (ui.view !== "specs") return;
    renderSide();
    renderMain();
  }

  function renderSide() {
    const row = (o) =>
      `<li class="session${o.active ? " active" : ""}" data-id="sp-${esc(o.key)}" data-sp-pick="${esc(o.key)}" tabindex="0" role="button"><span class="glyph state"><span class="dot ${o.dot}"></span></span><span class="session-name">${esc(o.name)}</span><span class="session-meta"><span class="session-state">${esc(o.meta)}</span></span></li>`;
    const toRow = (s) => ({
      key: s.id,
      name: s.name,
      active: ui.active === s.id,
      dot: needsYou(s) ? "blocked" : s.state === "withdrawn" ? "idle" : s.state === "ready" || s.state === "approved" ? "agent-done" : "working",
      meta: needsYou(s) ? `${s.open} open` : s.state === "asking" ? "answered" : s.state === "ready" ? "to approve" : s.built ? "built" : s.state,
    });
    const asking = ui.list.filter(needsYou);
    const drafting = ui.list.filter((s) => !needsYou(s) && (s.state === "asking" || s.state === "writing"));
    const written = ui.list.filter((s) => s.state === "ready");
    const approved = ui.list.filter((s) => s.state === "approved");
    const withdrawn = ui.list.filter((s) => s.state === "withdrawn");
    const group = (name, n) => `<div class="list-group"><span class="list-group-name">${name}</span><span class="list-group-n">${n}</span></div>`;
    let h = "";
    if (asking.length) {
      h += `<section class="attention"><header class="attn-head"><span class="attn-title">Needs you</span><span class="attn-count">${asking.length} asking</span></header></section><ul class="sessions">${asking.map((s) => row(toRow(s))).join("")}</ul>`;
    }
    const fresh = ui.active == null ? 1 : 0;
    if (drafting.length || ui.pending.length || fresh) {
      h += group("Drafting", drafting.length + ui.pending.length + fresh) + `<ul class="sessions">`;
      if (fresh) h += row({ key: "new", name: "new spec", dot: "idle", meta: "describe it", active: true });
      h += ui.pending.map((p) => row({ key: pendingKey(p), name: p.request, dot: "working", meta: "reading", active: ui.active === pendingKey(p) })).join("");
      h += drafting.map((s) => row(toRow(s))).join("") + `</ul>`;
    }
    if (written.length) h += group("Written", written.length) + `<ul class="sessions">${written.map((s) => row(toRow(s))).join("")}</ul>`;
    if (approved.length) h += group("Approved", approved.length) + `<ul class="sessions">${approved.map((s) => row(toRow(s))).join("")}</ul>`;
    if (withdrawn.length) h += group("Withdrawn", withdrawn.length) + `<ul class="sessions">${withdrawn.map((s) => row(toRow(s))).join("")}</ul>`;
    paint(side, h);
  }

  function renderMain() {
    if (ui.active && ui.active.startsWith("pending:")) {
      const p = pendingOf(ui.active);
      if (p) return paintMain(head(folderName(p.folder), p.request, "working", "reading", pendingTrouble(p), ""), reading(p));
      setActive(null);
    }
    const r = record();
    if (!r) {
      if (ui.active) return paintMain("", `<p class="sp-request">Loading...</p>`);
      return paintMain("", newSpec(), true);
    }
    const id = r.spec.id;
    const ph = phase(r);
    const open = current(r).filter((q) => !q.answer).length;
    const [pill, label] = {
      asking: ["asking", ui.edit[id] ? "editing answers" : open ? "needs you" : "answered"],
      writing: ["working", revising(r) ? "revising" : "writing"],
      ready: ["done", "to approve"],
      approved: ["done", r.built ? "built" : "approved"],
      withdrawn: ["idle", "withdrawn"],
    }[ph];
    const showDoc = ph === "ready" || ph === "approved" || ph === "withdrawn" || revising(r) || (ui.pane[id] === "spec" && !!r.draft);
    const link =
      r.draft && (ph === "asking" || ph === "writing")
        ? showDoc
          ? `<button type="button" class="text-btn" data-sp-pane="interview">back to questions</button>`
          : `<button type="button" class="text-btn" data-sp-pane="spec">read draft v${r.draft.version}</button>`
        : "";
    const body = showDoc ? specDoc(r, ph) : ph === "asking" ? question(r) + context(r) : thinking(r) + context(r);
    paintMain(head(folderName(r.spec.folder), r.spec.name, pill, label, trouble(r, ph), link, postedBy(r.spec)), showDoc ? body : `<p class="sp-request">${esc(r.spec.request)}</p>${body}`);
  }

  function paintMain(header, body, fresh) {
    paint(main, `${header}<div class="sp-flow"><div class="sp-col${fresh ? " sp-col-new" : ""}">${body}</div></div>`);
    if (ui.focusThread) {
      ui.focusThread = false;
      const ta = main.querySelector("[data-sp-say]");
      if (ta) ta.focus();
    }
  }

  // Who posted the request; none for a spec from before posters were kept.
  function postedBy(spec) {
    if (spec.posted_by === "you") return `<span class="sp-posted">Posted by you</span>`;
    if (spec.posted_by !== "session") return "";
    const id = spec.posted_by_session;
    const name = esc(spec.posted_by_name || id);
    // The name opens the session while it exists, plain text after.
    const who = id && sessionById(id) ? `<button type="button" class="text-btn" data-sp-poster="${esc(id)}">${name}</button>` : name;
    return `<span class="sp-posted">Posted by session ${who}</span>`;
  }

  function head(ws, name, pill, label, troubleHtml, link, posted = "") {
    if (!name) return "";
    return `<header class="sp-head">
      <div class="crumbs"><span class="crumb-ws">${esc(ws)}</span><span class="crumb-session">${esc(name)}</span><span class="agent-pill ${pill}">${esc(label)}</span>${posted}</div>
      <div class="sp-head-r">${troubleHtml}${link}</div>
    </header>`;
  }

  // Session health is invisible while it is fine; one line when it is not.
  function trouble(r, ph) {
    if (ph === "approved" || ph === "withdrawn") return "";
    const failed = ui.undelivered[r.spec.id];
    if (failed) {
      return `<div class="sp-trouble"><span class="dot blocked"></span><span><b>Not delivered:</b> ${esc(failed)} Answers are saved.</span><button type="button" class="text-btn" data-sp-resume>resume</button></div>`;
    }
    if ((ph === "ready" && !ui.edit[r.spec.id]) || live(r)) return "";
    return `<div class="sp-trouble"><span class="dot blocked"></span><span><b>Session stopped.</b> Answers are saved.</span><button type="button" class="text-btn" data-sp-resume>resume</button></div>`;
  }
  function pendingTrouble(p) {
    if (sessionLive(p.session, true)) return "";
    return `<div class="sp-trouble"><span class="dot blocked"></span><span><b>Session stopped</b> before it asked anything.</span><button type="button" class="text-btn" data-sp-restart>start again</button><button type="button" class="text-btn" data-sp-drop>dismiss</button></div>`;
  }

  function newSpec() {
    const folders = ctx.folders() || [];
    if (!ui.folder || !folders.some((f) => f.path === ui.folder)) ui.folder = ctx.defaultFolder() || (folders[0] && folders[0].path) || null;
    const groups = new Map();
    for (const f of folders) {
      if (!groups.has(f.workspace)) groups.set(f.workspace, []);
      groups.get(f.workspace).push(f);
    }
    const options = [...groups]
      .map(([ws, fs]) => `<optgroup label="${esc(ws)}">${fs.map((f) => `<option value="${esc(f.path)}"${f.path === ui.folder ? " selected" : ""}>${esc(f.name)}</option>`).join("")}</optgroup>`)
      .join("");
    return `<div class="sp-new">
      <span class="sheet-kicker">new spec</span>
      <h1 class="sp-h1">What should be true when this is done?</h1>
      <p class="sheet-body">Say it in a line. A session reads the code first, settles what it can, and asks you only what changes how the result gets checked.</p>
      <label class="field"><span class="field-label">Request <span class="field-hint">Enter to start, Shift+Enter for a new line</span></span>
        <textarea id="sp-req" class="pm-custom sp-req" rows="3" placeholder="e.g. let me pin a session to the top of the sidebar">${esc(ui.request)}</textarea></label>
      ${
        folders.length
          ? `<div class="sp-row"><label class="field sp-ws"><span class="field-label">Folder</span><select id="sp-folder">${options}</select></label>
        <button type="button" class="slab" data-sp-start${ui.busy ? " disabled" : ""}>Start spec ${svg("send")}</button></div>`
          : `<p class="sp-note">Add a workspace with a folder first: the spec session works in one.</p>`
      }
    </div>`;
  }

  function reading(p) {
    return `<p class="sp-request">${esc(p.request)}</p><section class="sp-q"><h2 class="sp-qtext">Reading the code</h2><p class="sp-wait-line"><span class="agent-pill working">reading</span>The session reads what the request touches and settles what it can. Its questions show here.</p></section>`;
  }

  function thinking(r) {
    const msg = live(r) ? "Writing the spec from your answers." : "Waiting for the session. Nothing you answered is lost.";
    return `<section class="sp-q"><h2 class="sp-qtext">Thanks. That's everything for now.</h2><p class="sp-wait-line"><span class="agent-pill working">working</span>${msg} It may come back with a follow-up.</p></section>`;
  }

  function question(r) {
    const id = r.spec.id;
    const qs = current(r);
    if (!qs.length) return thinking(r);
    const editing = !!ui.edit[id];
    const i = Math.max(0, Math.min(ui.tab[id] || 0, qs.length - 1));
    ui.tab[id] = i;
    const q = qs[i];
    const a = q.answer;
    const own = !!a && a.own != null;
    const last = i === qs.length - 1;
    const segs = qs.map((x, k) => `<button type="button" class="sp-seg${x.answer ? " done" : ""}${k === i ? " on" : ""}" data-sp-tab="${k}" title="${esc(x.theme)}" aria-label="Question ${k + 1}: ${esc(x.theme)}"></button>`).join("");
    const choices = (q.options || [])
      .map(
        (o, j) =>
          `<label class="pm-choice sp-choice${ui.cursor && ui.cursor.qid === q.qid && ui.cursor.i === j ? " sp-cursor" : ""}" data-sp-row="${j}"><input type="radio" name="sp-${esc(q.qid)}" data-sp-opt="${j}"${a && !own && a.choice === j ? " checked" : ""}><span class="sp-opt"><b>${esc(o.label)}${
            j === q.recommended ? `<span class="sp-rec">recommended</span>` : ""
          }</b><small>${esc(o.detail)}</small>${o.effect ? `<span class="sp-effect"><span class="pm-kind">you see</span>${esc(o.effect)}</span>` : ""}</span></label>`,
      )
      .join("");
    const ownRow = `<label class="pm-choice sp-choice sp-own"><input type="radio" name="sp-${esc(q.qid)}" data-sp-own${own ? " checked" : ""}><input type="text" class="sp-owntext" data-sp-owntext="${esc(q.qid)}" placeholder="Something else" value="${esc(own ? a.own : "")}"></label>`;
    const count = editing ? `Answer ${i + 1} of ${qs.length}` : `${q.batch > 1 ? "Follow-up" : "Question"} ${i + 1} of ${qs.length}`;
    let finish;
    if (!last) finish = `<button type="button" class="slab" data-sp-next>Next</button>`;
    else if (editing) finish = `<button type="button" class="slab" data-sp-submit${changed(r).length ? "" : " disabled"}>Send changes</button>`;
    else finish = `<button type="button" class="slab" data-sp-submit>Send answers</button>`;
    let h = `<section class="sp-q" data-id="sp-q-${esc(q.qid)}">
      <div class="sp-progress"><span class="sp-pcount">${count}</span><span class="sp-segs">${segs}</span></div>
      <h2 class="sp-qtext">${esc(q.text)}</h2>
      <p class="sp-why">${esc(q.why)}</p>
      <div class="pm-choices">${choices}${ownRow}</div>
      <div class="sp-actions">
        ${
          editing
            ? `<button type="button" class="text-btn" data-sp-cancel>stop editing</button>`
            : `<button type="button" class="text-btn" data-sp-discuss="${esc(q.qid)}">${ui.discuss === q.qid ? "close discussion" : "discuss this question"}</button>`
        }
        <span class="sp-spacer"></span>
        ${i > 0 ? `<button type="button" class="slab ghost" data-sp-tab="${i - 1}">Back</button>` : ""}
        ${finish}
      </div>
      ${last && !editing ? `<p class="sp-note sp-endnote">Anything left unanswered uses the recommended answer.</p>` : ""}
      ${last && editing ? `<p class="sp-note sp-endnote">${changed(r).length ? `${plural(changed(r).length, "changed answer")} go to the session.` : "Change an answer to send it."}</p>` : ""}`;
    if (!editing && ui.discuss === q.qid) h += thread(q);
    return h + `</section>`;
  }

  function thread(q) {
    const msgs = q.messages || [];
    const waiting = msgs.length && msgs[msgs.length - 1].who === "you";
    return `<div class="sp-thread">
      <header><span class="field-label">Discussing this question</span></header>
      <ol>${msgs.map((m) => `<li class="sp-msg ${m.who === "you" ? "you" : "agent"}"><span class="pm-kind">${m.who === "you" ? "you" : "session"}</span><p>${esc(m.text)}</p></li>`).join("")}${
        waiting ? `<li class="sp-msg agent"><span class="pm-kind">session</span><p class="sp-typing">thinking...</p></li>` : ""
      }</ol>
      <div class="sp-say"><textarea class="pm-custom" rows="2" data-sp-say="${esc(q.qid)}" placeholder="Ask about this question, or push back. Enter to send."></textarea><button type="button" class="slab" data-sp-send="${esc(q.qid)}" aria-label="Send">${svg("send")}</button></div>
      ${
        !msgs.length
          ? `<div class="sp-starters">${["Why is that one recommended?", "What would you pick if I'm unsure?", "Neither fits; here's my situation..."].map((t) => `<button type="button" class="chip" data-sp-starter="${esc(q.qid)}">${esc(t)}</button>`).join("")}</div>`
          : ""
      }
    </div>`;
  }

  // Closed by default: what you answered before, and what the session
  // settled from the code (its draft's decisions not sourced to you).
  function context(r) {
    const shown = new Set(current(r).map((q) => q.qid));
    const done = questions(r).filter((q) => q.answer && !shown.has(q.qid));
    const settled = ((r.draft && r.draft.body && r.draft.body.decisions) || []).filter((d) => !/^(operator|you)\b/i.test(d.source || ""));
    if (!done.length && !settled.length) return "";
    const canEdit = !["approved", "withdrawn"].includes(phase(r)) && !ui.edit[r.spec.id];
    return `<details class="sp-more"${ui.openFold ? " open" : ""}><summary>Your answers and what the session settled from the code</summary>
      ${
        done.length
          ? `<ul class="sp-sum">${done
              .map((q) => `<li><span class="pm-kind">${esc(q.theme)}</span><span>${esc(q.text)}<b>${esc(answerText(q))}</b></span>${canEdit ? `<button type="button" class="text-btn" data-sp-goq="${esc(q.qid)}">change</button>` : "<span></span>"}</li>`)
              .join("")}</ul>`
          : ""
      }
      ${settled.length ? `<ul class="sp-settled">${settled.map((d) => `<li><b>${esc(d.source)}</b><span>${esc(d.text)}</span><span></span></li>`).join("")}</ul>` : ""}
    </details>`;
  }

  // A milestone, then its parts (each with its criteria and what it
  // provides to and uses from the others).
  function milestoneHtml(m) {
    const parts = (m.parts || [])
      .map((p) => {
        const io = p.interfaces || {};
        const bits = [
          (p.criteria || []).length ? esc(p.criteria.join(", ")) : "",
          (io.provides || []).length ? `provides ${esc(io.provides.join("; "))}` : "",
          (io.uses || []).length ? `uses ${esc(io.uses.join("; "))}` : "",
        ].filter(Boolean);
        return `<div class="sp-part"><b>${esc(p.name)}</b> ${esc(p.what)}${bits.length ? `<span class="sp-part-io">${bits.join(" · ")}</span>` : ""}</div>`;
      })
      .join("");
    return `<div class="sp-ms"><b>${esc(m.name)}</b> ${esc(m.what)}${m.risk ? ` <span class="sp-risk">risk: ${esc(m.risk)}</span>` : ""}${parts}</div>`;
  }

  // The tasks an approved spec was written as, and where each stands.
  // Every row is two fixed lines (its note slot is always there), and the
  // actions and actuals lines are always there too, so a task changing
  // state moves nothing.
  const TASK_STATE = {
    pending: ["idle", "waiting"],
    starting: ["asking", "needs you"],
    building: ["working", "building"],
    in_review: ["working", "in review"],
    landing: ["working", "landing"],
    landed: ["done", "landed"],
    stopped: ["failed", "stopped"],
    withdrawn: ["idle", "withdrawn"],
  };
  const sessionLink = (s) => (s ? `<button type="button" class="text-btn" data-sp-session="${esc(s.id)}">${esc(s.name)}</button> <span class="pm-kind">${esc(s.model || "default model")}</span>` : "");
  // What the review of a task's branch found, in a line.
  const reviewText = (v) => {
    const f = v.findings || {};
    const found = ["critical", "high", "medium", "low", "info"].filter((k) => f[k]).map((k) => `${f[k]} ${k}`).join(", ");
    return `review ${v.verdict}${found ? `: ${found}` : ""}`;
  };
  // The read-only reviewer of the latest draft, in one line beside Approve
  // (its findings open in a dialog, so nothing on the view moves).
  const FINDING_KIND = { already_passes: "already passes", manual_could_be_command: "manual, could be a command", not_runnable: "not runnable", wrong_fact: "wrong fact" };
  const reviewOf = (r) => (r.draft_reviews || []).filter((x) => !x.superseded).pop();
  // The latest draft's findings are with the spec session for a revised draft.
  const revising = (r) => {
    const v = reviewOf(r);
    return !!v && r.spec.state === "writing" && v.state === "done" && v.reason === "revising";
  };
  const reviewRunning = (r) => {
    const v = reviewOf(r);
    return !!v && (v.state === "starting" || v.state === "reviewing");
  };
  function findingsText(v) {
    return (v.findings || [])
      .map((f) => `${FINDING_KIND[f.kind] || f.kind}${f.criterion ? ` (${f.criterion})` : ""}: ${f.text}${f.evidence ? `\n  ${f.evidence}` : ""}`)
      .join("\n\n");
  }
  function draftReviewRow(r) {
    const v = reviewOf(r);
    let text = "no review";
    if (v && v.state === "starting") text = v.reason || "starting the reviewer";
    else if (v && v.state === "reviewing") text = "reading the draft against the code";
    else if (v && v.state === "done") text = v.verdict === "no_findings" ? "no findings" : plural((v.findings || []).length, "finding") + (revising(r) ? ", sent back for a revised draft" : "");
    else if (v && v.state === "none") text = `no review: ${v.reason || "it did not start"}`;
    const open = v && v.state === "done" && (v.findings || []).length;
    const line = open
      ? `<button type="button" class="sp-task-note sp-task-open" data-sp-review title="Read the findings">${esc(text)}</button>`
      : `<span class="sp-task-note">${esc(text)}</span>`;
    const sess = v && v.session && v.state !== "none" ? sessionLink(v.session) : "";
    return `<div class="sp-review"><span class="field-label">Draft review</span>${line}<span class="sp-task-sess">${sess}</span></div>`;
  }
  // What the cleanup kept: its kind, the task (or draft) it belonged to, why.
  function keptList(rows) {
    if (!rows || !rows.length) return "";
    const who = (x) => (x.role === "spec" ? "spec" : x.role === "draft_reviewer" ? `draft ${x.task}` : x.task || "");
    return `<section><h3 class="field-label">Kept</h3><ul class="sp-sum">${rows.map((x) => `<li><span class="pm-kind">${esc(x.kind)}</span><span><b>${esc(who(x))}</b> ${esc(x.reason)}</span><span></span></li>`).join("")}</ul></section>`;
  }

  function taskRows(r) {
    const tasks = r.tasks || [];
    if (!tasks.length) return "";
    const rows = tasks
      .map((t) => {
        const [pill, label] = TASK_STATE[t.state] || ["unknown", t.state];
        const sess = [sessionLink(t.session), sessionLink(t.reviewer)].filter(Boolean).join(" · ");
        const waits = (t.prerequisites || []).length ? ` · waits on ${t.prerequisites.length} task${t.prerequisites.length === 1 ? "" : "s"}` : "";
        const delivers = `delivers ${esc((t.checks || []).map((c) => c.id).join(", ") || "nothing named")}${waits}`;
        const note = t.reason ? `<span class="sp-risk">${esc(t.reason)}</span>` : t.review ? esc(reviewText(t.review)) : delivers;
        return `<li class="sp-task"><span class="sp-task-id">${esc(t.task_id)}</span><span class="agent-pill ${pill}">${esc(label)}</span><span class="sp-task-sess">${sess}</span>${t.reason ? `<button type="button" class="sp-task-note sp-task-open" data-sp-reason="${esc(t.task_id)}" title="Show the whole reason">${note}</button>` : `<span class="sp-task-note">${note}</span>`}</li>`;
      })
      .join("");
    const stopped = tasks.some((t) => t.state === "stopped");
    const approved = r.spec.state === "approved";
    // Withdraw: any unlanded task, but not while one lands (fw land runs to
    // its end). Reopen: only while no builder has started.
    const open = approved && !r.built && tasks.some((t) => t.state !== "landed" && t.state !== "withdrawn") && !tasks.some((t) => t.state === "landing");
    const fresh = !!r.reopenable;
    const off = (ok) => (ok && !ui.busy ? "" : " disabled");
    const actions = `<div class="sp-build-actions"><span class="sp-spacer"></span><button type="button" class="slab ghost" data-sp-reopen${off(fresh)}>Reopen</button><button type="button" class="slab ghost" data-sp-withdraw${off(open)}>Withdraw</button><button type="button" class="slab" data-sp-retry${off(approved && stopped)}>Retry</button></div>`;
    return `<section><h3 class="field-label">Build</h3><ol class="sp-tasks">${rows}</ol>${actions}${builtHtml(r)}</section>`;
  }

  // What the build took beside the estimate, and the manual criteria to
  // try, once the last task landed (the line is there, reading "--", before).
  function builtHtml(r) {
    const b = r.built;
    const est = r.draft && r.draft.body && r.draft.body.estimate;
    const took = b ? `${sessions(b.sessions)}, ${num(b.minutes)} min, ${usd(b.cost_usd)}` : "--";
    const line = `<div class="sp-actuals"><span class="field-label">Took</span> <span>${took}</span>${est ? ` <span class="pm-kind">estimate: ${typeof est === "string" ? esc(est) : `${sessions(est.sessions)}, ${num(est.hours)} h, ${usd(est.cost_usd)}`}</span>` : ""}</div>`;
    const manual = b && (b.manual || []).length
      ? `<h3 class="field-label">To try by hand</h3><ul class="sp-sum">${b.manual.map((m) => `<li><span class="pm-kind">${esc(m.id)}</span><span><b>${esc(m.text)}</b>${m.how ? ` ${esc(m.how)}` : ""}</span><span></span></li>`).join("")}</ul>`
      : "";
    return line + manual;
  }

  // The estimate: structured (or an old draft's sentence), a guess unless
  // 3+ landed specs of this size give a median of what they really took.
  const num = (n) => String(Math.round(Number(n) * 10) / 10);
  const sessions = (n) => `${num(n)} session${Number(n) === 1 ? "" : "s"}`;
  const usd = (n) => `$${Number(n) >= 10 ? Math.round(Number(n)) : Number(n).toFixed(2)}`;
  function estimateHtml(est, history) {
    const text = typeof est === "string" ? esc(est) : `about ${sessions(est.sessions)}, ${num(est.hours)} h, ${usd(est.cost_usd)}`;
    const median = history && history.median;
    if (!median) return `${text} <span class="pm-kind">guess</span>`;
    return `${text}<div>similar specs (${history.landed} landed): median ${sessions(median.sessions)}, ${num(median.minutes)} min, ${usd(median.cost_usd)}</div>`;
  }

  // Where the spec stands and whether it waits on the operator, in one line.
  function whatNow(r, ph) {
    if (ph === "withdrawn") return "Withdrawn";
    if (ph === "approved") {
      const tasks = (r.tasks || []).filter((t) => t.state !== "withdrawn");
      const n = tasks.length;
      const landed = tasks.filter((t) => t.state === "landed").length;
      if (r.built || (n && landed === n)) return `Built: ${plural(n, "task")} landed`;
      const nth = (t) => `task ${tasks.indexOf(t) + 1} of ${n}`;
      const stopped = tasks.find((t) => t.state === "stopped");
      if (stopped) return `Needs you: ${nth(stopped)} stopped (Retry or Withdraw)`;
      const starting = tasks.find((t) => t.state === "starting");
      if (starting) return `Needs you: ${nth(starting)} waits for you to allow its session to start`;
      const live = tasks.filter((t) => ["building", "in_review", "landing"].includes(t.state));
      if (live.length > 1) return `Building: ${live.length} tasks at once, ${landed} of ${n} landed; nothing needed from you`;
      const at = live[0] || tasks.find((t) => t.state !== "landed");
      if (!at) return "Approved and locked";
      const why = at.state === "building" ? at.reason || "" : "";
      const fixing = why.startsWith("sent back") ? "being fixed after its review" : why.startsWith("checks failed") ? "being fixed after its checks failed" : why === "running its checks" ? "having its checks run" : "";
      const doing = fixing || { pending: "about to start", building: "building", in_review: "in review", landing: "landing" }[at.state] || at.state;
      return `Building: ${nth(at)} ${doing}; nothing needed from you`;
    }
    if (ph === "ready") {
      const v = reviewOf(r);
      if (reviewRunning(r)) return "Ready: its review is running; wait for it or approve now";
      const found = v && v.state === "done" ? (v.findings || []).length : 0;
      return found ? `Ready: read the ${plural(found, "finding")} of its review, then approve` : "Ready for you to approve";
    }
    if (revising(r)) return `Draft v${r.draft.version}, being revised after its review; nothing needed from you`;
    return `Draft v${r.draft.version}, revised after your next answers`;
  }

  // The spec, as the session last wrote it (spec_draft).
  function specDoc(r, ph) {
    const d = (r.draft && r.draft.body) || {};
    const crit = d.criteria || [];
    const status = whatNow(r, ph);
    const list = (xs) => `<ul>${(xs || []).map((x) => `<li>${esc(x)}</li>`).join("")}</ul>`;
    const critRows = crit
      .map((c) => {
        const check = c.check || {};
        const what = c.visibility === "held-out" ? "Held-out check" : check.kind === "manual" ? "Manual check" : "Check";
        return `<li class="sp-dc"><span class="sp-doc-id">${esc(c.id)}</span><div><p class="sp-dc-text">${esc(c.text)}</p><p class="sp-dc-check">${what}: ${esc(check.how)}${c.milestone ? ` · ${esc(c.milestone)}` : ""}${c.limits ? " · limits" : ""}</p></div></li>`;
      })
      .join("");
    const decisions = d.decisions || [];
    const milestones = d.milestones || [];
    const interactions = d.interactions || [];
    const plan = [
      milestones.length ? `<dt>milestones</dt><dd>${milestones.map(milestoneHtml).join("")}</dd>` : "",
      // The mockup, then what each of its interactions maps to.
      d.mockup || interactions.length
        ? `<dt>mockup</dt><dd>${esc(d.mockup || "")}${interactions.map((x) => `<div class="sp-part">${esc(x.what)} <span class="sp-to">&rarr;</span> <b>${esc(x.criterion)}</b></div>`).join("")}</dd>`
        : "",
      d.estimate ? `<dt>estimate</dt><dd>${estimateHtml(d.estimate, r.history)}</dd>` : "",
    ].join("");
    const more =
      `<details class="sp-more"><summary>Background, decisions and milestones</summary>
        <p class="sp-p">Asked for as "${esc(r.spec.request)}". ${esc(d.background || "")}</p>
        ${decisions.length ? `<ul class="sp-sum">${decisions.map((x) => `<li><span class="pm-kind">${esc(x.source)}</span><span><b>${esc(x.text)}</b></span><span></span></li>`).join("")}</ul>` : ""}
        ${plan ? `<dl class="sp-crit-dl sp-plan">${plan}</dl>` : ""}
      </details>`;
    let foot;
    if (ph === "withdrawn") {
      foot = `<div class="sp-actions"><span class="sp-spacer"></span><button type="button" class="slab" disabled>Withdrawn</button></div>`;
    } else if (ph === "approved") {
      foot = `${r.spec.export_path ? `<p class="sp-note">Exported to <code>${esc(r.spec.export_path)}</code>.</p>` : ""}<div class="sp-actions"><span class="sp-spacer"></span><button type="button" class="slab" disabled>Approved</button></div>`;
    } else if (ph === "ready") {
      const n = r.build ? r.build.tasks : 0;
      foot = `${draftReviewRow(r)}<p class="sp-note">Approving starts a build: it locks the spec, writes it and ${n} task${n === 1 ? "" : "s"} to the project, and starts the first builder.</p>
        <div class="sp-actions"><button type="button" class="slab ghost" data-sp-edit>Edit answers</button><span class="sp-spacer"></span><button type="button" class="slab" data-sp-approve${ui.busy ? " disabled" : ""}>${reviewRunning(r) ? "Approve without the review" : "Approve spec"}</button></div>`;
    } else if (revising(r)) {
      foot = `${draftReviewRow(r)}<p class="sp-note">The spec session is answering the review in a revised draft; Approve returns when it is written.</p>`;
    } else {
      foot = `<div class="sp-actions"><span class="sp-spacer"></span><button type="button" class="slab" data-sp-pane="interview">Back to the questions</button></div>`;
    }
    return `<article class="sp-doc">
      <h1 class="sp-h1">${esc(d.name || r.spec.name)}</h1>
      <p class="sp-meta">${status} · ${crit.length} criteri${crit.length === 1 ? "on" : "a"}${d.size ? ` · size ${esc(d.size)}` : ""}${r.session && r.session.model ? ` · spec session on ${esc(r.session.model)}` : ""}</p>
      ${d.outcome ? `<section><p class="sp-doc-lead">${esc(d.outcome)}</p></section>` : ""}
      ${taskRows(r)}
      <section><h3 class="field-label">Done when</h3><ol class="sp-dcs">${critRows}</ol></section>
      <section class="sp-scope"><div><h3 class="field-label">In scope</h3>${list(d.scope_in)}</div><div><h3 class="field-label">Out of scope</h3>${list(d.scope_out)}</div></section>
      ${more}
      ${keptList(r.kept)}
      <footer class="sp-foot">${foot}</footer>
    </article>`;
  }

  // --- actions ------------------------------------------------------------

  const specPath = (r, verb) => `/api/specs/${encodeURIComponent(r.spec.id)}${verb ? `/${verb}` : ""}`;
  // Every verb answers with the spec as it now is; discuss and submit
  // also say whether the session got the prompt.
  async function act(r, verb, body, done) {
    const id = r.spec.id;
    try {
      const out = await rawApi("POST", specPath(r, verb), body);
      if (out && out.spec) keep(id, out);
      if (out && out.delivery) {
        if (out.delivery.delivered === false) ui.undelivered[id] = out.delivery.error || "the session did not take the prompt";
        else delete ui.undelivered[id];
      }
      if (verb === "resume") delete ui.undelivered[id];
      if (done) done(out);
    } catch (e) {
      toast(`Spec ${r.spec.name}: ${e.message || e}`, { timeout: 6000, tone: "bad" });
      loadRecord(id);
    }
    render();
    loadList();
  }

  // Typed own words save after a pause; leaving the question saves them
  // first, so a quick Next or Send answers never drops them.
  function flushOwn(r) {
    clearTimeout(ownTimer);
    const input = main.querySelector("[data-sp-owntext]");
    if (!input) return Promise.resolve();
    const own = input.value.trim();
    const q = questions(r).find((x) => x.qid === input.dataset.spOwntext);
    if (!q || !own || (q.answer && q.answer.own === own)) return Promise.resolve();
    q.answer = { own, source: "you" };
    q.answered_at = Math.max(Date.now(), (submittedAt(r, q) || 0) + 1);
    return save(r, q, { qid: q.qid, own });
  }

  // Answer saves run one after another, in the order given; Send waits
  // for the whole chain, so no quick answer is dropped or overtaken.
  let answering = Promise.resolve();
  function save(r, q, body) {
    const id = r.spec.id;
    if (!ui.saving.has(id)) ui.saving.set(id, new Map());
    const local = { answer: q.answer, answered_at: q.answered_at };
    ui.saving.get(id).set(q.qid, local);
    answering = answering
      .catch(() => {})
      .then(() => act(r, "answer", body))
      .finally(() => {
        const queued = ui.saving.get(id);
        if (queued && queued.get(q.qid) === local) queued.delete(q.qid);
      });
    return answering;
  }

  function pick(r, q, answer) {
    // An explicit pick wins over own words still waiting to save.
    if (answer.choice != null) clearTimeout(ownTimer);
    q.answer = { ...answer, source: "you" };
    q.answered_at = Math.max(Date.now(), (submittedAt(r, q) || 0) + 1);
    render();
    save(r, q, { qid: q.qid, ...answer });
  }

  function next(r) {
    flushOwn(r);
    ui.discuss = null;
    ui.cursor = null;
    ui.tab[r.spec.id] = Math.min((ui.tab[r.spec.id] || 0) + 1, current(r).length - 1);
    render();
  }

  async function submit(r) {
    await flushOwn(r);
    await answering;
    if (ui.edit[r.spec.id] && !changed(r).length) return;
    act(r, "submit", undefined, () => {
      ui.edit[r.spec.id] = false;
      ui.tab[r.spec.id] = 0;
      ui.discuss = null;
      ui.cursor = null;
      ui.pane[r.spec.id] = "interview";
      loadList();
    });
  }

  function say(r, qid, text) {
    const t = (text || "").trim();
    if (!t) return;
    const q = questions(r).find((x) => x.qid === qid);
    if (q) (q.messages || (q.messages = [])).push({ who: "you", text: t, at: Date.now() });
    const ta = main.querySelector(`[data-sp-say="${CSS.escape(qid)}"]`);
    if (ta) ta.value = "";
    ui.focusThread = true;
    render();
    act(r, "discuss", { qid, text: t });
  }

  async function start(request, folder) {
    const text = (request || "").trim();
    if (!text || !folder || ui.busy) return;
    ui.busy = true;
    render();
    try {
      const out = await rawApi("POST", "/api/specs", { request: text, folder });
      ui.request = "";
      if (out && out.id) {
        setActive(out.id);
        loadRecord(out.id);
      } else if (out && out.session) {
        const p = { session: out.session, request: text, folder };
        ui.pending.push(p);
        savePending();
        setActive(pendingKey(p));
      }
      loadList();
      if (ctx.refresh) ctx.refresh();
    } catch (e) {
      toast(`Spec not started: ${e.message || e}`, { timeout: 6000, tone: "bad" });
    } finally {
      ui.busy = false;
      render();
    }
  }

  function dropPending(p) {
    ui.pending = ui.pending.filter((x) => x !== p);
    savePending();
    setActive(null);
    render();
  }

  function editAt(r, qid) {
    ui.edit[r.spec.id] = true;
    ui.pane[r.spec.id] = "interview";
    const at = current(r).findIndex((q) => q.qid === qid);
    ui.tab[r.spec.id] = at < 0 ? 0 : at;
    ui.discuss = null;
    render();
    const flow = main.querySelector(".sp-flow");
    if (flow) flow.scrollTop = 0;
  }

  // --- events -------------------------------------------------------------

  tabs.addEventListener("click", (e) => {
    const b = e.target.closest("[data-view]");
    if (b) setView(b.dataset.view);
  });

  function pickRow(key) {
    if (key === "new") return;
    setActive(key);
    ui.discuss = null;
    ui.cursor = null;
    if (!key.startsWith("pending:")) loadRecord(key);
    render();
  }
  main.addEventListener("click", (e) => {
    const poster = e.target.closest("[data-sp-poster], [data-sp-session]");
    if (!poster) return;
    setView("sessions");
    window.location.hash = `session=${poster.dataset.spPoster || poster.dataset.spSession}`;
  });
  side.addEventListener("click", (e) => {
    const row = e.target.closest("[data-sp-pick]");
    if (row) pickRow(row.dataset.spPick);
  });
  side.addEventListener("keydown", (e) => {
    const row = e.target.closest("[data-sp-pick]");
    if (row && (e.key === "Enter" || e.key === " ")) {
      e.preventDefault();
      pickRow(row.dataset.spPick);
    }
  });

  // The new-session button is New spec in this view.
  $("#list-new").addEventListener(
    "click",
    (e) => {
      if (ui.view !== "specs") return;
      e.stopImmediatePropagation();
      setActive(null);
      render();
      setTimeout(() => {
        const req = $("#sp-req");
        if (req) req.focus();
      }, 0);
    },
    true,
  );

  main.addEventListener("toggle", (e) => {
    if (e.target.classList && e.target.classList.contains("sp-more") && !e.target.closest(".sp-doc")) ui.openFold = e.target.open;
  }, true);

  main.addEventListener("change", (e) => {
    if (e.target.id === "sp-folder") ui.folder = e.target.value;
  });

  let ownTimer = null;
  main.addEventListener("input", (e) => {
    const t = e.target;
    if (t.id === "sp-req") {
      ui.request = t.value;
      return;
    }
    const r = record();
    if (!r || !t.dataset.spOwntext) return;
    const q = questions(r).find((x) => x.qid === t.dataset.spOwntext);
    if (!q) return;
    const own = t.value.trim();
    const radio = t.closest(".sp-own").querySelector("[data-sp-own]");
    if (radio) radio.checked = !!own;
    clearTimeout(ownTimer);
    if (!own) return;
    ownTimer = setTimeout(() => pick(r, q, { own }), 600);
  });

  main.addEventListener("click", (e) => {
    const t = e.target.closest("button, input[type=radio]");
    if (!t || t.disabled) return;
    const ds = t.dataset;
    if ("spStart" in ds) return start(ui.request, ui.folder);
    if (ui.active && ui.active.startsWith("pending:")) {
      const p = pendingOf(ui.active);
      if (!p) return;
      if ("spRestart" in ds) {
        dropPending(p);
        start(p.request, p.folder);
      }
      if ("spDrop" in ds) dropPending(p);
      return;
    }
    const r = record();
    if (!r) return;
    const qs = current(r);
    const q = qs[ui.tab[r.spec.id] || 0];
    if (ds.spTab != null) {
      flushOwn(r);
      ui.tab[r.spec.id] = +ds.spTab;
      ui.discuss = null;
      ui.cursor = null;
      render();
    } else if (ds.spOpt != null && q) {
      pick(r, q, { choice: +ds.spOpt });
    } else if ("spOwn" in ds && q) {
      const input = main.querySelector(`[data-sp-owntext="${CSS.escape(q.qid)}"]`);
      const own = input ? input.value.trim() : "";
      if (own) pick(r, q, { own });
      else if (input) setTimeout(() => input.focus(), 0);
    } else if ("spNext" in ds) {
      next(r);
    } else if ("spSubmit" in ds) {
      submit(r);
    } else if (ds.spDiscuss) {
      ui.discuss = ui.discuss === ds.spDiscuss ? null : ds.spDiscuss;
      ui.focusThread = !!ui.discuss;
      render();
    } else if (ds.spSend) {
      const ta = main.querySelector(`[data-sp-say="${CSS.escape(ds.spSend)}"]`);
      say(r, ds.spSend, ta ? ta.value : "");
    } else if (ds.spStarter) {
      say(r, ds.spStarter, t.textContent);
    } else if (ds.spPane) {
      ui.pane[r.spec.id] = ds.spPane;
      render();
      const flow = main.querySelector(".sp-flow");
      if (flow) flow.scrollTop = 0;
    } else if ("spEdit" in ds) {
      editAt(r, null);
    } else if (ds.spGoq) {
      editAt(r, ds.spGoq);
    } else if ("spCancel" in ds) {
      ui.edit[r.spec.id] = false;
      ui.tab[r.spec.id] = 0;
      render();
    } else if ("spApprove" in ds) {
      const n = r.build ? r.build.tasks : 0;
      confirm({
        kicker: "approve",
        title: `Approve ${r.spec.name} and start its build?`,
        body: `Approving locks the spec, writes it and ${n} task${n === 1 ? "" : "s"} to the project, and starts the first builder as a session in a new worktree.`,
        ok: "Approve and build",
        tone: "plain",
      }).then((yes) => {
        if (!yes) return;
        ui.busy = true;
        render();
        return act(r, "approve", { confirm: n }, () => {
          toast(`${r.spec.name} approved: ${n} task${n === 1 ? "" : "s"} written.`);
          loadList();
        }).finally(() => {
          ui.busy = false;
          render();
        });
      });
    } else if ("spReview" in ds) {
      const v = reviewOf(r);
      if (v) confirm({ kicker: "draft review", title: `Draft v${v.version}: ${plural((v.findings || []).length, "finding")}`, body: `${v.summary ? `${v.summary}\n\n` : ""}${findingsText(v)}`, ok: "Close", tone: "plain" });
    } else if (ds.spReason) {
      const t = (r.tasks || []).find((x) => x.task_id === ds.spReason);
      if (t) confirm({ kicker: "stopped", title: `${t.task_id} stopped`, body: t.reason || "", ok: "Close", tone: "plain" });
    } else if ("spRetry" in ds) {
      act(r, "retry", undefined, () => toast(`${r.spec.name}: a fresh builder starts.`));
    } else if ("spWithdraw" in ds) {
      confirm({
        kicker: "withdraw",
        title: `Withdraw ${r.spec.name}?`,
        body: "No further task starts, a running builder is stopped (its worktree is kept), and the files of its unlanded tasks are removed. What landed stays.",
        ok: "Withdraw",
        tone: "plain",
      }).then((yes) => yes && act(r, "withdraw", undefined, () => toast(`${r.spec.name}: withdrawn.`)));
    } else if ("spReopen" in ds) {
      confirm({
        kicker: "reopen",
        title: `Reopen ${r.spec.name}?`,
        body: "It goes back to its spec session for a new draft, and its exported spec and task files are removed. Approving again writes them again. Possible only until a builder starts.",
        ok: "Reopen",
        tone: "plain",
      }).then((yes) => yes && act(r, "reopen", undefined, () => toast(`${r.spec.name}: reopened, its session writes a new draft.`)));
    } else if ("spResume" in ds) {
      act(r, "resume", undefined, () => {
        toast(`${r.spec.name}: a new session picks up from the saved answers.`);
        if (ctx.refresh) ctx.refresh();
      });
    }
  });

  function onKey(e) {
    if (e.defaultPrevented || e.ctrlKey || e.metaKey || e.altKey) return;
    const typing = e.target.closest && e.target.closest("input:not([type=radio]), textarea, select, [contenteditable]");
    if (e.key === "`" && !typing && !document.querySelector("dialog[open]")) {
      e.preventDefault();
      setView(ui.view === "specs" ? "sessions" : "specs");
      return;
    }
    if (ui.view !== "specs" || document.querySelector("dialog[open]")) return;
    if (e.target.id === "sp-req" && e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      start(ui.request, ui.folder);
      return;
    }
    const r = record();
    if (!r) return;
    if (typing) {
      if (!main.contains(e.target)) return;
      if (e.target.dataset.spSay && e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        say(r, e.target.dataset.spSay, e.target.value);
      } else if (e.target.dataset.spOwntext && e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        const last = (ui.tab[r.spec.id] || 0) >= current(r).length - 1;
        if (last) submit(r);
        else next(r);
      } else if (e.key === "Escape") {
        e.target.blur();
      }
      return;
    }
    if (e.target !== document.body && !main.contains(e.target)) return;
    if (phase(r) !== "asking" || ui.pane[r.spec.id] === "spec") return;
    const qs = current(r);
    const i = ui.tab[r.spec.id] || 0;
    const q = qs[i];
    if (!q) return;
    const opts = q.options || [];
    const k = e.key;
    if (k === "ArrowDown" || k === "ArrowUp") {
      e.preventDefault();
      const at = ui.cursor && ui.cursor.qid === q.qid ? ui.cursor.i : q.answer && q.answer.choice != null ? q.answer.choice : -1;
      const n = opts.length;
      ui.cursor = { qid: q.qid, i: k === "ArrowDown" ? (at + 1) % n : at <= 0 ? n - 1 : at - 1 };
      main.querySelectorAll(".sp-choice[data-sp-row]").forEach((l) => l.classList.toggle("sp-cursor", l.dataset.spRow === String(ui.cursor.i)));
    } else if (k === "Enter" && ui.cursor && ui.cursor.qid === q.qid) {
      e.preventDefault();
      const at = ui.cursor.i;
      ui.cursor = null;
      pick(r, q, { choice: at });
      next(r);
    } else if (k === "ArrowRight" || k === "ArrowLeft") {
      e.preventDefault();
      flushOwn(r);
      ui.tab[r.spec.id] = Math.max(0, Math.min(qs.length - 1, i + (k === "ArrowRight" ? 1 : -1)));
      ui.discuss = null;
      ui.cursor = null;
      render();
    } else if (k === "Enter") {
      e.preventDefault();
      if (i === qs.length - 1) submit(r);
      else next(r);
    } else if ((k === "d" || k === "D") && !ui.edit[r.spec.id]) {
      e.preventDefault();
      ui.discuss = ui.discuss === q.qid ? null : q.qid;
      ui.focusThread = !!ui.discuss;
      render();
    } else if (k === "Escape" && (ui.discuss || ui.cursor)) {
      ui.discuss = null;
      ui.cursor = null;
      render();
    } else {
      const n = parseInt(k, 10);
      if (n >= 1 && n <= opts.length) {
        e.preventDefault();
        pick(r, q, { choice: n - 1 });
      } else if (n === opts.length + 1) {
        e.preventDefault();
        const input = main.querySelector(`[data-sp-owntext="${CSS.escape(q.qid)}"]`);
        if (input) input.focus();
      }
    }
  }
  document.addEventListener("keydown", onKey);

  // --- public -------------------------------------------------------------

  // A spec changed on the hub (the events socket).
  function onEvent(message) {
    loadList();
    if (message.id && (ui.records.has(message.id) || ui.active === message.id)) loadRecord(message.id);
  }

  // Open one spec in the Specs view (a Needs-you row).
  function open(id) {
    setActive(id);
    ui.edit[id] = false;
    ui.pane[id] = "interview";
    loadRecord(id);
    setView("specs");
  }

  // What waits on the operator, for the Needs-you list's re-read.
  const signature = () => ui.list.map((s) => `${s.id}:${s.state}:${s.open}`).join(",");
  const nameOf = (id) => {
    const row = ui.list.find((s) => s.id === id);
    return row ? row.name : null;
  };

  // A `#spec=<id>` link opens that spec, `#specs` the view as it was
  // left; the hash is dropped once followed.
  function follow() {
    const link = /^#specs?(?:=([\w-]{1,64}))?$/.exec(window.location.hash);
    if (!link) return;
    history.replaceState(null, "", window.location.pathname);
    if (link[1]) open(link[1]);
    else setView("specs");
  }
  window.addEventListener("hashchange", follow);

  // After the boot: the list, and the view a link asks for.
  function begin() {
    loadList();
    follow();
  }

  return {
    start: begin,
    render,
    onEvent,
    open,
    show: (view) => setView(view),
    isOpen: () => ui.view === "specs",
    signature,
    nameOf,
  };
};
