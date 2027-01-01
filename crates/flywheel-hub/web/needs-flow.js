"use strict";

window.FwHubNeedsFlow = function ({ el, ctx, reply, drafts, redraw, replyArea, startSuccessor, approveStart, startWhere }) {
  const INLINE = /(`+)([^`]|[^`][\s\S]*?[^`])\1(?!`)|\*\*(?=\S)([\s\S]*?\S)\*\*|__(?=\S)([\s\S]*?\S)__(?!\w)|\*(?=[^\s*])([\s\S]*?[^\s*])\*(?!\*)|(?<![\w_])_(?=[^\s_])([\s\S]*?[^\s_])_(?![\w_])|\[([^\]\n]+)\]\(([^)\s]+)\)|(https?:\/\/[^\s<>()]*[^\s<>().,;:!?'"`*_])/g;

  function node(tag, className, kids) {
    const n = document.createElement(tag);
    if (className) n.className = className;
    for (const k of kids || []) n.append(k);
    return n;
  }

  function safeHref(url) {
    return /^(https?:\/\/|mailto:)/i.test(url) ? url : null;
  }

  function link(text, url) {
    const href = safeHref(url);
    if (!href) return [text];
    const a = node("a", "", [text]);
    a.href = href;
    a.target = "_blank";
    a.rel = "noopener noreferrer";
    return [a];
  }

  function inline(text) {
    const out = [];
    let at = 0;
    for (const m of text.matchAll(INLINE)) {
      if (m.index > at) out.push(text.slice(at, m.index));
      if (m[1]) out.push(node("code", "", [m[2].replace(/^ (.*) $/s, "$1")]));
      else if (m[3] || m[4]) out.push(node("strong", "", inline(m[3] || m[4])));
      else if (m[5] || m[6]) out.push(node("em", "", inline(m[5] || m[6])));
      else if (m[7]) {
        const kids = inline(m[7]);
        const made = link("", m[8]);
        if (typeof made[0] === "string") out.push(...kids, ` (${m[8]})`);
        else {
          made[0].replaceChildren(...kids);
          out.push(made[0]);
        }
      } else if (m[9]) out.push(...link(m[9], m[9]));
      at = m.index + m[0].length;
    }
    if (at < text.length) out.push(text.slice(at));
    return out;
  }

  function lines(text) {
    const out = [];
    text.split("\n").forEach((line, i) => {
      if (i) out.push(document.createElement("br"));
      out.push(...inline(line));
    });
    return out;
  }

  const ITEM = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/;

  function list(rows) {
    const width = (row) => ITEM.exec(row)[1].replace(/\t/g, "    ").length;
    const stack = [{ indent: width(rows[0]), kids: [] }];
    let last = null;
    for (const row of rows) {
      const m = ITEM.exec(row);
      if (!m) {
        if (last) last.text += `\n${row.trim()}`;
        continue;
      }
      const indent = width(row);
      const top = stack[stack.length - 1];
      if (indent > top.indent + 1 && top.kids.length) stack.push({ indent, kids: top.kids.at(-1).kids });
      else while (stack.length > 1 && indent < stack[stack.length - 1].indent) stack.pop();
      last = { text: m[3], ordered: /\d/.test(m[2]), start: parseInt(m[2], 10), kids: [] };
      stack[stack.length - 1].kids.push(last);
    }
    return build(stack[0].kids);
  }

  function build(items) {
    const groups = [];
    for (const item of items) {
      const last = groups.at(-1);
      if (last && last.ordered === item.ordered) last.items.push(item);
      else groups.push({ ordered: item.ordered, items: [item] });
    }
    return groups.map((g) => {
      const l = node(g.ordered ? "ol" : "ul", "", g.items.map((item) => node("li", "", [...lines(item.text), ...build(item.kids)])));
      if (g.ordered && g.items[0].start > 1) l.start = g.items[0].start;
      return l;
    });
  }

  function markdown(source) {
    const text = String(source || "").replace(/\r\n?/g, "\n");
    const out = [];
    const rows = text.split("\n");
    let para = [];
    const flush = () => {
      if (para.length) out.push(node("p", "", lines(para.join("\n"))));
      para = [];
    };
    for (let i = 0; i < rows.length; i++) {
      const row = rows[i];
      const fence = /^\s*(`{3,}|~{3,})/.exec(row);
      if (fence) {
        flush();
        const body = [];
        for (i++; i < rows.length && !rows[i].trim().startsWith(fence[1]); i++) body.push(rows[i]);
        out.push(node("pre", "", [node("code", "", [body.join("\n")])]));
        continue;
      }
      if (!row.trim()) {
        flush();
        continue;
      }
      const heading = /^\s{0,3}#{1,6}\s+(.*?)\s*#*\s*$/.exec(row);
      if (heading) {
        flush();
        out.push(node("p", "md-h", [node("strong", "", inline(heading[1]))]));
        continue;
      }
      if (ITEM.test(row) && (!para.length || !/^\s/.test(row))) {
        flush();
        const block = [row];
        while (i + 1 < rows.length && rows[i + 1].trim() && !/^\s*(`{3,}|~{3,})/.test(rows[i + 1]) && (ITEM.test(rows[i + 1]) || /^\s/.test(rows[i + 1]))) block.push(rows[++i]);
        out.push(...list(block));
        continue;
      }
      para.push(row.replace(/^\s*>\s?/, ""));
    }
    flush();
    return out;
  }

  const kindOf = (q) => q.type || "choice";
  const optionsOf = (q) => (q.options || []).map((o) => (typeof o === "string" ? { label: o } : o));
  const flows = new Map();
  const keyOf = (j) => (j < 9 ? String(j + 1) : "");
  const NO_ANSWER = "(no answer)";
  const SKIPPED = "(skipped)";
  const ANSWER_OR_SKIP = "Answer this, or Skip.";
  const labelOf = (q) => (q.theme || q.text).replace(/\s*[?:]+\s*$/, "");

  function freshAnswer(q) {
    const t = kindOf(q);
    if (t === "multi") return { set: [...(q.recommended_set || [])], own: "" };
    if (t === "text") return { text: q.default || "", skipped: false };
    if (t === "output") return { text: "", skipped: false };
    return { pick: q.recommended ?? null, own: "", mine: false, skipped: false };
  }

  const skippable = (q) => {
    const t = kindOf(q);
    return t === "text" || t === "output" || ((t === "choice" || t === "confirm") && !hasRecommendation(q));
  };

  function hasRecommendation(q) {
    const t = kindOf(q);
    if (t === "multi") return Array.isArray(q.recommended_set);
    if (t === "text") return !!q.default;
    if (t === "output") return false;
    return q.recommended != null;
  }

  function answered(q, a) {
    const t = kindOf(q);
    if (t === "multi" || a.skipped) return true;
    if (t === "text" || t === "output") return !!a.text.trim();
    if (t === "confirm") return a.pick != null;
    return a.mine ? !!a.own.trim() : a.pick != null && !!optionsOf(q)[a.pick];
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
    if (!answered(q, a)) return { said: NO_ANSWER, missing: true };
    if (a.skipped) return { said: SKIPPED, skipped: true };
    if (t === "confirm") return { said: a.pick === 0 ? "Yes" : "No", rec: a.pick === q.recommended };
    if (t === "output") return { said: a.text.replace(/^(\s*\n)+/, "").replace(/\s+$/, ""), block: true };
    if (t === "text") {
      const text = a.text.trim();
      return { said: text, rec: text === String(q.default || "").trim() };
    }
    if (a.mine) return { said: a.own.trim() };
    const o = opts[a.pick];
    return o ? { said: o.label, rec: a.pick === q.recommended } : { said: NO_ANSWER, missing: true };
  }

  function wireAnswer(q, a) {
    const t = kindOf(q);
    if (t === "multi") return a.own.trim() ? { indices: [...a.set], text: a.own } : { indices: [...a.set] };
    if (a.skipped) return { skipped: true };
    if (t === "confirm") return { yes: a.pick === 0 };
    if (t === "text" || t === "output") return { text: a.text };
    return a.mine ? { text: a.own } : { index: a.pick };
  }

  function answersOf(ask, f, note) {
    const extra = String(note || "").trim();
    return { answers: ask.questions.map((q, i) => wireAnswer(q, f.answers[i])), ...(extra ? { note: extra } : {}) };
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

  function refocus(root, selector) {
    if (!root || !root.isConnected) return;
    const target = (selector && (typeof selector === "string" ? root.querySelector(selector) : selector)) || root;
    target.focus({ preventScroll: true });
    root.scrollIntoView({ block: window.matchMedia("(max-width: 760px)").matches ? "start" : "nearest" });
    reveal(root);
  }

  function scroller(node) {
    for (let n = node.parentElement; n; n = n.parentElement) {
      const y = getComputedStyle(n).overflowY;
      if ((y === "auto" || y === "scroll") && n.scrollHeight > n.clientHeight) return n;
    }
    return document.scrollingElement;
  }

  function reveal(root) {
    if (!root || !root.isConnected) return;
    const field = root.contains(document.activeElement) && document.activeElement.matches(".attn-field, .attn-own-text, .attn-reply-input") ? document.activeElement : root.querySelector(".attn-field");
    const bar = root.querySelector(".attn-flow-nav");
    if (!field || !bar || getComputedStyle(bar).position !== "sticky") return;
    const box = field.getBoundingClientRect();
    const view = window.visualViewport ? window.visualViewport.height : window.innerHeight;
    const cover = Math.min(bar.getBoundingClientRect().top, view) - 8;
    if (box.bottom > cover) scroller(root).scrollBy(0, Math.min(box.bottom - cover, box.top - 8));
  }

  function settle(event) {
    const root = event.currentTarget;
    requestAnimationFrame(() => reveal(root));
    if (!window.visualViewport) return;
    const again = () => reveal(root);
    window.visualViewport.addEventListener("resize", again, { once: true });
    setTimeout(() => window.visualViewport.removeEventListener("resize", again), 1000);
  }

  function say(root, f, text) {
    f.error = text;
    const nav = root && root.querySelector(".attn-flow-nav");
    if (!nav) return redraw();
    let err = root.querySelector(".attn-step-err");
    if (!err) {
      err = el("p", { className: "attn-step-err", role: "alert" });
      nav.before(err);
    }
    err.textContent = text;
  }

  function stepFocus(q) {
    const t = kindOf(q);
    return t === "text" || t === "output" ? ".attn-field" : null;
  }

  const coarse = () => window.matchMedia("(pointer: coarse)").matches;

  function stepTarget(root) {
    const field = root.querySelector(".attn-q .attn-field");
    if (field) return coarse() ? root : field;
    const rows = [...root.querySelectorAll(".attn-q .attn-choice")];
    const row = rows.find((r) => r.querySelector("input:checked")) || rows.find((r) => r.querySelector(".sp-rec")) || rows[0];
    if (row) return row.querySelector("input");
    return root.querySelector(".attn-q .attn-big.picked") || root.querySelector(".attn-q .attn-big") || root;
  }

  function cardTarget(card) {
    const stepper = card.querySelector(".attn-flow");
    if (stepper) return stepTarget(stepper);
    const big = card.querySelector(".attn-approve .attn-big.picked") || card.querySelector(".attn-approve .attn-big");
    if (big) return big;
    const text = card.querySelector(".attn-reply-input");
    if (text) return coarse() ? null : text;
    return card.querySelector("button");
  }

  function go(ask, f, k, root, error = null) {
    f.error = error;
    f.step = k;
    f.seen.add(k);
    redraw();
    refocus(root, root && root.isConnected ? stepTarget(root) : null);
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
    const open = ask.questions.findIndex((q, i) => !answered(q, f.answers[i]));
    if (open >= 0) {
      go(ask, f, open, root, ANSWER_OR_SKIP);
      return;
    }
    reply(session, answersOf(ask, f, noted(ask) ? drafts.get(f.key) : ""), root, ask);
  }

  function next(session, ask, f, root) {
    const n = ask.questions.length;
    if (f.step < n) {
      const q = ask.questions[f.step];
      const bad = problem(q, f.answers[f.step], root && root.querySelector(".attn-field")) || (answered(q, f.answers[f.step]) ? null : ANSWER_OR_SKIP);
      if (bad) {
        f.error = bad;
        redraw();
        refocus(root, stepFocus(q) || null);
        return;
      }
    }
    if (n === 1 || f.step >= n) sendFlow(session, ask, f, root);
    else go(ask, f, f.step + 1, root);
  }

  function skip(session, ask, f, root) {
    const q = ask.questions[f.step];
    f.answers[f.step] = { ...freshAnswer(q), text: "", pick: null, skipped: true };
    if (ask.questions.length === 1) sendFlow(session, ask, f, root);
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
    a.skipped = false;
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
        a.skipped = false;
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
              a.skipped = false;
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
        if (a.text.trim()) a.skipped = false;
        if (f.error) {
          f.error = null;
          const err = event.target.closest(".attn-flow").querySelector(".attn-step-err");
          if (err) err.remove();
          event.target.removeAttribute("aria-invalid");
        }
      },
    };
    if (format === "long") return el("textarea", { ...common, rows: 4 });
    if (format === "number")
      common.onkeydown = (event) => {
        if (event.key.length !== 1 || event.ctrlKey || event.metaKey || event.altKey || /[\d.,+\-eE]/.test(event.key)) return;
        event.preventDefault();
        say(event.target.closest(".attn-flow"), f, `"${event.key}" is not a number: type digits, like 42 or 3.5.`);
        event.target.setAttribute("aria-invalid", "true");
      };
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
          oninput: (event) => {
            a.text = event.target.value;
            if (a.text.trim()) a.skipped = false;
          },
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
          const { said, rec, block, missing, skipped } = answerLine(q, f.answers[i]);
          return el(
            "li",
            {},
            el(
              "button",
              {
                type: "button",
                className: `attn-review-row${missing ? " missing" : ""}`,
                title: missing ? "Answer this, or Skip it" : "Change this answer",
                onclick: (event) => go(ask, f, i, event.currentTarget.closest(".attn-flow")),
              },
              el("span", { className: "attn-q-n", textContent: String(i + 1) }),
              el("span", { className: "attn-review-label", textContent: q.theme || q.text }),
              el(
                "span",
                { className: `attn-review-said${missing || skipped ? " none" : ""}${block ? " mono" : ""}` },
                said,
                rec ? el("span", { className: "sp-rec", textContent: "recommended" }) : null,
                missing ? el("span", { className: "sp-rec attn-flag", textContent: "needs an answer" }) : null,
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
    if (target === root && event.key.length === 1) {
      const field = root.querySelector(".attn-q .attn-field");
      if (field) {
        field.focus({ preventScroll: true });
        return;
      }
    }
    const q = ask.questions[f.step];
    const t = kindOf(q);
    const k = event.key.toLowerCase();
    if (t === "confirm") {
      const j = k === "y" || k === "1" ? 0 : k === "n" || k === "2" ? 1 : -1;
      if (j < 0) return;
      done();
      f.answers[f.step].pick = j;
      f.answers[f.step].skipped = false;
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
    const take = anyRec && !review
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
    const skipper =
      !review && skippable(ask.questions[f.step])
        ? el("button", {
            type: "button",
            className: "text-btn attn-skip",
            textContent: "Skip",
            title: `Send "${SKIPPED}" for this one`,
            onclick: (event) => skip(session, ask, f, event.currentTarget.closest(".attn-flow")),
          })
        : null;
    const sendLabel = single ? "Send" : "Send answers";
    const nav = el(
      "div",
      { className: "attn-flow-nav" },
      !single && f.step > 0
        ? el("button", { type: "button", className: "slab ghost attn-back", textContent: "Back", title: "Previous question (Shift+Tab)", onclick: (event) => go(ask, f, f.step - 1, event.currentTarget.closest(".attn-flow")) })
        : null,
      take,
      el("span", { className: "sp-spacer" }),
      skipper,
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
        onfocusin: settle,
      },
      progress,
      review ? reviewBody(session, ask, f) : questionBody(session, ask, f, f.step),
      f.error ? el("p", { className: "attn-step-err", role: "alert", textContent: f.error }) : null,
      single && t !== "text" && t !== "output" ? noteBox(session, ask, f) : null,
      nav,
    );
  }

  function prune(asked) {
    for (const key of flows.keys()) if (!asked.has(key)) flows.delete(key);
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

  function recommendedOption(opts, recommendation) {
    const rec = String(recommendation || "").trim().toLowerCase();
    if (!rec || !opts.length) return -1;
    const labels = opts.map((o) => o.trim().toLowerCase());
    const exact = labels.indexOf(rec);
    if (exact >= 0) return exact;
    let best = -1;
    labels.forEach((label, i) => {
      if (label && rec.startsWith(label) && /^[\s\p{P}]/u.test(rec.slice(label.length)) && (best < 0 || label.length > labels[best].length)) best = i;
    });
    return best >= 0 ? best : 0;
  }

  function approvalBox(session, ask) {
    const opts = (ask.options || []).length ? ask.options : ["Approve", "Reject"];
    const pick = recommendedOption(opts, ask.recommendation);
    return el(
      "div",
      { className: "attn-big-row attn-approve" },
      opts.map((option, i) => {
        const on = i === pick;
        return el(
          "button",
          { type: "button", className: `slab attn-big${on ? " picked" : " ghost"}`, title: `Reply "${option}"`, onclick: (event) => reply(session, option, event.currentTarget.closest(".attn-ask"), ask) },
          el("b", { textContent: option }),
          on ? el("span", { className: "sp-rec", textContent: "recommended" }) : null,
        );
      }),
    );
  }

  const pendingDiscussions = new Set();

  function discussion(session, ask, plain) {
    if (ask.source === "dialog" || ask.kind === "handoff" || ask.live) return null;
    const step = ask.questions?.length ? flowOf(session, ask).step : 0;
    const key = `${session.id}:${ask.since}:chat:${step}`;
    const active = drafts.has(key);
    const sending = pendingDiscussions.has(key);
    const topic = ask.questions?.[step]?.text || ask.text;
    const toggle = (event, seed) => {
      const card = event.currentTarget.closest(".attn-ask");
      if (active) drafts.delete(key);
      else drafts.set(key, seed);
      redraw();
      card.querySelector(active ? ".attn-discuss button" : ".attn-chat textarea")?.focus();
    };
    const options = "Suggest 3-5 viable options with tradeoffs. Which would you recommend and why?";
    return el("div", { className: "attn-discussion", dataset: { id: key } },
      el("div", { className: "attn-discuss" },
        el("button", {
          type: "button", className: "text-btn", "aria-expanded": String(active),
          disabled: sending, textContent: active ? "Cancel chat" : "Chat about this", onclick: (event) => toggle(event, ""),
        }),
        plain && !active ? el("button", {
          type: "button", className: "text-btn", textContent: "Ask for options", onclick: (event) => toggle(event, options),
        }) : null,
      ),
      active ? el("div", { className: "attn-chat" },
        el("p", { textContent: ask.questions?.[step] ? `Discuss “${topic}” before deciding.` : "Ask the session for clarification before deciding." }),
        el("form", {
          className: sending ? "attn-reply busy" : "attn-reply",
          onsubmit: async (event) => {
            event.preventDefault();
            const form = event.currentTarget;
            const question = form.querySelector("textarea").value.trim();
            if (!question || pendingDiscussions.has(key)) return;
            const prompt = `Discussion only. I have not decided or approved anything. Regarding “${topic}”:\n${question}\nAnswer this first, then ask me again using structured questions. Wait for my decision before acting.`;
            pendingDiscussions.add(key);
            try {
              redraw();
              await reply(session, prompt, form, ask, key);
            } finally {
              pendingDiscussions.delete(key);
              redraw();
            }
          },
        },
        replyArea({
          rows: 2, readOnly: sending, value: drafts.get(key), placeholder: "What would you like to know?",
          "aria-label": `Question about ${topic}`, oninput: (event) => drafts.set(key, event.target.value),
        }),
        el("button", { type: "submit", className: "slab", disabled: sending, textContent: sending ? "Sending…" : "Ask" })),
      ) : null,
    );
  }

  function askBox(session, ask, parts) {
    const asked = !!(ask.questions && ask.questions.length);
    const approval = !asked && ask.kind !== "handoff" && (ask.hold === "awaiting_approval" || (ask.kind === "decide" && (ask.options || []).length === 2));
    const recommended = (ask.recommendation || "").trim();
    const shown = approval && (ask.options || []).some((o) => o.trim() === recommended);
    return el(
      "div",
      { className: `attn-ask${asked && flowOf(session, ask).step > 0 ? " later-step" : ""}`, dataset: { ask: `${session.id}:${ask.since}` } },
      parts.head,
      unarrived(askKey(session.id, ask.since)) ? el("p", { className: "attn-prev attn-unarrived", textContent: `Your reply did not seem to arrive: ${session.name} is still asking. Send it again.` }) : null,
      parts.about,
      parts.context,
      asked || shown ? null : parts.rec,
      parts.previous,
      ask.command ? commandBlock(ask.command) : null,
      parts.handoff,
      approval ? approvalBox(session, ask) : null,
      !approval && ask.options?.length ? el("div", { className: "attn-choices" }, parts.chips()) : null,
      asked ? flowBox(session, ask) : parts.form(approval ? "Or say something else" : ""),
      discussion(session, ask, !asked && !ask.options?.length && ask.kind === "answer"),
      el("div", { className: "attn-options" }, parts.later, asked ? openChip(session) : null),
    );
  }

  const claimed = new Map();

  function cardId(card) {
    const stepper = card.querySelector(".attn-flow");
    const ask = card.querySelector(".attn-ask");
    return stepper ? stepper.dataset.id : ask && ask.dataset.ask ? `ask:${ask.dataset.ask}` : `li:${card.dataset.id || ""}`;
  }

  function claim(container) {
    if (!container || container.hidden) return;
    const ask = container.querySelector(".attn-ask");
    const card = ask && (ask.closest(".attn-list > li") || ask);
    const id = card ? cardId(card) : "";
    if (claimed.get(container) === id) return;
    claimed.set(container, id);
    if (!card) return;
    const active = document.activeElement;
    const inCard = active && active.closest ? active.closest(".attn-list > li") : null;
    if (inCard && container.contains(inCard) && inCard.querySelector(".attn-ask") && active !== inCard.querySelector(".attn-flow")) return;
    if (!active || active === document.body || active.closest("#terminal, #pane-park") || container.contains(active)) {
      const target = cardTarget(card);
      if (target) target.focus({ preventScroll: true });
    }
  }

  function hasFocus(container) {
    const ask = container.querySelector(".attn-ask");
    if (!ask) return false;
    if (container.contains(document.activeElement)) return true;
    const target = cardTarget(ask.closest(".attn-list > li") || ask);
    if (target) target.focus({ preventScroll: true });
    return !!target;
  }

  function focusCard(scope, li) {
    const target = cardTarget(li) || li.querySelector(".attn-flow");
    if (!target) return;
    target.focus({ preventScroll: true });
    li.scrollIntoView({ block: "nearest" });
    claimed.set(scope, cardId(li));
  }

  const ANSWER_WAIT = 60000;
  const sent = new Map();
  const askKey = (id, since) => `${id}:${since}`;
  const held = (reply) => {
    if (!reply.queued) return false;
    const session = ctx.state.sessions.find((s) => s.id === reply.session);
    return !!(session && session.queue && session.queue.pending);
  };
  const pending = (key) => {
    const reply = sent.get(key);
    return !!reply && (performance.now() - reply.at < ANSWER_WAIT || held(reply));
  };
  const unarrived = (key) => {
    const reply = sent.get(key);
    return !!reply && performance.now() - reply.at >= ANSWER_WAIT && !held(reply);
  };

  function advance(session, ask, anchor, many, close, result) {
    if (ask) {
      sent.set(askKey(session.id, ask.since), { at: performance.now(), session: session.id, queued: result === "queued" });
      setTimeout(redraw, ANSWER_WAIT + 100);
    }
    if (!anchor || !anchor.isConnected) return;
    if (!anchor.closest("#decide")) return focusNext(anchor);
    if (many > 1) return;
    const next = document.getElementById("decide-next");
    if (next.hidden) close();
    else next.querySelector("button").click();
  }

  function focusNext(anchor) {
    const scope = anchor.closest(".attention");
    const card = anchor.closest(".attn-list > li");
    if (!scope || !card) return;
    const done = (li) => {
      const ask = li.querySelector(".attn-ask[data-ask]");
      return !!ask && pending(ask.dataset.ask);
    };
    const waiting = [...scope.querySelectorAll(".attn-list > li")].filter((li) => li.querySelector(".attn-ask"));
    const at = waiting.indexOf(card);
    const to = [...waiting.slice(at + 1), ...waiting.slice(0, Math.max(0, at))].find((li) => li !== card && !done(li));
    if (to) focusCard(scope, to);
    else if (anchor.closest("#dlg-needs")) anchor.closest("dialog").close();
  }

  function hold(row) {
    const stepper = row.closest("#dlg-needs") && row.closest("li").querySelector(".attn-flow");
    if (!stepper) return false;
    (stepTarget(stepper) || stepper).focus({ preventScroll: true });
    stepper.scrollIntoView({ block: "nearest" });
    return true;
  }

  function openChip(session) {
    return el("button", {
      type: "button",
      className: "chip attn-open-session",
      textContent: "Open session",
      title: `Open ${session.name}'s terminal`,
      onclick: (event) => {
        const sheet = event.currentTarget.closest("dialog");
        if (sheet) sheet.close();
        ctx.openSession(session.id);
      },
    });
  }

  async function dismiss(session, pending, button, after) {
    const sure = await ctx.confirm({
      kicker: "handoff",
      title: `Dismiss ${session.name}'s handoff?`,
      body: `The proposed session${pending.name ? ` "${pending.name}"` : ""} is not started and its prompt is dropped.`,
      ok: "Dismiss",
    });
    if (!sure) return;
    if (button) button.disabled = true;
    try {
      await ctx.api("DELETE", `/api/sessions/${encodeURIComponent(session.id)}/handoffs/${encodeURIComponent(pending.id)}`);
      if (after) after();
      await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not dismissed: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  let successorSeq = 0;
  let modelsSeq = 0;
  let successorModels = null;
  async function successorAccounts(session, kind) {
    const seq = ++successorSeq;
    const select = ctx.$("#sc-account");
    const own = kind === session.kind ? session.account || "" : "";
    select.replaceChildren(el("option", { value: "", textContent: own || "CLI login" }));
    select.disabled = true;
    if (session.machine) return;
    const shared = window.FwHubAccounts;
    const agent = (await shared.agents(ctx.api, "", kind)).find((a) => a.kind === kind);
    if (seq !== successorSeq || !agent || !agent.accounts.length) return;
    shared.fill(select, el, agent.accounts, own);
    select.options[0].value = "default";
    if (!own) select.value = "default";
    else if (select.value !== own) {
      select.prepend(el("option", { value: "", textContent: `${own} (not ready)` }));
      select.value = "";
    }
    select.disabled = false;
  }

  function successorRuns(session, pending, start) {
    ctx.$("#sc-runs").hidden = !!start;
    if (start) return;
    const agents = window.FwHubAgents;
    const agent = ctx.$("#sc-agent");
    if (!successorModels) successorModels = window.FwHubModels.picker(el, ctx.$("#sc-model"), { other: ctx.$("#sc-model-other") });
    const models = successorModels;
    const offered = pending.kind || session.kind;
    agent.replaceChildren(...agents.list.map(({ kind, label }) => el("option", { value: kind, textContent: label })));
    agent.value = offered;
    const list = (kind, login) => {
      const from = { base: ctx.machinePrefix(session.machine), kind, account: login };
      const listing = ++modelsSeq;
      window.FwHubModels.load(ctx.api, from, (entry) => {
        if (listing !== modelsSeq) return false;
        models.show(entry);
        return true;
      });
    };
    const account = ctx.$("#sc-account");
    account.onchange = () => {
      models.show(null);
      list(agent.value, account.value || (agent.value === session.kind ? session.account || "" : ""));
    };
    const sync = () => {
      const kind = agent.value;
      const same = kind === session.kind;
      const asked = kind === offered ? pending.model || "" : "";
      models.setDefault(asked ? null : same ? "same as before" : "its default");
      models.show(null);
      models.set(asked);
      list(kind, same ? session.account || "" : "");
      ctx.$("#sc-runs-hint").textContent = same
        ? "Continues with the old session's options."
        : `${agents.label(kind)} starts on its own login and model, with permissions no wider than ${session.name}'s.`;
      successorAccounts(session, kind);
    };
    agent.onchange = sync;
    sync();
  }

  function review(session, pending, start) {
    const dialog = ctx.$("#dlg-successor");
    if (!dialog) return;
    dialog.querySelector(".sheet-kicker").textContent = start ? "start request" : "handoff";
    ctx.$("#sc-title").textContent = start ? "Start the requested session" : "Start the new session";
    const go = ctx.$("#sc-start");
    go.title = start ? `Start it; ${session.name} is told` : "Start it here with this prompt; it continues the old session's work";
    ctx.$("#sc-from").textContent = start
      ? `${session.name} asks to start a ${pending.kind} session ${startWhere(session, pending)}`
      : `${session.name} proposes${pending.reason ? `: ${pending.reason}` : " a new session"}`;
    const name = ctx.$("#sc-name");
    const text = ctx.$("#sc-text");
    name.value = pending.name || "";
    name.placeholder = start ? "" : `${session.name} 2`;
    text.value = pending.prompt || "";
    const size = () => {
      ctx.$("#sc-size").textContent = `${text.value.length.toLocaleString()} chars`;
    };
    size();
    text.oninput = size;
    successorRuns(session, pending, start);
    go.onclick = async () => {
      if (!start && successorModels.typing() && !successorModels.value()) {
        ctx.toast("Type the model id, or pick a listed model", { tone: "bad" });
        ctx.$("#sc-model-other").focus();
        return;
      }
      const edits = { prompt: text.value, name: name.value.trim(), agent: ctx.$("#sc-agent").value, model: start ? "" : successorModels.value(), account: ctx.$("#sc-account").value };
      if (!start && !edits.prompt.trim()) {
        ctx.toast("The prompt is empty", { tone: "bad" });
        return;
      }
      if (await (start ? approveStart(session, pending, edits, go) : startSuccessor(session, pending, edits, go))) dialog.close("ok");
    };
    dialog.showModal();
    text.focus();
    text.setSelectionRange(0, 0);
    text.scrollTop = 0;
  }

  async function declineStart(session, pending, button, after) {
    const sure = await ctx.confirm({
      kicker: "start request",
      title: `Decline ${session.name}'s request?`,
      body: `The session${pending.name ? ` "${pending.name}"` : ""} is not started; ${session.name} is told.`,
      ok: "Decline",
    });
    if (!sure) return;
    if (button) button.disabled = true;
    try {
      await ctx.api("DELETE", `/api/sessions/${encodeURIComponent(session.id)}/starts/${encodeURIComponent(pending.id)}`);
      if (after) after();
      await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not declined: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  async function approveEnd(session, pending, target, button, after) {
    if (button) button.disabled = true;
    try {
      await ctx.api("POST", `/api/sessions/${encodeURIComponent(session.id)}/ends/${encodeURIComponent(pending.id)}`, {});
      if (after) after();
      ctx.toast(`${pending.replace ? "Replacing" : "Ending"} ${target} for ${session.name}`);
      await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not approved: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  async function declineEnd(session, pending, target, button, after) {
    if (button) button.disabled = true;
    try {
      await ctx.api("DELETE", `/api/sessions/${encodeURIComponent(session.id)}/ends/${encodeURIComponent(pending.id)}`);
      if (after) after();
      ctx.toast(`Declined; ${target} keeps running`);
      await ctx.refresh();
    } catch (error) {
      ctx.toast(`Not declined: ${error.message}`, { tone: "bad" });
    } finally {
      if (button) button.disabled = false;
    }
  }

  return { dismiss, review, declineStart, approveEnd, declineEnd, flowBox, markdown, prune, commandBlock, askBox, claim, hasFocus, forget: (container) => claimed.delete(container), focusCard, advance, answered: (session, ask) => pending(askKey(session.id, ask.since)), hold, openChip };
};
