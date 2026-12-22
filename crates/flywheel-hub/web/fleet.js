"use strict";

window.FwHubFleet = function (ctx) {
  const { $, el, rawApi, machines, sessionById, workspaceById, mapWorkspaces } = ctx;
  const { dollars, plural } = window.FwHubFmt;
  const parts = ctx.work.parts;

  const PAGE = 200;
  const PAGE_MAX = 1000;
  const HOURS = 24;
  const ORDER = ["blocked", "asking", "failed", "compacting", "working", "background", "done", "idle", "ended"];
  const rank = (status) => {
    const at = ORDER.indexOf(status);
    return at < 0 ? ORDER.length : at;
  };

  const ui = {
    filter: new Set(),
    sources: [],
    rows: [],
    batches: [],
    opened: new Map(),
    view: ["list", "insights", "work", "map", "velocity"].includes(localStorage.getItem("fw-fleet-view")) ? localStorage.getItem("fw-fleet-view") : "lanes",
    map: null,
    mapWorkspace: localStorage.getItem("fw-fleet-map-ws") || "",
    insights: null,
    insightHours: 168,
    velocity: null,
    velocityDays: 30,
    velocityFolder: null,
    velocitySeq: 0,
    lanes: null,
    lanesSeq: 0,
    lanesTimer: 0,
    counts: new Map(),
    copied: new Set(),
    loading: false,
    error: "",
    seq: 0,
    timer: 0,
    reload: 0,
  };

  const dialog = $("#dlg-fleet");
  const list = $("#fl-list");
  const board = $("#fl-lanes");
  const report = $("#fl-insights");
  const work = $("#fl-work");
  const mapEl = $("#fl-map");
  const velocityEl = $("#fl-velocity");

  const keyOf = (machine, snap) => `${machine || ""}|${snap.host}|${snap.session}`;
  const costOf = (snap) => (snap.usage && snap.usage.cost_usd) || 0;
  const local = () => ui.sources.find((s) => !s.machine);
  const ownHost = () => (local() && local().host) || "";

  function query(machine, offset, limit, batch) {
    const p = new URLSearchParams({ hours: String(HOURS), limit: String(limit), offset: String(offset) });
    if (ui.filter.size) p.set("status", [...ui.filter].join(","));
    if (batch) p.set("batch", batch);
    else p.set("rollup", "1");
    if (machine) p.set("host", "local");
    return `${machines.prefix(machine)}/api/telemetry/fleet?${p}`;
  }

  async function ask(machine, offset, limit) {
    if (machine && !machines.reachable(machine)) {
      return { machine, ok: false, error: machines.linkOf(machine) || "offline", sessions: [], total: 0, counts: [], fetched: 0 };
    }
    try {
      const page = await rawApi("GET", query(machine, offset, limit));
      return { machine, ok: true, host: page.host, now: page.now, sessions: page.sessions || [], total: page.total || 0, counts: page.counts || [], hosts: page.hosts || 0, batches: page.batches || [], fetched: (page.sessions || []).length };
    } catch (error) {
      if (!machine) throw error;
      return { machine, ok: false, error: error.message, sessions: [], total: 0, counts: [], fetched: 0 };
    }
  }

  const machineHosts = () => new Set(ui.sources.filter((s) => s.machine && s.ok && s.host).map((s) => s.host));

  function bump(status, sessions, cost) {
    const at = ui.counts.get(status) || { sessions: 0, cost: 0 };
    at.sessions = Math.max(0, at.sessions + sessions);
    at.cost = Math.max(0, at.cost + cost);
    ui.counts.set(status, at);
  }

  const sortRows = () => ui.rows.sort((a, b) => rank(a.snap.status) - rank(b.snap.status) || b.snap.last_ts - a.snap.last_ts || (a.key < b.key ? -1 : 1));

  function merge(pages, more) {
    if (!more) {
      ui.sources = pages.map((page) => ({ ...page, loaded: page.fetched }));
      ui.rows = [];
      ui.batches = [];
      ui.copied = new Set();
      ui.counts = new Map();
      for (const page of pages) {
        for (const count of page.counts) bump(count.status, count.sessions, count.cost_usd || 0);
      }
      const theirs = machineHosts();
      for (const page of pages) {
        for (const batch of page.batches || []) {
          if (!page.machine && theirs.has(batch.host)) continue;
          ui.batches.push({ key: `${page.machine || ""}|${batch.host}|${batch.key}`, machine: page.machine, batch });
        }
      }
      ui.batches.sort((a, b) => b.batch.last_ts - a.batch.last_ts);
      for (const key of ui.opened.keys()) {
        const row = ui.batches.find((b) => b.key === key);
        if (row) openBatch(row, true);
        else ui.opened.delete(key);
      }
    } else {
      for (const page of pages) {
        const source = ui.sources.find((s) => s.machine === page.machine);
        if (!source) continue;
        source.loaded += page.fetched;
        source.total = page.total;
        if (!page.ok) {
          source.ok = false;
          source.error = page.error;
        }
      }
    }
    const theirs = machineHosts();
    const have = new Set(ui.rows.map((r) => r.key));
    for (const page of pages) {
      for (const snap of page.sessions) {
        const key = keyOf(page.machine, snap);
        if (have.has(key)) continue;
        if (!page.machine && theirs.has(snap.host)) {
          bump(snap.status, -1, -costOf(snap));
          ui.copied.add(snap.host);
          continue;
        }
        have.add(key);
        ui.rows.push({ key, machine: page.machine, snap });
      }
    }
    sortRows();
    const mine = pages.find((page) => !page.machine);
    if (mine) parts.setClock(mine.now);
  }

  async function load(more) {
    const seq = ++ui.seq;
    ui.loading = true;
    ui.error = "";
    renderStatus();
    try {
      let pages;
      if (more) {
        pages = await Promise.all(ui.sources.filter((s) => s.ok && s.total > s.loaded).map((s) => ask(s.machine, s.loaded, PAGE)));
      } else {
        const limit = (machine) => {
          const source = ui.sources.find((s) => s.machine === machine);
          return Math.min(PAGE_MAX, Math.max(PAGE, source ? source.loaded : 0));
        };
        pages = await Promise.all([null, ...machines.names()].map((machine) => ask(machine, 0, limit(machine))));
      }
      if (seq !== ui.seq) return;
      merge(pages, more);
    } catch (error) {
      if (seq !== ui.seq) return;
      ui.error = error.message;
    } finally {
      if (seq === ui.seq) {
        ui.loading = false;
        render();
      }
    }
  }

  const hasMore = () => ui.sources.some((s) => s.ok && s.total > s.loaded);

  function reloadSoon() {
    if (ui.reload) return;
    ui.reload = setTimeout(() => {
      ui.reload = 0;
      if (dialog.open) load(false);
    }, 1500);
  }

  function knownSession(row) {
    const session = sessionById(row.snap.session);
    if (!session) return null;
    if (row.machine) return session.machine === row.machine ? session : null;
    const own = ownHost() || (ui.lanes && ui.lanes.host) || "";
    return !session.machine && row.snap.host === own ? session : null;
  }

  const cell = (name, ...lines) => el("span", { className: `fl-c fl-c-${name}` }, ...lines);
  const dash = () => el("span", { className: "fl-none", textContent: "-" });

  function who(row) {
    const snap = row.snap;
    const session = knownSession(row);
    const workspace = session && workspaceById(session.workspace_id);
    const host = row.machine || (snap.host !== ownHost() ? parts.shortHost(snap.host) : "");
    return cell(
      "who",
      el(
        "span",
        { className: "fl-line" },
        el("b", { className: "fl-name", textContent: session ? session.name : snap.label || snap.session.slice(0, 8) }),
        host ? el("span", { className: "act-machine fl-host", textContent: host, title: row.machine ? `On the machine ${row.machine}` : `Hub ${snap.host}` }) : null,
      ),
      el(
        "span",
        { className: "fl-line fl-sub" },
        snap.harness ? el("span", { className: `kind-tag ${snap.harness}`, textContent: snap.harness }) : null,
        workspace ? el("span", { className: "fl-ws", textContent: workspace.name }) : null,
        snap.model ? el("span", { className: "fl-model", textContent: snap.model, title: snap.model }) : null,
        artifactsSize(session),
      ),
      links(snap),
    );
  }

  function artifactsSize(session) {
    const size = session && session.artifacts;
    if (!size) return null;
    const bytes = window.FwHubFmt.bytes;
    return el("span", {
      className: `fl-art${size.warn ? " hot" : ""}`,
      textContent: bytes(size.bytes),
      title: `Artifacts ${bytes(size.bytes)}${size.scratch_bytes ? `, scratch ${bytes(size.scratch_bytes)}` : ""}${size.warn ? ": large; bulk data belongs in the project's own store" : ""}`,
    });
  }

  function links(snap) {
    const name = (id) => {
      const known = sessionById(id);
      return known ? known.name : id.slice(0, 8);
    };
    const bits = [];
    const l = snap.links || {};
    if (l.continues) bits.push(`continues ${name(l.continues)}`);
    if (l.captured) bits.push(l.batch ? `captured run · ${l.batch}` : "captured run");
    if (l.opened_by) bits.push(`${l.captured ? "ran under" : "opened by"} ${name(l.opened_by)}`);
    if (snap.continued_by) bits.push(`continued in ${name(snap.continued_by)}`);
    return bits.length ? el("span", { className: "fl-line fl-sub fl-links", textContent: bits.join(" · ") }) : null;
  }

  function doing(snap) {
    const tool = snap.tool;
    const text = tool ? `${tool.name}${tool.summary ? `: ${tool.summary}` : ""}` : "";
    return cell(
      "doing",
      snap.turn_title
        ? el("span", { className: "fl-line fl-title", textContent: snap.turn_title, title: snap.turn_title })
        : el("span", { className: "fl-line fl-none", textContent: snap.turns ? "-" : "no prompt yet" }),
      snap.ask
        ? el("span", { className: "fl-line fl-ask", textContent: snap.ask.text, title: snap.ask.command ? `${snap.ask.text}\n$ ${snap.ask.command}` : snap.ask.text })
        : tool ? el("span", { className: "fl-line fl-tool", textContent: text, title: text }) : null,
    );
  }

  function progress(snap) {
    const plan = snap.plan;
    if (plan && plan.total > 0) {
      return cell(
        "prog",
        el(
          "span",
          { className: "prog fl-prog", title: `The agent's ${plan.source} plan: ${plan.done} of ${plan.total} done` },
          parts.bar((plan.done / plan.total) * 100),
          el("small", { textContent: `${plan.done}/${plan.total}` }),
        ),
        el(
          "span",
          { className: "fl-line fl-sub" },
          plan.current ? el("span", { className: "fl-current", textContent: plan.current, title: plan.current }) : null,
          plan.revision > 1 ? el("span", { className: "wk-rev", textContent: `rev ${plan.revision}`, title: "Times the agent rewrote its plan" }) : null,
        ),
      );
    }
    return cell(
      "prog",
      el("span", { className: "fl-line fl-facts", textContent: plural(snap.turn_tools || 0, "call"), title: "Tool calls this turn (the agent declared no plan)" }),
      snap.subagents_total > 0
        ? el("span", { className: "fl-line fl-sub", textContent: `${snap.subagents_active || 0}/${snap.subagents_total} subagents`, title: "Subagents running / started" })
        : null,
    );
  }

  function cost(snap) {
    const rates = snap.rate || [];
    const top = rates.reduce((max, rate) => (!max || rate.used_pct > max.used_pct ? rate : max), null);
    const resets = (rate) => {
      const when = parts.resetsIn(rate);
      return `${parts.rateText(rate)}${when ? `, ${when}` : ""}`;
    };
    return cell(
      "cost",
      snap.usage
        ? el("span", { className: "fl-line fl-num", textContent: snap.usage.cost_usd == null ? "-" : dollars(snap.usage.cost_usd, snap.usage.cost_estimated), title: parts.usageTitle(snap.usage) })
        : dash(),
      top
        ? el("span", { className: `fl-line fl-sub fl-num${top.used_pct >= 85 ? " hot" : ""}`, textContent: parts.rateText(top), title: `Rate limits: ${rates.map(resets).join(" · ")}` })
        : null,
    );
  }

  function last(snap) {
    return cell(
      "last",
      el("span", { className: "fl-line fl-num", title: `Last event ${new Date(snap.last_ts).toLocaleString()}` }, parts.live(snap.last_ts, 0, true)),
      snap.errors > 0
        ? el("span", { className: "fl-line fl-sub fl-err", textContent: plural(snap.errors, "error"), title: snap.last_error || "" })
        : null,
    );
  }

  function renderRow(row) {
    const snap = row.snap;
    return el(
      "li",
      { className: `fl-item${row.batch ? " fl-run" : ""}`, dataset: { key: row.key } },
      el(
        "button",
        { type: "button", className: `fl-row ${snap.status}`, onclick: () => follow(row) },
        cell("status", parts.statusNode(snap)),
        who(row),
        doing(snap),
        progress(snap),
        cell("ctx", snap.context ? parts.contextNode(snap.context) : dash()),
        cost(snap),
        last(snap),
      ),
    );
  }

  function batchName(row) {
    const batch = row.batch;
    if (batch.label) return batch.label;
    if (batch.parent) {
      const known = sessionById(batch.parent);
      return `under ${batch.parent_name || (known ? known.name : batch.parent.slice(0, 8))}`;
    }
    return "outside the hub";
  }

  function renderBatch(row) {
    const batch = row.batch;
    const open = ui.opened.has(row.key);
    const counts = (batch.counts || []).map((c) => `${c.sessions} ${parts.lookOf(c.status).label}`).join(" · ");
    const top = (batch.counts || [])[0];
    const budget = batch.budget_usd;
    const spentPct = budget ? Math.min(100, (batch.cost_usd / budget) * 100) : 0;
    const host = row.machine || (batch.host !== ownHost() ? parts.shortHost(batch.host) : "");
    return el(
      "li",
      { className: `fl-item fl-batch${open ? " open" : ""}`, dataset: { key: row.key } },
      el(
        "button",
        {
          type: "button",
          className: `fl-row ${top ? top.status : "idle"}`,
          "aria-expanded": open ? "true" : "false",
          title: open ? "Hide its runs" : "List its runs",
          onclick: () => toggleBatch(row),
        },
        cell("status", top ? parts.statusNode({ status: top.status, since: batch.last_ts }) : dash()),
        cell(
          "who",
          el(
            "span",
            { className: "fl-line" },
            el("span", { className: "fl-caret", textContent: open ? "\u25be" : "\u25b8", "aria-hidden": "true" }),
            el("b", { className: "fl-name", textContent: batchName(row), title: batch.key }),
            host ? el("span", { className: "act-machine fl-host", textContent: host }) : null,
          ),
          el("span", { className: "fl-line fl-sub", textContent: `${plural(batch.sessions, "captured run")}` }),
        ),
        cell("doing", el("span", { className: "fl-line fl-facts", textContent: counts, title: counts })),
        cell(
          "prog",
          budget
            ? el(
                "span",
                { className: "prog fl-prog", title: `${dollars(batch.cost_usd)} of a ${dollars(budget)} budget` },
                parts.bar(spentPct, batch.over_budget),
                el("small", { className: batch.over_budget ? "fl-err" : "", textContent: `${Math.round((batch.cost_usd / budget) * 100)}%` }),
              )
            : el("span", { className: "fl-line fl-none", textContent: "no budget", title: "Its launcher set no FLYWHEEL_BATCH_BUDGET" }),
        ),
        cell("ctx", dash()),
        cell(
          "cost",
          el("span", { className: "fl-line fl-num", textContent: dollars(batch.cost_usd) }),
          budget
            ? el("span", { className: `fl-line fl-sub fl-num${batch.over_budget ? " hot" : ""}`, textContent: `of ${dollars(budget)}`, title: batch.over_budget ? `Over its ${dollars(budget)} budget` : `Its budget: ${dollars(budget)}` })
            : null,
        ),
        cell("last", el("span", { className: "fl-line fl-num", title: `Last event ${new Date(batch.last_ts).toLocaleString()}` }, parts.live(batch.last_ts, 0, true))),
      ),
    );
  }

  function batchRows(row) {
    const runs = ui.opened.get(row.key);
    if (runs === null) return [el("li", { className: "act-empty fl-run fl-tail-run", textContent: "Loading its runs..." })];
    if (!runs || !runs.length) return runs ? [el("li", { className: "act-empty fl-run", textContent: "No run in it with that status." })] : [];
    return runs.map(renderRow);
  }

  async function openBatch(row, again) {
    if (!again) ui.opened.set(row.key, null);
    const seq = ui.seq;
    try {
      const page = await rawApi("GET", query(row.machine, 0, PAGE_MAX, row.batch.key));
      if (seq !== ui.seq || !ui.opened.has(row.key)) return;
      ui.opened.set(row.key, (page.sessions || []).map((snap) => ({ key: keyOf(row.machine, snap), machine: row.machine, snap, batch: row.batch.key })));
    } catch (error) {
      if (!ui.opened.has(row.key)) return;
      ui.opened.set(row.key, []);
      ui.error = error.message;
    }
    render();
  }

  function toggleBatch(row) {
    if (ui.opened.has(row.key)) {
      ui.opened.delete(row.key);
      render();
      return;
    }
    openBatch(row, false);
    render();
  }

  async function follow(row) {
    const session = knownSession(row);
    if (session && session.live) {
      close();
      await ctx.openSession(session.id);
      ctx.openWork(session.id);
      return;
    }
    ctx.showWork({
      host: row.snap.host,
      session: row.snap.session,
      machine: row.machine,
      label: session ? session.name : row.snap.label || "",
    });
  }

  function renderFilters() {
    const shown = ORDER.filter((status) => (ui.counts.get(status) || {}).sessions > 0 || ui.filter.has(status));
    for (const status of ui.counts.keys()) {
      if (!ORDER.includes(status) && ui.counts.get(status).sessions > 0) shown.push(status);
    }
    const held = document.activeElement && document.activeElement.closest("#fl-filters") ? document.activeElement.dataset.status : null;
    $("#fl-filters").replaceChildren(...shown.map((status) => {
      const look = parts.lookOf(status);
      return el(
        "button",
        {
          type: "button",
          className: `chip fl-chip ${status}`,
          "aria-pressed": ui.filter.has(status) ? "true" : "false",
          dataset: { status },
          title: ui.filter.has(status) ? `Showing ${look.label}: click to stop filtering by it` : `Show only ${look.label}`,
          onclick: () => {
            if (ui.filter.has(status)) ui.filter.delete(status);
            else ui.filter.add(status);
            renderFilters();
            load(false);
          },
        },
        el("span", { className: `dot ${look.dot}` }),
        el("span", { textContent: look.label }),
        el("b", { textContent: String((ui.counts.get(status) || { sessions: 0 }).sessions) }),
      );
    }));
    if (held) {
      const again = $(`#fl-filters [data-status="${held}"]`);
      if (again) again.focus({ preventScroll: true });
    }
  }

  function renderSummary() {
    const line = $("#fl-sum");
    let sessions = 0;
    let spent = 0;
    for (const count of ui.counts.values()) {
      sessions += count.sessions;
      spent += count.cost;
    }
    if (!local()) {
      line.replaceChildren();
      return;
    }
    const hosts = !ui.filter.size && !hasMore()
      ? new Set(ui.rows.map((r) => r.snap.host)).size
      : (local().hosts || 0) + ui.sources.filter((s) => s.machine && s.ok && s.total > 0 && !ui.copied.has(s.host)).length;
    const bits = [plural(sessions, "session"), dollars(spent, ui.rows.some((r) => r.snap.usage && r.snap.usage.cost_estimated))];
    if (hosts > 1) bits.push(`${hosts} hosts`);
    if (ui.filter.size) bits.push(`showing ${ui.rows.length}`);
    line.replaceChildren(el("b", { textContent: `last ${HOURS} h` }), ` ${bits.join(" · ")}`);
  }

  function renderStatus() {
    const bits = [];
    if (ui.loading) bits.push("loading...");
    if (ui.error) bits.push(ui.error);
    const missed = ui.sources.filter((s) => s.machine && !s.ok);
    if (missed.length) bits.push(`partial: ${missed.map((s) => `${s.machine} (${s.error})`).join(", ")}`);
    const line = $("#fl-status");
    line.textContent = bits.join(" · ");
    line.classList.toggle("bad", !!ui.error || missed.length > 0);
  }

  const HEAD = [["status", "status"], ["who", "session"], ["doing", "doing"], ["prog", "progress"], ["ctx", "context"], ["cost", "cost"], ["last", "last"]];

  function tail() {
    const out = [];
    if (!ui.rows.length && !ui.batches.length && !ui.loading && !ui.error) {
      out.push(el("li", { className: "act-empty fl-tail", textContent: ui.filter.size ? "No session with that status." : "No agent session has reported yet." }));
    }
    if (hasMore()) {
      out.push(el("li", { className: "act-more fl-tail" }, el("button", {
        type: "button",
        className: "slab ghost",
        textContent: ui.loading ? "Loading..." : "Show more",
        disabled: ui.loading,
        onclick: () => load(true),
      })));
    }
    return out;
  }

  function render() {
    renderViews();
    const lanes = ui.view === "lanes";
    const insights = ui.view === "insights";
    const byWork = ui.view === "work";
    const byMap = ui.view === "map";
    const byVelocity = ui.view === "velocity";
    $("#fl-filters").hidden = lanes || insights || byWork || byMap || byVelocity;
    list.hidden = lanes || insights || byWork || byMap || byVelocity;
    board.hidden = !lanes;
    report.hidden = !insights;
    work.hidden = !byWork;
    mapEl.hidden = !byMap;
    velocityEl.hidden = !byVelocity;
    if (byVelocity) {
      renderStatus();
      const page = ui.velocity;
      $("#fl-sum").replaceChildren(...(page ? [
        el("b", { textContent: `last ${page.days} days` }),
        ` · ${plural(page.landings, "landing")} on ${page.branch} at ${page.tip} since ${page.since}`,
      ] : []));
      renderVelocity();
      return;
    }
    if (byMap) {
      renderStatus();
      const page = ui.map;
      $("#fl-sum").replaceChildren(...(page ? [
        el("b", { textContent: plural(page.components.length, "component") }),
        ` · ${plural(page.work.length, "session")} at work · ${plural(page.edges.length, "import")} · ${plural(page.cycles.length, "cycle")}, from the code at ${page.head.slice(0, 8)}`,
      ] : []));
      renderMap();
      return;
    }
    if (byWork) {
      renderStatus();
      const streams = ui.work || [];
      const sessions = streams.reduce((n, w) => n + 1 + w.members.length, 0);
      $("#fl-sum").replaceChildren(el("b", { textContent: plural(streams.length, "workstream") }), streams.length ? ` · ${plural(sessions, "session")}, from commits, reviews, and the hub's own view` : "");
      renderWork();
      return;
    }
    if (insights) {
      renderStatus();
      const hours = ui.insightHours;
      $("#fl-sum").replaceChildren(el("b", { textContent: hours % 24 ? `last ${hours} h` : `last ${hours / 24 === 1 ? "24 h" : `${hours / 24} days`}` }), " where time and money went");
      renderInsights();
      return;
    }
    if (lanes) {
      renderStatus();
      const page = ui.lanes;
      const bits = page ? [plural(page.total, "session")] : [];
      if (page && page.runs) bits.push(plural(page.runs, "captured run"));
      if (page && page.total > page.placed) bits.push(`lanes place the ${page.placed} most urgent`);
      $("#fl-sum").replaceChildren(el("b", { textContent: `last ${HOURS} h` }), bits.length ? ` ${bits.join(" · ")}` : "");
      renderLanes();
      return;
    }
    renderFilters();
    renderSummary();
    renderStatus();
    const held = heldKey();
    const head = ui.rows.length || ui.batches.length
      ? [el("li", { className: "fl-head", "aria-hidden": "true" }, HEAD.map(([name, label]) => el("span", { className: `fl-c fl-c-${name}`, textContent: label })))]
      : [];
    const batches = ui.batches.length
      ? [
          el("li", { className: "fl-section", textContent: `Captured runs · ${plural(ui.batches.reduce((n, b) => n + b.batch.sessions, 0), "run")} in ${ui.batches.length} ${ui.batches.length === 1 ? "batch" : "batches"}` }),
          ...ui.batches.flatMap((row) => [renderBatch(row), ...batchRows(row)]),
        ]
      : [];
    list.replaceChildren(...head, ...ui.rows.map(renderRow), ...tail(), ...batches);
    refocus(held);
  }

  const itemOf = (key) => [...list.querySelectorAll(".fl-item")].find((node) => node.dataset.key === key);
  function heldKey() {
    const item = document.activeElement && document.activeElement.closest(".fl-item");
    return item && list.contains(item) ? item.dataset.key : null;
  }
  function refocus(key) {
    const item = key && itemOf(key);
    if (item) item.firstElementChild.focus({ preventScroll: true });
  }

  function renderOne(row, removed) {
    renderFilters();
    renderSummary();
    const held = heldKey();
    const old = itemOf(row.key);
    if (removed) {
      if (old) old.remove();
    } else {
      const fresh = renderRow(row);
      if (old) old.remove();
      const next = ui.rows[ui.rows.indexOf(row) + 1];
      const before = (next && itemOf(next.key)) || list.querySelector(".fl-tail") || list.querySelector(".fl-section");
      list.insertBefore(fresh, before || null);
    }
    if (!list.querySelector(".fl-head") || !ui.rows.length) render();
    else refocus(held);
  }

  async function loadLanes() {
    const seq = ++ui.lanesSeq;
    try {
      const page = await rawApi("GET", `/api/telemetry/lanes?hours=${HOURS}`);
      if (seq !== ui.lanesSeq || !dialog.open) return;
      ui.lanes = page;
      ui.error = "";
      parts.setClock(page.now);
    } catch (error) {
      if (seq !== ui.lanesSeq) return;
      ui.error = error.message;
    }
    if (ui.view === "lanes") render();
  }

  function lanesSoon() {
    if (ui.lanesTimer) return;
    ui.lanesTimer = setTimeout(() => {
      ui.lanesTimer = 0;
      if (dialog.open && ui.view === "lanes") loadLanes();
    }, 1500);
  }

  function openBatchInList(batch) {
    ui.opened.set(`|${batch.host}|${batch.key}`, null);
    if (ui.view === "list") load(false);
    else setView("list");
  }

  function card(item) {
    const snap = item.session;
    const batch = item.batch;
    const status = snap ? snap.status : (batch.counts[0] || {}).status || "idle";
    const look = parts.lookOf(status);
    const name = snap
      ? (() => {
          const known = snap.host === ui.lanes.host ? sessionById(snap.session) : null;
          return known && !known.machine ? known.name : snap.label || snap.session.slice(0, 8);
        })()
      : batchName({ batch });
    const host = snap && snap.host !== ui.lanes.host ? parts.shortHost(snap.host) : "";
    return el(
      "button",
      {
        type: "button",
        className: `fl-card ${status}${batch ? " fl-card-batch" : ""}${batch && batch.over_budget ? " over" : ""}`,
        title: item.why,
        onclick: () => (snap ? follow({ machine: null, snap }) : openBatchInList(batch)),
      },
      el(
        "span",
        { className: "fl-card-top" },
        el("span", { className: `dot ${look.dot}` }),
        el("b", { className: "fl-name", textContent: name }),
        host ? el("span", { className: "act-machine fl-host", textContent: host }) : null,
        el("span", { className: "fl-card-age fl-num" }, parts.live(item.since, 0, true)),
      ),
      el("span", { className: "fl-card-why", textContent: item.why }),
      batch
        ? el("span", { className: "fl-card-sub fl-num", textContent: `${dollars(batch.cost_usd)}${batch.budget_usd ? ` of ${dollars(batch.budget_usd)}` : ""} · ${plural(batch.sessions, "run")}` })
        : snap && snap.usage && snap.usage.cost_usd != null
          ? el("span", { className: "fl-card-sub fl-num", textContent: `${dollars(snap.usage.cost_usd, snap.usage.cost_estimated)}${snap.context ? ` · ctx ${Math.round(snap.context.pct)}%` : ""}` })
          : null,
    );
  }

  function renderLanes() {
    const page = ui.lanes;
    if (!page) {
      board.replaceChildren(el("p", { className: "act-empty", textContent: ui.error ? "" : "Loading..." }));
      return;
    }
    board.replaceChildren(...page.lanes.map((lane) => el(
      "section",
      { className: `fl-lane fl-lane-${lane.id}`, "aria-label": `${lane.title}: ${lane.count}` },
      el("h3", { className: "fl-lane-head" }, el("span", { textContent: lane.title }), el("b", { className: "fl-num", textContent: String(lane.count) })),
      ...(lane.groups.length
        ? lane.groups.map((group) => el(
            "div",
            { className: "fl-group" },
            el("h4", { className: "fl-group-head", textContent: group.project }),
            ...group.cards.map(card),
          ))
        : [el("p", { className: "fl-lane-empty", textContent: "Nothing" })]),
      lane.count > lane.groups.reduce((n, g) => n + g.cards.length, 0)
        ? el("p", { className: "fl-lane-empty", textContent: `and ${lane.count - lane.groups.reduce((n, g) => n + g.cards.length, 0)} more: the list has them all` })
        : null,
    )));
  }

  async function loadInsights() {
    const seq = ++ui.lanesSeq;
    try {
      const page = await rawApi("GET", `/api/telemetry/insights?hours=${ui.insightHours}`);
      if (seq !== ui.lanesSeq || !dialog.open) return;
      ui.insights = page.insights;
      ui.error = "";
    } catch (error) {
      if (seq !== ui.lanesSeq) return;
      ui.error = error.message;
    }
    if (ui.view === "insights") render();
  }

  const took = (ms) => {
    const s = Math.floor((ms || 0) / 1000);
    if (s < 60) return `${s}s`;
    if (s < 3600) return `${Math.floor(s / 60)}m`;
    return `${Math.floor(s / 3600)}h ${String(Math.floor((s % 3600) / 60)).padStart(2, "0")}m`;
  };
  const tokens = (n) => (n >= 1e7 ? `${Math.round(n / 1e6)}M` : n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e3 ? `${Math.round(n / 1e3)}k` : String(n || 0));
  const pctOf = (part, whole) => (whole > 0 ? Math.round((part / whole) * 100) : 0);
  const shapeName = (row) => row.shape || row.tool;

  function section(title, note, head, rows) {
    if (!rows.length) return null;
    return el(
      "section",
      { className: "fl-ins" },
      el("h3", { className: "fl-lane-head" }, el("span", { textContent: title })),
      note ? el("p", { className: "fl-ins-note", textContent: note }) : null,
      el(
        "table",
        { className: "fl-ins-table" },
        el("thead", {}, el("tr", {}, ...head.map(([label, num]) => el("th", { className: num ? "fl-num" : "", textContent: label })))),
        el("tbody", {}, ...rows.map((cells) => el("tr", {}, ...cells.map(([text, num, extra]) => el("td", { className: `${num ? "fl-num" : ""} ${extra || ""}`.trim(), textContent: text, title: text }))))),
      ),
    );
  }

  function renderInsights() {
    const found = ui.insights;
    const windows = el("div", { className: "search-filters fl-filters" }, ...[[24, "24 h"], [168, "7 days"], [720, "30 days"]].map(([hours, label]) => el("button", {
      type: "button",
      className: "chip fl-chip",
      "aria-pressed": String(ui.insightHours === hours),
      textContent: label,
      onclick: () => {
        ui.insightHours = hours;
        loadInsights();
        render();
      },
    })));
    if (!found) {
      report.replaceChildren(windows, el("p", { className: "act-empty", textContent: ui.error ? "" : "Loading..." }));
      return;
    }
    if (!found.projects.length) {
      report.replaceChildren(windows, el("p", { className: "act-empty", textContent: "Nothing recorded in this window." }));
      return;
    }
    const toolMs = found.projects.reduce((n, p) => n + p.tool_ms, 0);
    const wait = found.waiting;
    const ctxTax = found.context;
    report.replaceChildren(
      windows,
      section("Projects", "", [["project"], ["sessions", 1], ["tool time", 1], ["calls", 1], ["failed", 1], ["cost", 1]],
        found.projects.map((p) => [[p.project], [String(p.sessions), 1], [took(p.tool_ms), 1], [String(p.calls), 1], [String(p.errors), 1, p.errors ? "fl-err" : ""], [dollars(p.cost_usd, p.cost_estimated), 1]])),
      section("Time by command", wait.ms ? `Wait loops (sleep, until, while) took ${took(wait.ms)}: ${pctOf(wait.ms, wait.shell_ms)}% of shell time, ${took(wait.ms / Math.max(1, wait.calls))} each on average${wait.reread ? `; the steps after them re-read about ${tokens(wait.reread)} tokens of context${wait.reread_usd ? ` (${dollars(wait.reread_usd)} where priced)` : ""}` : ""}. Waiting on a run is not waste; each wait is one more step that re-reads the context, so a few long waits cost less than many short ones.` : "",
        [["command"], ["time", 1], ["share", 1], ["calls", 1], ["sessions", 1], ["failed", 1]],
        found.time.map((row) => [[shapeName(row), 0, row.shape.startsWith("wait loop") ? "fl-warn" : ""], [took(row.ms), 1], [`${pctOf(row.ms, toolMs)}%`, 1], [String(row.calls), 1], [String(row.sessions), 1], [String(row.errors || ""), 1]])),
      section("Keeps failing", "", [["command"], ["failed", 1], ["of", 1], ["last error"]],
        found.failing.map((row) => [[shapeName(row)], [String(row.errors), 1, "fl-err"], [String(row.calls), 1], [row.last_error || "", 0, "fl-ins-err"]])),
      section("Written again and again", "Files written whole three times or more: keep one script and run it instead.", [["file"], ["writes", 1], ["sessions", 1]],
        found.rewritten.map((row) => [[row.path], [String(row.writes), 1], [String(row.sessions), 1]])),
      section("Context tax", `${tokens(ctxTax.cache_read)} tokens re-read from cache for ${tokens(ctxTax.output)} written${ctxTax.priced_cost_usd ? ` (${pctOf(ctxTax.cache_read_usd, ctxTax.priced_cost_usd)}% of spend where priced)` : ""}. Where a long context is re-read most.`,
        [["session"], ["project"], ["re-read", 1], ["written", 1], ["re-read cost", 1], ["context now", 1]],
        ctxTax.sessions.map((row) => [[row.label || row.session.slice(0, 8)], [row.project], [tokens(row.cache_read), 1], [tokens(row.output), 1], [row.cache_read_usd == null ? "-" : dollars(row.cache_read_usd), 1], [row.context ? tokens(row.context) : "-", 1]])),
    );
  }

  async function loadWork() {
    const seq = ++ui.lanesSeq;
    try {
      const page = await rawApi("GET", "/api/workstreams");
      if (seq !== ui.lanesSeq || !dialog.open) return;
      ui.work = page.workstreams;
      ui.error = "";
      parts.setClock(page.now);
    } catch (error) {
      if (seq !== ui.lanesSeq) return;
      ui.error = error.message;
    }
    if (ui.view === "work") render();
  }

  function workSoon() {
    if (ui.workTimer) return;
    ui.workTimer = setTimeout(() => {
      ui.workTimer = 0;
      if (dialog.open && ui.view === "work") loadWork();
    }, 1500);
  }

  function evidence(member) {
    const bits = [];
    if (member.branch) bits.push(member.branch);
    if (member.ahead) {
      const reviewed = member.reviewed || 0;
      bits.push(`${plural(member.ahead, "commit")}${reviewed >= member.ahead ? ", reviewed" : reviewed ? `, ${reviewed} reviewed` : ", not reviewed"}`);
    }
    if (member.dirty) bits.push(`${plural(member.dirty, "file")} uncommitted`);
    if (member.cost_usd != null) bits.push(dollars(member.cost_usd, member.cost_estimated));
    return bits.join(" · ");
  }

  async function openMember(member) {
    const session = sessionById(member.id);
    if (!session || !session.live) return;
    close();
    await ctx.openSession(session.id);
    ctx.openWork(session.id);
  }

  function memberCard(member) {
    const look = parts.lookOf(member.state === "ended" ? "idle" : member.state);
    const line = evidence(member);
    return el(
      "button",
      {
        type: "button",
        className: `fl-card ${member.state}`,
        title: member.doing || member.state,
        onclick: () => openMember(member),
      },
      el(
        "span",
        { className: "fl-card-top" },
        el("span", { className: `dot ${look.dot}` }),
        el("b", { className: "fl-name", textContent: member.name }),
        el("span", { className: "fl-wk-state", textContent: member.state }),
        el("span", { className: "fl-card-age fl-num" }, parts.live(member.last, 0, true)),
      ),
      member.doing ? el("span", { className: "fl-card-why", textContent: member.doing }) : null,
      line ? el("span", { className: "fl-card-sub fl-num", textContent: line }) : null,
    );
  }

  function renderWork() {
    const streams = ui.work;
    if (!streams) {
      work.replaceChildren(el("p", { className: "act-empty", textContent: ui.error ? "" : "Loading..." }));
      return;
    }
    if (!streams.length) {
      work.replaceChildren(el("p", { className: "act-empty", textContent: "No agent sessions on this hub." }));
      return;
    }
    work.replaceChildren(...streams.map((stream) => el(
      "section",
      { className: "fl-wk", "aria-label": `${stream.lead.name}: ${stream.headline}` },
      el(
        "h3",
        { className: "fl-lane-head" },
        el("span", { textContent: stream.lead.name }),
        stream.cost_usd > 0 ? el("b", { className: "fl-num", textContent: dollars(stream.cost_usd, stream.cost_estimated) }) : null,
      ),
      el("p", { className: "fl-wk-headline", textContent: stream.headline }),
      el("div", { className: "fl-wk-cards" }, memberCard(stream.lead), ...stream.members.map(memberCard)),
    )));
  }

  const STAGES = [["claimed", "Claimed"], ["changing", "Changing"], ["committed", "Committed"], ["reviewed", "Reviewed"], ["on-main", "On main"]];

  function mapTarget() {
    const { list: spaces, current } = mapWorkspaces();
    const git = spaces.filter((w) => (w.folders || []).some((f) => f.git));
    const pick = git.find((w) => w.id === ui.mapWorkspace) || git.find((w) => w.id === current) || git[0];
    return { spaces: git, pick };
  }

  async function loadMap() {
    const seq = ++ui.lanesSeq;
    const { pick } = mapTarget();
    if (!pick) {
      ui.map = null;
      ui.error = "No workspace with a git folder to map.";
      if (ui.view === "map") render();
      return;
    }
    try {
      const folder = Math.max(0, (pick.folders || []).findIndex((f) => f.git));
      const page = await rawApi("GET", `/api/map?workspace=${encodeURIComponent(pick.id)}&folder=${folder}`);
      if (seq !== ui.lanesSeq || !dialog.open) return;
      ui.map = page;
      ui.error = "";
    } catch (error) {
      if (seq !== ui.lanesSeq) return;
      ui.error = error.message;
    }
    if (ui.view === "map") render();
  }

  function mapChip(component, page) {
    const sessions = component.work.map((id) => page.work.find((w) => w.session === id)).filter(Boolean);
    const contested = page.contested.some((c) => c.component === component.id);
    const cyclic = page.cycles.some((c) => c.includes(component.id));
    const title = [`${component.id}: ${plural(component.files, "file")}, ${plural(component.lines, "line")}`];
    if (contested) title.push("changed by more than one session at once");
    if (cyclic) title.push("in an import cycle");
    for (const w of sessions) title.push(`${w.name} (${w.stage}, ${w.state})${w.doing ? `: ${w.doing}` : ""}`);
    return el(
      sessions.length ? "button" : "span",
      {
        type: sessions.length ? "button" : undefined,
        className: `fl-map-chip ${component.stage}${contested ? " contested" : ""}${cyclic ? " cyclic" : ""}`,
        title: title.join("\n"),
        onclick: sessions.length ? () => openMember({ id: sessions[0].session }) : undefined,
      },
      el("span", { className: "fl-map-name", textContent: component.name }),
      sessions.length ? el("span", { className: "fl-map-who", textContent: sessions.map((w) => w.name).join(", ") }) : null,
    );
  }

  function renderMap() {
    const { spaces, pick } = mapTarget();
    const picker = spaces.length > 1 ? el(
      "select",
      {
        className: "fl-map-ws",
        "aria-label": "Workspace mapped",
        onchange: (event) => {
          ui.mapWorkspace = event.target.value;
          localStorage.setItem("fw-fleet-map-ws", ui.mapWorkspace);
          ui.map = null;
          render();
          loadMap();
        },
      },
      ...spaces.map((w) => el("option", { value: w.id, textContent: w.name, selected: pick && w.id === pick.id })),
    ) : null;
    const page = ui.map;
    if (!page) {
      mapEl.replaceChildren(...[picker, el("p", { className: "act-empty", textContent: ui.error ? "" : "Reading the code..." })].filter(Boolean));
      return;
    }
    const layers = [];
    for (const component of page.components) {
      let layer = layers[layers.length - 1];
      if (!layer || layer.name !== component.layer) {
        layer = { name: component.layer, components: [] };
        layers.push(layer);
      }
      layer.components.push(component);
    }
    const grid = el(
      "div",
      { className: "fl-map-grid", role: "table", "aria-label": "Components by layer and stage" },
      el("span", { className: "fl-map-col", role: "columnheader" }),
      ...STAGES.map(([, label]) => el("span", { className: "fl-map-col", role: "columnheader", textContent: label })),
      ...layers.flatMap((layer) => {
        const busy = layer.components.filter((c) => c.stage !== "on-main").length;
        return [
          el(
            "span",
            { className: "fl-map-layer", role: "rowheader" },
            el("b", { textContent: layer.name }),
            el("span", { className: "fl-card-sub", textContent: busy ? `${layer.components.length} · ${busy} at work` : String(layer.components.length) }),
          ),
          ...STAGES.map(([stage]) => el(
            "span",
            { className: `fl-map-cell ${stage}`, role: "cell" },
            ...layer.components.filter((c) => c.stage === stage).map((c) => mapChip(c, page)),
          )),
        ];
      }),
    );
    const notes = [];
    for (const c of page.contested) {
      const names = c.sessions.map((id) => (page.work.find((w) => w.session === id) || { name: id }).name);
      notes.push(el("li", { className: "fl-map-note alert", textContent: `${c.component} is changed by ${names.join(" and ")} at once` }));
    }
    for (const w of page.work) {
      const d = w.drift;
      if (!d) continue;
      for (const cycle of d.new_cycles || []) {
        notes.push(el("li", { className: "fl-map-note alert", textContent: `${w.name} makes an import cycle: ${cycle.join(" <-> ")}` }));
      }
      const parts = [];
      if (d.added_components.length) parts.push(`adds ${plural(d.added_components.length, "component")} (${d.added_components.join(", ")})`);
      if (d.added_edges.length) parts.push(`adds ${plural(d.added_edges.length, "import")}`);
      if (d.removed_edges.length || d.removed_components.length) parts.push(`removes ${plural(d.removed_edges.length, "import")}, ${plural(d.removed_components.length, "component")}`);
      if (d.joined_cycles && d.joined_cycles.length) parts.push(`pulls ${d.joined_cycles.join(", ")} into a cycle`);
      if (parts.length) {
        notes.push(el("li", { className: "fl-map-note", textContent: `${w.name} ${parts.join("; ")}`, title: d.added_edges.concat(d.removed_edges.map((e) => `- ${e}`)).join("\n") }));
      }
    }
    for (const cycle of page.cycles) {
      const shown = cycle.slice(0, 6).join(" <-> ");
      const text = cycle.length > 6 ? `${shown} <-> ... (${cycle.length} components)` : shown;
      notes.push(el("li", { className: "fl-map-note", textContent: `Import cycle: ${text}`, title: cycle.join(" <-> ") }));
    }
    const idle = page.work.filter((w) => !w.components.length);
    if (idle.length) notes.push(el("li", { className: "fl-map-note", textContent: `No change yet: ${idle.map((w) => w.name).join(", ")}` }));
    mapEl.replaceChildren(...[picker, grid, notes.length ? el("ul", { className: "fl-map-notes" }, ...notes) : null].filter(Boolean));
  }

  function velocityTarget() {
    const { spaces, pick } = mapTarget();
    const folders = pick ? (pick.folders || []).map((f, i) => ({ ...f, index: i })).filter((f) => f.git) : [];
    const folder = folders.find((f) => f.index === ui.velocityFolder) || folders[0];
    return { spaces, pick, folders, folder };
  }

  async function loadVelocity() {
    const seq = ++ui.velocitySeq;
    const { pick, folder } = velocityTarget();
    ui.velocity = null;
    if (!pick || !folder) {
      ui.error = "No workspace with a git folder.";
      if (ui.view === "velocity") render();
      return;
    }
    ui.error = "";
    if (ui.view === "velocity") render();
    try {
      const page = await rawApi("GET", `/api/velocity?workspace=${encodeURIComponent(pick.id)}&folder=${folder.index}&days=${ui.velocityDays}`);
      if (seq !== ui.velocitySeq || !dialog.open) return;
      ui.velocity = page;
    } catch (error) {
      if (seq !== ui.velocitySeq) return;
      ui.error = error.message;
    }
    if (ui.view === "velocity") render();
  }

  const shortSha = (sha) => sha.slice(0, 10);
  const dayOf = (secs) => new Date(secs * 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" });

  function rulesSection(page) {
    const rules = page.rules || { before: 0, now: 0, steps: [] };
    const dayNo = (date) => Date.parse(`${date}T00:00:00Z`) / 86400000;
    const width = page.days + 1;
    const top = Math.max(rules.before, ...rules.steps.map((step) => step.total), 1);
    const y = (total) => (1 - total / top) * 9 + 0.5;
    let line = `M0 ${y(rules.before)}`;
    for (const step of rules.steps) {
      const x = Math.min(Math.max(dayNo(step.date) - dayNo(page.since), 0), width);
      line += ` H${x} V${y(step.total)}`;
    }
    line += ` H${width}`;
    const svg = (tag, attrs, ...kids) => {
      const node = document.createElementNS(SVG_NS, tag);
      for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, String(v));
      node.append(...kids);
      return node;
    };
    const chart = svg("svg", { viewBox: `0 0 ${width} 10`, preserveAspectRatio: "none", style: "width: 100%; height: 40px", role: "img", "aria-label": `Enforced rules: ${rules.before} on ${page.since}, ${rules.now} now` },
      svg("path", { d: line, fill: "none", style: "stroke: var(--signal); stroke-width: 1.5", "vector-effect": "non-scaling-stroke" }));
    const found = section("Enforced rules", "Rulings linked to a hook, lint, test, or structure check (record_ruling link), counted once per session lineage from the day linked until retired or replaced unlinked. Each correction that becomes a check is one less thing to review.",
      [["enforced now", 1], [`on ${page.since}`, 1], ["change", 1]],
      [[[String(rules.now), 1], [String(rules.before), 1], [`${rules.now >= rules.before ? "+" : ""}${rules.now - rules.before}`, 1]]]);
    found.querySelector("table").before(chart);
    return found;
  }

  const pct = (part, whole) => (part == null || !whole ? "-" : `${Math.floor((part * 100) / whole)}%`);
  const figure = (v) => (v == null ? "-" : Number.isInteger(v) ? String(v) : v.toFixed(1));

  function spendSection(page) {
    const t = page.spend;
    if (!t) return null;
    return section("Verifying", `Share of spend (USD) verifying since ${t.from} (telemetry keeps 30 days), sessions in this folder. ${t.rule[0].toUpperCase()}${t.rule.slice(1)}.`,
      [["verifying", 1], ["verifying spend", 1], ["all spend", 1], ["sessions", 1], ["reviewing", 1]],
      [[[pct(t.verifying_usd, t.total_usd), 1], [dollars(t.verifying_usd), 1], [dollars(t.total_usd), 1], [String(t.sessions), 1], [String(t.reviewer_sessions), 1]]]);
  }

  function scoreSection(page) {
    const card = page.scorecard;
    if (!card) return null;
    const found = section("Scorecard", `Last ${card.days} days vs the ${card.days} before. Regressed: 10% or more the wrong way (or up from zero); no verdict under n=3 a period (counts: 3 in either). Gate: scripts/check.sh holding cpu:test-suite. Review pass: first rounds. Escaped fixes need 28+ days of window.`,
      [["metric"], ["now", 1], ["before", 1], ["change", 1]],
      card.rows.map((r) => [[r.unit ? `${r.label} (${r.unit})` : r.label], [figure(r.now) + (r.now == null || r.n_now == null ? "" : ` n=${r.n_now}`), 1], [figure(r.before) + (r.before == null || r.n_before == null ? "" : ` n=${r.n_before}`), 1], [r.change == null ? "" : `${r.change >= 0 ? "+" : ""}${Math.round(r.change * 100)}%`, 1, "fl-score-change"]]));
    found.querySelectorAll("tbody tr").forEach((tr, i) => {
      const verdict = card.rows[i].verdict;
      if (verdict === "regressed" || verdict === "improved") {
        tr.lastElementChild.append(" ", el("span", { className: `chip${verdict === "regressed" ? " danger" : ""}`, textContent: verdict }));
      }
    });
    return found;
  }

  function renderVelocity() {
    const { spaces, pick, folders, folder } = velocityTarget();
    const controls = el(
      "div",
      { className: "search-filters fl-filters" },
      spaces.length > 1 ? el(
        "select",
        {
          className: "fl-map-ws",
          "aria-label": "Workspace",
          onchange: (event) => {
            ui.mapWorkspace = event.target.value;
            localStorage.setItem("fw-fleet-map-ws", ui.mapWorkspace);
            ui.velocityFolder = null;
            loadVelocity();
          },
        },
        ...spaces.map((w) => el("option", { value: w.id, textContent: w.name, selected: pick && w.id === pick.id })),
      ) : null,
      folders.length > 1 ? el(
        "select",
        {
          className: "fl-map-ws",
          "aria-label": "Folder",
          onchange: (event) => {
            ui.velocityFolder = Number(event.target.value);
            loadVelocity();
          },
        },
        ...folders.map((f) => el("option", { value: String(f.index), textContent: f.path.split("/").pop() || f.path, title: f.path, selected: folder && f.index === folder.index })),
      ) : null,
      ...[[7, "7 days"], [30, "30 days"], [90, "90 days"]].map(([days, label]) => el("button", {
        type: "button",
        className: "chip fl-chip",
        "aria-pressed": String(ui.velocityDays === days),
        textContent: label,
        onclick: () => {
          if (ui.velocityDays === days) return;
          ui.velocityDays = days;
          loadVelocity();
        },
      })),
    );
    const page = ui.velocity;
    if (!page) {
      velocityEl.replaceChildren(controls, el("p", { className: "act-empty", textContent: ui.error ? "" : `Reading ${ui.velocityDays} days of git history (a cold read takes a few seconds)...` }));
      return;
    }
    const shipping = section("Shipping", "Landings: first-parent commits on the default branch (a merge lands what it brought in; with both feat and fix sides it counts as both). Kind from the Conventional Commit type.",
      [["landings", 1], ["features", 1], ["fixes", 1], ["reverts", 1]],
      [[[String(page.landings), 1], [String(page.features), 1], [String(page.fixes), 1], [String(page.reverts), 1]]]);
    const rules = rulesSection(page);
    const spend = spendSection(page);
    const score = scoreSection(page);
    if (!page.features && !page.fixes) {
      velocityEl.replaceChildren(...[controls, shipping, rules, spend, score].filter(Boolean), el("p", { className: "act-empty", textContent: "No feat:/fix: commits in window." }));
      return;
    }
    const m = page.matured;
    velocityEl.replaceChildren(...[
      controls,
      shipping,
      rules,
      spend,
      score,
      section("Staying in", `Features that landed 14+ days ago. Escaped: a fix changed or deleted 3+ of their non-.md lines more than 24h after they landed; fixed within 24h: only sooner. Escaped: ${m.escaped} of ${m.features} matured. Lines a fix only inserts are not traced.`,
        [["matured features", 1], ["escaped", 1], ["fixed within 24h", 1], ["no fix", 1]],
        [[[String(m.features), 1], [String(m.escaped), 1, m.escaped ? "fl-warn" : ""], [String(m.within_24h), 1], [String(m.features - m.escaped - m.within_24h), 1]]]),
      section("By week", "Weeks start Monday. Partial: the window covers only part of it. Maturing: features in it are under 14 days old, so more fixes may come.",
        [["week of"], ["landings", 1], ["features", 1], ["fixes", 1], ["escaped", 1], ["within 24h", 1], ["verifying", 1], [""]],
        page.weeks.slice().reverse().map((w) => [[w.start], [String(w.landings), 1], [String(w.features), 1], [String(w.fixes), 1], [String(w.escaped), 1, w.escaped ? "fl-warn" : ""], [String(w.within_24h), 1], [pct(w.verify_usd, w.spend_usd), 1], [[w.partial && "partial", w.maturing && "maturing"].filter(Boolean).join(", ")]])),
      section("Reworked features", "Each later fix (or revert) that changed 3+ of the feature's lines within 14 days: its sha, hours after the feature landed, lines. Subjects: fw hub velocity.",
        [["feature"], ["landed"], [""], ["fixes"]],
        page.reworked.map((r) => [
          [`${shortSha(r.sha)} ${r.subject}`],
          [dayOf(r.landed_at)],
          [r.escaped ? "escaped" : "within 24h", 0, r.escaped ? "fl-warn" : ""],
          [r.fixes.map((f) => `${shortSha(f.sha)} +${f.lag_hours}h ${plural(f.lines, "line")}${f.revert ? " revert" : ""}`).join(", ")],
        ])),
    ].filter(Boolean));
  }

  function renderViews() {
    $("#fl-views").replaceChildren(...[["lanes", "Lanes"], ["work", "Work"], ["map", "Map"], ["list", "List"], ["insights", "Insights"], ["velocity", "Velocity"]].map(([key, label]) => el(
      "button",
      {
        type: "button",
        role: "tab",
        className: `rv-tab${ui.view === key ? " on" : ""}`,
        "aria-selected": String(ui.view === key),
        onclick: () => setView(key),
      },
      label,
    )));
  }

  function setView(view) {
    if (ui.view === view) return;
    ui.view = view;
    localStorage.setItem("fw-fleet-view", view);
    if (view === "lanes") loadLanes();
    else if (view === "insights") loadInsights();
    else if (view === "work") loadWork();
    else if (view === "map") loadMap();
    else if (view === "velocity") loadVelocity();
    else load(false);
    render();
  }

  function onSnapshot(snap, machine) {
    if (!dialog.open || !snap || typeof snap !== "object" || !snap.session) return;
    if (ui.view === "lanes") {
      if (!machine) lanesSoon();
      return;
    }
    if (ui.view === "work") {
      if (!machine) workSoon();
      return;
    }
    if (ui.view === "map") return;
    if (ui.view === "insights") return;
    if (ui.view === "velocity") return;
    const source = ui.sources.find((s) => s.machine === (machine || null));
    if (!source) return;
    if (!source.ok) {
      reloadSoon();
      return;
    }
    if (machine ? snap.host !== source.host : machineHosts().has(snap.host)) return;
    if (snap.links && snap.links.captured) {
      reloadSoon();
      return;
    }
    const key = keyOf(machine, snap);
    const at = ui.rows.findIndex((r) => r.key === key);
    if (at < 0) {
      if (ui.filter.size || hasMore()) {
        reloadSoon();
        return;
      }
      const row = { key, machine: machine || null, snap };
      bump(snap.status, 1, costOf(snap));
      source.loaded += 1;
      source.total += 1;
      ui.rows.push(row);
      sortRows();
      renderOne(row, false);
      return;
    }
    const row = ui.rows[at];
    if (snap.seq < row.snap.seq) return;
    bump(row.snap.status, -1, -costOf(row.snap));
    bump(snap.status, 1, costOf(snap));
    row.snap = snap;
    if (ui.filter.size && !ui.filter.has(snap.status)) {
      ui.rows.splice(at, 1);
      source.loaded = Math.max(0, source.loaded - 1);
      source.total = Math.max(0, source.total - 1);
      renderOne(row, true);
      return;
    }
    sortRows();
    renderOne(row, false);
  }

  function onMachine(name) {
    if (dialog.open && ui.sources.some((s) => s.machine === name && !s.ok)) load(false);
  }

  const budgetLine = $("#fl-budget");
  let budgetSeq = 0;

  async function loadBudget() {
    const seq = ++budgetSeq;
    let view;
    let kept = null;
    try {
      [view, kept] = await Promise.all([
        rawApi("GET", "/api/budget"),
        rawApi("GET", "/api/artifacts").catch(() => null),
      ]);
    } catch (_) {
      if (seq === budgetSeq) budgetLine.hidden = true;
      return;
    }
    if (seq !== budgetSeq || !dialog.open) return;
    const bits = [];
    const pool = view.pool;
    if (pool) bits.push(el("b", { textContent: `build slots ${pool.in_use}/${pool.jobs}` }));
    else bits.push(el("b", { textContent: view.enabled ? "build budget: no pool" : "build budget off" }));
    const p = view.pressure;
    if (p) {
      const gib = (n) => `${(n / 2 ** 30).toFixed(1)} GiB`;
      bits.push(` · cpu ${Math.round(p.cpu_busy_pct)}% · io wait ${Math.round(p.iowait_pct)}% · ${gib(p.mem_available_bytes)} free`);
      if (p.swap_out_pages_per_sec > 0) bits.push(` · swapping ${Math.round(p.swap_out_pages_per_sec)} pages/s`);
    }
    bits.push(" · bound by ", el("span", { className: `fl-bound ${view.constraint}`, textContent: view.constraint }));
    const sweep = view.sweep || {};
    const size = (n) => n >= 2 ** 40 ? `${(n / 2 ** 40).toFixed(1)} TiB` : `${(n / 2 ** 30).toFixed(1)} GiB`;
    for (const d of view.disks || []) {
      const hot = d.used_pct >= sweep.high_watermark;
      bits.push(" · disk ", el("span", { className: `fl-disk${hot ? " hot" : ""}`, textContent: `${d.mount || d.path} ${Math.round(d.used_pct)}%` }), ` ${size(d.free_bytes)} free`);
    }
    const last = sweep.last;
    if (last) bits.push(` · last sweep ${size(last.reclaimed_bytes)}`);
    if (kept) {
      const large = kept.dirs.filter((d) => d.warn).length;
      bits.push(" · ", el("button", {
        type: "button",
        className: `fl-art-open${large ? " hot" : ""}`,
        textContent: `artifacts ${size(kept.bytes)}${large ? `, ${plural(large, "large dir")}` : ""}`,
        title: `${plural(kept.dirs.length, "artifacts dir")}; one past ${window.FwHubFmt.bytes(kept.warn_bytes)} is large (artifacts.warn_size). Open to see each and delete`,
        onclick: () => artifacts.open(),
      }));
    }
    const title = [];
    if (sweep.high_watermark) title.push(`build sweep: ${sweep.enabled ? "automatic" : "fw hub sweep only"}, at ${sweep.high_watermark}% down to ${sweep.low_watermark}%`);
    if (last) title.push(`last sweep ${new Date(last.at).toLocaleString()} (${last.by}): ${last.deleted} dirs, ${size(last.reclaimed_bytes)}${last.short ? "; nothing more was eligible" : ""}`);
    if (pool) {
      title.push(`${pool.tokens - pool.free} of ${pool.tokens} tokens taken, ${pool.cargo} building cargo (one slot each), ${pool.rustc} rustc`);
      for (const use of pool.sessions || []) {
        title.push(`${use.name || use.session || "outside any session"}: ${use.cargo} cargo, ${use.rustc} rustc, ${use.other} other`);
      }
    }
    for (const host of view.fleet || []) {
      const s = host.sample || {};
      title.push(`hub ${host.host.slice(0, 8)}: ${s.pool ? `slots ${s.pool.in_use}/${s.pool.jobs}` : "no pool"}, bound by ${s.constraint}`);
    }
    budgetLine.replaceChildren(...bits);
    budgetLine.title = title.join("\n");
    budgetLine.hidden = false;
  }

  const artifacts = (() => {
    const sheet = $("#dlg-artifacts");
    const list = $("#art-list");
    const error = $("#art-error");
    const bytes = (n) => window.FwHubFmt.bytes(n);
    const HELD = { live: "on the hub", removed: "session removed", orphan: "no session" };
    const opened = new Map();

    async function remove(d, label, query, done) {
      try {
        await rawApi("DELETE", `/api/artifacts/${encodeURIComponent(d.id)}${query}`);
        error.textContent = "";
      } catch (e) {
        error.textContent = `${label}: ${e.message}`;
      }
      if (done) await done();
      load();
      loadBudget();
    }

    async function loadInside(d) {
      try {
        const view = await rawApi("GET", `/api/artifacts/${encodeURIComponent(d.id)}`);
        opened.set(d.id, view.entries);
      } catch (e) {
        opened.set(d.id, e.message);
      }
    }

    function inside(d, label) {
      const entries = opened.get(d.id);
      if (entries === undefined) return null;
      const items = typeof entries === "string"
        ? [el("li", { className: "machine-none machine-err", textContent: entries })]
        : entries.length
          ? entries.map((e) => {
              const name = `${e.path}${e.kind === "dir" ? "/" : ""}`;
              const facts = e.kind === "link"
                ? "symlink, not followed"
                : `${bytes(e.bytes)}${e.kind === "dir" ? ` in ${plural(e.files, "file")}` : ""}`;
              const drop = async () => {
                const ok = await confirmDialog({
                  kicker: "artifacts",
                  title: `Delete ${name} of ${label}?`,
                  body: `${facts}. The rest of the dir stays. This cannot be undone.`,
                  ok: "Delete",
                });
                if (ok) await remove(d, label, `?path=${encodeURIComponent(e.path)}`, () => loadInside(d));
              };
              return el(
                "li",
                { className: "art-entry" },
                el("span", { className: "machine-row-text" }, el("b", { textContent: name }), el("small", { textContent: facts })),
                el("button", { type: "button", className: "slab ghost danger", textContent: "Delete", title: `Delete only ${name}`, onclick: drop }),
              );
            })
          : [el("li", { className: "machine-none", textContent: "Empty." })];
      return el("ol", { className: "art-entries", "aria-label": `Inside ${label}` }, ...items);
    }

    function row(d) {
      const label = d.name || d.id.slice(0, 8);
      const facts = [
        `${bytes(d.bytes)} in ${plural(d.files, "file")}`,
        d.scratch_bytes ? `scratch ${bytes(d.scratch_bytes)}` : "",
        HELD[d.held] || d.held,
        d.newest ? `last written ${new Date(d.newest).toLocaleString()}` : "",
      ].filter(Boolean).join(" · ");
      const drop = (scratch) => async () => {
        const what = scratch ? `the scratch of ${label}` : `every file of ${label}`;
        const ok = await confirmDialog({
          kicker: "artifacts",
          title: `Delete ${what}?`,
          body: scratch
            ? `${bytes(d.scratch_bytes)} of throwaway data. Its paperwork stays.`
            : `${bytes(d.bytes)}: its notes, reviews, and handovers too. Another session may still read them. This cannot be undone.`,
          ok: "Delete",
        });
        if (!ok) return;
        if (!scratch) opened.delete(d.id);
        await remove(d, label, scratch ? "?scratch=true" : "");
      };
      const toggle = async () => {
        if (opened.has(d.id)) opened.delete(d.id);
        else await loadInside(d);
        load();
      };
      return el(
        "li",
        { className: "machine-row" },
        el("span", { className: `machine-dot${d.held === "live" ? " link-online" : ""}${d.warn ? " link-refused" : ""}`, "aria-hidden": "true" }),
        el(
          "span",
          { className: "machine-row-text" },
          el("b", { textContent: label, title: d.id }),
          el("small", { className: d.warn ? "machine-err" : "", textContent: facts }),
        ),
        el(
          "span",
          { className: "machine-row-tools" },
          d.scratch_bytes
            ? el("button", { type: "button", className: "slab ghost", textContent: "Delete scratch", onclick: drop(true) })
            : null,
          d.held === "live"
            ? null
            : el("button", {
                type: "button",
                className: "slab ghost",
                textContent: "Contents",
                title: "Delete single files or folders, keeping the rest",
                "aria-expanded": opened.has(d.id) ? "true" : "false",
                onclick: toggle,
              }),
          d.held === "live"
            ? null
            : el("button", { type: "button", className: "slab ghost danger", textContent: "Delete", onclick: drop(false) }),
        ),
        d.held === "live" ? null : inside(d, label),
      );
    }

    async function load() {
      let view;
      try {
        view = await rawApi("GET", "/api/artifacts");
      } catch (e) {
        error.textContent = e.message;
        return;
      }
      list.replaceChildren(
        ...(view.dirs.length
          ? view.dirs.map(row)
          : [el("li", { className: "machine-none", textContent: "No artifacts dirs." })]),
      );
    }

    return {
      open() {
        error.textContent = "";
        opened.clear();
        if (!sheet.open) sheet.showModal();
        load();
      },
    };
  })();

  function open() {
    if (ctx.onOpen) ctx.onOpen();
    document.body.classList.remove("side-open");
    ui.rows = [];
    ui.batches = [];
    ui.opened = new Map();
    ui.sources = [];
    ui.counts = new Map();
    ui.error = "";
    ui.loading = ui.view === "list";
    ui.lanes = null;
    render();
    if (!dialog.open) dialog.showModal();
    ui.insights = null;
    ui.work = null;
    ui.map = null;
    if (ui.view === "lanes") loadLanes();
    else if (ui.view === "insights") loadInsights();
    else if (ui.view === "work") loadWork();
    else if (ui.view === "map") loadMap();
    else if (ui.view === "velocity") loadVelocity();
    else load(false);
    loadBudget();
    clearInterval(ui.timer);
    let ticks = 0;
    ui.timer = setInterval(() => {
      if (document.visibilityState !== "visible") return;
      if (ui.view !== "map" && ui.view !== "velocity") parts.tick(ui.view === "lanes" ? board : ui.view === "work" ? work : list);
      ticks += 1;
      if (ticks % 5 === 0) loadBudget();
      if (ui.view === "lanes" && ticks % 15 === 0) loadLanes();
      if (ui.view === "work" && ticks % 15 === 0) loadWork();
      if (ui.view === "map" && ticks % 20 === 0) loadMap();
    }, 1000);
  }

  function close() {
    if (dialog.open) dialog.close();
  }

  dialog.addEventListener("close", () => {
    if (dialog.open) return;
    ui.seq++;
    ui.loading = false;
    clearInterval(ui.timer);
    clearTimeout(ui.reload);
    clearTimeout(ui.lanesTimer);
    ui.lanesSeq++;
    ui.timer = 0;
    ui.reload = 0;
    ui.lanesTimer = 0;
  });
  $("#fl-close").addEventListener("click", () => close());

  return { open, close, isOpen: () => dialog.open, onSnapshot, onMachine };
};
