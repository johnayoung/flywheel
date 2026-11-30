// flywheel hub: loops (vision M7, option A: the loop drawer). A drawer at
// the right, beside the session view: every loop on the hub, and one
// loop's state -- deliverables passing (the hero number, form checks
// apart), its stops (iteration, weekly quota, stall), its iteration track
// (kept, negative, reverted, failed, running), each iteration's checks
// (held-out ones labelled; the agent never saw them) and receipts (pages
// fetched, files edited, commands run, read from telemetry), and a note
// for the next iteration. Start, pause, and stop are the hub's; creating
// a loop is `fw hub loop new` (the empty state says how). Protocol:
// GET /api/loops, POST /api/loops/{id}/{start|pause|stop}, PUT
// /api/loops/{id}/note.
"use strict";

window.FwHubLoops = function (ctx) {
  const { el, icon, rawApi, openSession, toast } = ctx;
  const { dollars, plural } = window.FwHubFmt;
  const ui = { loops: [], pick: null, iteration: null, error: null, timer: null };

  const drawer = el("dialog", { id: "dlg-loops", className: "sheet lp-sheet", "aria-label": "Loops" });
  drawer.addEventListener("click", (event) => {
    if (event.target.closest("[data-close]") || event.target === drawer) drawer.close("cancel");
  });
  drawer.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !event.defaultPrevented) {
      event.preventDefault();
      drawer.close("cancel");
    }
  });
  drawer.addEventListener("close", () => {
    clearInterval(ui.timer);
    ui.timer = null;
  });
  document.body.append(drawer);

  async function load() {
    try {
      const page = await rawApi("GET", "/api/loops");
      ui.loops = page.loops || [];
      ui.error = null;
    } catch (e) {
      ui.error = e.message || String(e);
    }
    if (drawer.open) render();
  }

  function open(pick) {
    if (pick) ui.pick = pick;
    render();
    // Not modal: the session view beside it stays live.
    if (!drawer.open) drawer.show();
    load();
    clearInterval(ui.timer);
    ui.timer = setInterval(load, 3000);
  }

  async function act(lp, action) {
    try {
      await rawApi("POST", `/api/loops/${encodeURIComponent(lp.id)}/${action}`);
      await load();
    } catch (e) {
      toast(`Loop ${lp.name}: ${e.message || e}`, { timeout: 6000 });
    }
  }

  const deliverables = (lp) => lp.oracle.checks.filter((c) => c.kind === "deliverable");
  const heldOut = (lp) => lp.oracle.checks.filter((c) => c.held_out).length;
  const atIteration = (lp) => (lp.current ? lp.current.n : lp.iterations.length);
  const quotaUsed = (lp) => {
    const last = [...lp.iterations].reverse().find((i) => typeof i.quota_pct === "number");
    if (!last || typeof lp.quota_base !== "number") return null;
    return Math.max(0, last.quota_pct - lp.quota_base);
  };

  function head(lp) {
    const kicker = lp ? `loop · oracle v${lp.oracle.version} · driven by flywheel` : "loops";
    const title = lp
      ? el("h2", {}, lp.name, el("span", { className: "lp-it", textContent: ` it ${atIteration(lp)} of ${lp.stops.iterations}` }))
      : el("h2", { textContent: "Loops" });
    return el(
      "header",
      { className: "sheet-head fo-head lp-head" },
      el("div", { className: "fo-title" }, el("span", { className: "sheet-kicker", textContent: kicker }), title),
      el(
        "div",
        { className: "fo-head-actions" },
        lp ? el("button", { type: "button", className: "slab ghost", textContent: "All loops", onclick: () => { ui.pick = null; ui.iteration = null; render(); } }) : null,
        el("button", { type: "button", className: "icon", "data-close": true, title: "Close (Esc)", "aria-label": "Close loops" }, icon("x")),
      ),
    );
  }

  function list() {
    if (!ui.loops.length) {
      return el(
        "div",
        { className: "lp-empty" },
        el("p", { textContent: "No loops yet. A loop is a goal the hub pursues in iterations it drives itself, judged by checks the agent can't change, until a stop." }),
        el("pre", { className: "lp-cmd", textContent: 'fw hub loop new research --goal "..." \\\n  --check D-1="test -f report.md" --held-out D-2="./grade.sh" --start' }),
      );
    }
    return el(
      "ol",
      { className: "lp-list", "aria-label": "Loops" },
      ...ui.loops.map((lp) => el(
        "li",
        {},
        el(
          "button",
          { type: "button", className: "lp-row", onclick: () => { ui.pick = lp.id; ui.iteration = null; render(); } },
          el("span", { className: `lp-state ${lp.state}`, textContent: lp.state }),
          el("b", { textContent: lp.name }),
          el("span", { className: "lp-sub", textContent: `it ${atIteration(lp)}/${lp.stops.iterations} · ${lp.best} of ${deliverables(lp).length} delivered${lp.stop_reason ? ` · ${lp.stop_reason}` : ""}` }),
        ),
      )),
    );
  }

  function tiles(lp) {
    const total = deliverables(lp).length;
    const held = heldOut(lp);
    const used = quotaUsed(lp);
    const forms = lp.oracle.checks.filter((c) => c.kind === "form");
    const last = lp.iterations[lp.iterations.length - 1];
    const formPass = last ? forms.filter((c) => last.results.some((r) => r.id === c.id && r.passed)).length : 0;
    const ran = atIteration(lp);
    return el(
      "div",
      { className: "lp-tiles" },
      el(
        "section",
        { className: "lp-tile" },
        el("h3", { textContent: "delivered" }),
        el("p", { className: "lp-hero" }, String(lp.best), el("span", { textContent: ` of ${total}` })),
        el("p", { className: "lp-sub", textContent: lp.goal.split("\n")[0] }),
        held ? el("p", { className: "lp-sub", textContent: `${plural(held, "held-out check")} you can see, the agent can't` }) : null,
      ),
      el(
        "section",
        { className: "lp-tile" },
        el("h3", { textContent: "stops" }),
        el("p", { className: "lp-stops", textContent: `it ${ran}/${lp.stops.iterations} · quota ${used === null ? "?" : `${used.toFixed(1)}%`}/${lp.stops.quota_pct}% · stall ${lp.stall}/${lp.stops.stall}` }),
        el("div", { className: "lp-bar", role: "progressbar", "aria-valuemin": 0, "aria-valuemax": lp.stops.iterations, "aria-valuenow": ran }, el("i", { style: `width:${Math.min(100, (100 * ran) / lp.stops.iterations)}%` })),
        el("p", { className: "lp-sub", textContent: `${forms.length ? `form checks ${formPass}/${forms.length} · ` : ""}${lp.state}${lp.stop_reason ? `: ${lp.stop_reason}` : ""}` }),
      ),
    );
  }

  function actions(lp) {
    const buttons = [];
    if (lp.state === "running") buttons.push(el("button", { type: "button", className: "slab ghost", textContent: lp.current ? `Pause after it ${lp.current.n}` : "Pause", onclick: () => act(lp, "pause") }));
    if (["draft", "paused", "stopped"].includes(lp.state)) buttons.push(el("button", { type: "button", className: "slab", textContent: lp.state === "draft" ? "Start" : "Resume", onclick: () => act(lp, "start") }));
    if (["running", "paused", "draft"].includes(lp.state)) buttons.push(el("button", { type: "button", className: "slab danger", textContent: "Stop", onclick: () => act(lp, "stop") }));
    buttons.push(el("span", { className: "lp-oracle", title: lp.oracle.checks.map((c) => `${c.id} (${c.kind}${c.held_out ? ", held out" : ""}): ${c.command}`).join("\n"), textContent: `Oracle v${lp.oracle.version}: ${plural(lp.oracle.checks.length, "check")}` }));
    return el("div", { className: "lp-actions" }, ...buttons);
  }

  function track(lp) {
    const cells = [];
    for (let n = 1; n <= lp.stops.iterations; n += 1) {
      const row = lp.iterations.find((i) => i.n === n);
      const running = lp.current && lp.current.n === n;
      const cls = row ? row.outcome : running ? "running" : "future";
      cells.push(el("button", {
        type: "button",
        className: `lp-cell ${cls}${ui.iteration === n ? " on" : ""}`,
        textContent: String(n),
        disabled: !row,
        title: row ? `it ${n}: ${row.outcome}, ${row.why}` : running ? `it ${n}: ${lp.current.phase}` : `it ${n}`,
        onclick: () => { ui.iteration = ui.iteration === n ? null : n; render(); },
      }));
    }
    const legend = ["kept", "negative", "reverted", "failed", "running"].map((k) => el("span", { className: `lp-key ${k}`, textContent: k }));
    return el("section", { className: "lp-block" }, el("h3", { textContent: "iterations" }), el("div", { className: "lp-track" }, ...cells), el("div", { className: "lp-legend" }, ...legend));
  }

  function iterationDetail(lp, row) {
    const checks = el("ul", { className: "lp-checks" }, ...row.results.map((r) => {
      const check = lp.oracle.checks.find((c) => c.id === r.id) || {};
      return el(
        "li",
        { className: r.passed ? "pass" : "fail" },
        el("b", { textContent: `${r.passed ? "PASS" : "FAIL"} ${r.id}` }),
        el("span", { className: "lp-sub", textContent: ` ${check.kind || ""}${check.held_out ? ", held out (not shown to the agent)" : ""} · ${r.status}` }),
        r.output ? el("pre", { className: "lp-out", textContent: r.output }) : null,
      );
    }));
    const receipts = row.receipts || {};
    const listOf = (title, items, link) => (items && items.length
      ? el("div", { className: "lp-receipts" }, el("h4", { textContent: `${title} (${items.length})` }), el("ul", {}, ...items.map((x) => el("li", {}, link && /^https?:/.test(x) ? el("a", { href: x, target: "_blank", rel: "noopener noreferrer", textContent: x }) : x))))
      : null);
    return el(
      "section",
      { className: "lp-block lp-detail" },
      el("h3", { textContent: `iteration ${row.n}: ${row.outcome}` }),
      el("p", { textContent: row.why }),
      el(
        "p",
        { className: "lp-sub" },
        `${plural(receipts.calls || 0, "tool call")}${row.cost_usd ? ` · ${dollars(row.cost_usd)}` : ""} · oracle v${row.oracle_version}${row.note ? ` · ran under the note "${row.note}"` : ""} · `,
        row.session ? el("button", { type: "button", className: "text-btn", textContent: `open ${row.session_name}`, onclick: () => { drawer.close(); openSession(row.session); } }) : "",
      ),
      checks,
      listOf("fetched", receipts.fetched, true),
      listOf("edited", receipts.edited),
      listOf("commands", receipts.commands),
      row.ending ? el("blockquote", { className: "lp-ending", textContent: row.ending }) : null,
    );
  }

  function ledger(lp) {
    const rows = [...lp.iterations].reverse().slice(0, 12);
    if (!rows.length) return null;
    return el("ol", { className: "lp-ledger" }, ...rows.map((row) => el(
      "li",
      { onclick: () => { ui.iteration = row.n; render(); } },
      el("span", { className: "lp-n", textContent: String(row.n) }),
      el("i", { className: `lp-swatch ${row.outcome}` }),
      el("span", { className: "lp-why" }, el("b", { textContent: row.outcome }), ` ${row.why}`),
      el("span", { className: "lp-sub", textContent: `${row.delivered} delivered${row.cost_usd ? ` · ${dollars(row.cost_usd)}` : ""}` }),
    )));
  }

  function noteBox(lp) {
    if (["done", "stopped"].includes(lp.state)) return null;
    const n = (lp.current ? lp.current.n : lp.iterations.length) + 1;
    const area = el("textarea", { className: "lp-note-text", rows: 2, placeholder: "A note, not a goal change: what the next iteration should try or avoid.", value: lp.note || "" });
    return el(
      "section",
      { className: "lp-note" },
      el("label", {}, el("b", { textContent: `Note for it ${n}: ` }), area),
      el(
        "div",
        { className: "lp-note-foot" },
        el("span", { className: "lp-sub", textContent: "Shown in its prompt and on its ledger row." }),
        el("button", {
          type: "button",
          className: "slab",
          textContent: `Queue for it ${n}`,
          onclick: async () => {
            try {
              await rawApi("PUT", `/api/loops/${encodeURIComponent(lp.id)}/note`, { note: area.value });
              await load();
            } catch (e) {
              toast(`Note: ${e.message || e}`, { timeout: 6000 });
            }
          },
        }),
      ),
    );
  }

  function render() {
    const lp = ui.pick && ui.loops.find((l) => l.id === ui.pick);
    const body = el("div", { className: "fo-body lp-body" });
    if (ui.error) body.append(el("p", { className: "fo-error", textContent: ui.error }));
    if (!lp) body.append(list());
    else {
      const row = ui.iteration && lp.iterations.find((i) => i.n === ui.iteration);
      body.append(tiles(lp), actions(lp), track(lp));
      if (row) body.append(iterationDetail(lp, row));
      const rows = ledger(lp);
      if (rows) body.append(rows);
      if (lp.current) body.append(el("p", { className: "lp-sub" }, `it ${lp.current.n} ${lp.current.phase === "working" ? "works in" : "is being checked:"} `, el("button", { type: "button", className: "text-btn", textContent: lp.current.session_name, onclick: () => { drawer.close(); openSession(lp.current.session); } })));
    }
    const note = lp ? noteBox(lp) : null;
    // A note being typed is not redrawn under the cursor.
    const typing = drawer.querySelector(".lp-note-text") === document.activeElement;
    if (typing && note) {
      drawer.replaceChildren(head(lp), body, drawer.querySelector(".lp-note"));
    } else {
      drawer.replaceChildren(...[head(lp), body, note].filter(Boolean));
    }
  }

  return { open, load, isOpen: () => drawer.open };
};
