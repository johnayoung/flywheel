"use strict";

window.FwHubModels = (() => {
  const FRESH_MS = 30000;
  const REFRESH_LOOK_MS = 2000;
  const REFRESH_LOOKS = 5;
  const OTHER = "...";
  const NOT_FOR_PASSWORD_MANAGERS = { "data-1p-ignore": "", "data-lpignore": "true", "data-bwignore": "" };

  const known = new Map();
  const asking = new Map();

  const key = ({ base = "", kind, account = "" }) => [base, kind, account].join("|");
  const peek = (from) => known.get(key(from))?.entry || null;

  function ask(api, from) {
    const at = key(from);
    if (asking.has(at)) return asking.get(at);
    const query = new URLSearchParams({ kind: from.kind });
    if (from.account) query.set("account", from.account);
    const asked = api("GET", `${from.base || ""}/api/models?${query}`)
      .then((answer) => (answer.agents || [])[0] || { models: [], error: "no answer for this agent" })
      .catch((error) => ({ models: [], ...peek(from), refreshing: false, error: error.message }))
      .then((entry) => {
        known.set(at, { entry, at: Date.now() });
        asking.delete(at);
        return entry;
      });
    asking.set(at, asked);
    return asked;
  }

  async function load(api, from, show) {
    const have = known.get(key(from));
    if (have) {
      show(have.entry);
      if (!have.entry.refreshing && Date.now() - have.at < FRESH_MS) return;
    }
    for (let look = 0; look < REFRESH_LOOKS; look++) {
      const entry = await ask(api, from);
      if (show(entry) === false || !entry.refreshing) return;
      await new Promise((done) => setTimeout(done, REFRESH_LOOK_MS));
    }
  }

  const tellsOpen = CSS.supports("selector(:open)");
  const isOpen = (select) => (tellsOpen ? select.matches(":open") : document.activeElement === select);
  const waiting = new WeakMap();
  const MAY_CLOSE = ["change", "blur", "click", "keyup"];
  function whenClosed(select, update) {
    if (!isOpen(select)) {
      waiting.delete(select);
      update();
      return;
    }
    const listening = waiting.has(select);
    waiting.set(select, update);
    if (listening) return;
    const look = () => setTimeout(() => {
      const next = waiting.get(select);
      if (next && isOpen(select)) return;
      for (const type of MAY_CLOSE) select.removeEventListener(type, look);
      waiting.delete(select);
      if (next) next();
    });
    for (const type of MAY_CLOSE) select.addEventListener(type, look);
  }

  function text({ id, label }) {
    const plain = (words) => words.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/-$/, "");
    if (plain(label) === plain(id)) return label;
    return label.endsWith(")") ? `${label} · ${id}` : `${label} (${id})`;
  }

  function place(select, options, chosen) {
    const now = [...select.options];
    if (now.length !== options.length || now.some((o, i) => o !== options[i])) select.replaceChildren(...options);
    if (!chosen.selected) chosen.selected = true;
  }

  const otherInput = (el) => el("input", { type: "text", maxLength: 100, placeholder: "full model id", spellcheck: false, autocomplete: "off", "aria-label": "Model id" });

  function picker(el, select, { other = null, onPick = () => {} } = {}) {
    const fallback = el("option", { value: "", textContent: "CLI default" });
    const failed = el("option", { value: "", textContent: "list could not be loaded", disabled: true });
    const free = el("option", { value: OTHER, textContent: "Other..." });
    const made = new Map();
    let entry = null;
    let defaultOffered = true;

    const option = (id, label) => {
      if (!made.has(id)) made.set(id, el("option", { value: id }));
      const node = made.get(id);
      if (node.textContent !== label) node.textContent = label;
      return node;
    };
    const typing = () => !!other && select.selectedOptions[0] === free;

    function draw(want) {
      const models = entry ? entry.models : [];
      const listed = models.map((m) => option(m.id, text(m)));
      const kept = want && !models.some((m) => m.id === want) ? [option(want, want)] : [];
      place(
        select,
        [...(defaultOffered || want === "" ? [fallback] : []), ...kept, ...listed, ...(entry && !models.length ? [failed] : []), ...(other ? [free] : [])],
        want === null ? free : want ? made.get(want) : fallback,
      );
      failed.title = (entry && entry.error) || "";
      if (!other) return;
      other.hidden = !typing();
      select.classList.toggle("with-other", typing());
    }
    const drawn = () => draw(typing() ? null : select.value);

    if (other) {
      for (const [name, value] of Object.entries(NOT_FOR_PASSWORD_MANAGERS)) other.setAttribute(name, value);
      other.addEventListener("input", onPick);
    }
    select.addEventListener("change", () => {
      if (other) drawn();
      if (typing()) other.focus();
      onPick();
    });
    draw("");

    return {
      value: () => (typing() ? other.value.trim() : select.value),
      typing,
      set(model, typed = false) {
        const id = (model || "").trim();
        if (other) other.value = typed ? id : "";
        draw(other && typed ? null : id);
      },
      setDefault(label) {
        defaultOffered = label !== null;
        if (defaultOffered && fallback.textContent !== label) fallback.textContent = label;
      },
      show(next) {
        entry = next;
        whenClosed(select, drawn);
      },
    };
  }

  const effortsOf = (entry, id) => (entry && entry.models.find((m) => m.id === id) || {}).efforts || null;

  function offerEfforts(el, select, choices, limits, onDrop = () => {}) {
    whenClosed(select, () => {
      const offered = choices.filter(([level]) => !level || limits.every((levels) => !levels || levels.includes(level)));
      const was = select.value;
      const now = [...select.options];
      const options = offered.map(([value, label]) => now.find((o) => o.value === value) || el("option", { value, textContent: label }));
      const kept = options.find((o) => o.value === was);
      place(select, options, kept || options[0]);
      if (!kept) onDrop(was);
    });
  }

  return { NOT_FOR_PASSWORD_MANAGERS, key, peek, load, otherInput, picker, effortsOf, offerEfforts };
})();
