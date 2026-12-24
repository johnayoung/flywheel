"use strict";

window.FwHubPrompt = (function () {
  const OPTION = /^[\s│┃|]*(?:[❯›>▶➤●*]\s*)?(\d{1,2})[.)]\s+(.+?)[\s│┃|]*$/;
  const HOTKEY = /\s*\(([a-z])\)\s*$/i;
  const HINT = /\s*\((?:esc|shift\+tab|tab|enter|ctrl\+[a-z])\)\s*$/i;
  const YES_NO = /[[(]\s*(y\/n|yes\/no)\s*[\])]/i;

  function numberedRun(lines) {
    const found = [];
    lines.forEach((text, index) => {
      const match = OPTION.exec(text);
      if (match) found.push({ n: Number(match[1]), text: match[2], index });
    });
    let run = [];
    for (let i = found.length - 1; i >= 0; i--) {
      const option = found[i];
      if (!run.length) {
        run = [option];
        continue;
      }
      const next = run[0];
      const apart = next.index - option.index;
      const described = () => lines.slice(option.index + 1, next.index).every((line) => /^\s{4,}\S/.test(line));
      if (option.n === next.n - 1 && (apart <= 4 || (apart <= 14 && described()))) run.unshift(option);
      else if (run[0].n === 1) break;
      else run = [option];
    }
    return run.length >= 2 && run[0].n === 1 ? run : null;
  }

  function yesNoLine(lines) {
    let seen = 0;
    for (let i = lines.length - 1; i >= 0 && seen < 6; i--) {
      if (!lines[i].trim()) continue;
      seen += 1;
      if (YES_NO.test(lines[i])) return i;
    }
    return -1;
  }

  const CURSOR = /^(\s*)[❯›>▶➤]\s+(\S.*?)\s*$/;
  function cursorMenu(lines) {
    let seen = 0;
    for (let i = lines.length - 1; i >= 0 && seen < 8; i--) {
      if (!lines[i].trim()) continue;
      seen += 1;
      const mark = CURSOR.exec(lines[i]);
      if (!mark || OPTION.test(lines[i])) continue;
      const column = lines[i].indexOf(mark[2]);
      const sibling = (text) =>
        text.trim() && !CURSOR.test(text) && text.length > column && !text.slice(0, column).trim() && text[column] !== " ";
      let first = i;
      while (first > 0 && sibling(lines[first - 1])) first -= 1;
      let last = i;
      while (last + 1 < lines.length && sibling(lines[last + 1])) last += 1;
      if (first === last) return null;
      const options = [];
      for (let j = first; j <= last; j++) {
        const moves = j < i ? "\x1b[A".repeat(i - j) : "\x1b[B".repeat(j - i);
        options.push({ label: lines[j].slice(column).trim(), seq: `${moves}\r`, index: j });
      }
      return { cursor: i, first, last, options };
    }
    return null;
  }

  const bare = (line) => line.replace(/[─-╿|]/g, "").trim();

  function askedAbove(lines, first) {
    for (let i = first - 1; i >= Math.max(0, first - 12); i--) {
      const text = bare(lines[i]);
      if (!text.includes("?")) continue;
      let start = i;
      while (start > 0 && i - start < 6 && bare(lines[start - 1])) start -= 1;
      const joined = lines.slice(start, i + 1).map(bare).join(" ");
      const end = joined.lastIndexOf("?");
      const head = joined.slice(0, end + 1);
      const from = Math.max(head.lastIndexOf(". ", end), head.lastIndexOf("! ", end));
      return (from >= 0 ? head.slice(from + 2) : head).trim();
    }
    for (let i = first - 1; i >= Math.max(0, first - 4); i--) {
      const text = bare(lines[i]);
      if (text) return text;
    }
    return "";
  }

  const NOT_PERMISSION_DETAIL = /^(?:asks whether to trust this folder|asks whether to switch models near the rate limit|asks to approve its plan|asks what to do about invalid settings|is not signed in: .*|asks whether to make auto mode the default|asks a question|an MCP server asks for input|Claude is asking a question|Claude needs your input|Claude is waiting for your input)$/i;
  const NOT_PERMISSION_FOOTER = [
    /^\s*enter to confirm\s*·\s*esc to cancel\s*$/i,
    /^\s*(?:enter continue\b|press enter to continue\b)/i,
    /\b(?:enter to select|space to toggle)\b.*\besc to cancel\s*$/i,
    /\benter to submit (?:answer|all)\b/i,
    /\benter (?:select|confirm)\b/i,
    /\bto submit\b.*\besc to cancel\s*$/i,
  ];
  const GEMINI_STATUS = /· ctx \d+%\s*$/;
  function asksPermission(detail, lines) {
    if (NOT_PERMISSION_DETAIL.test((detail || "").trim())) return false;
    if (lines.some((line) => /^\s*do you want to allow claude to\b/i.test(line))) return true;
    for (let i = lines.length - 1; i >= 0; i--) {
      if (!lines[i].trim() || GEMINI_STATUS.test(lines[i])) continue;
      const wrapped = `${(lines[i - 1] || "").trimEnd()} ${lines[i].trim()}`;
      return !NOT_PERMISSION_FOOTER.some((re) => re.test(lines[i]) || re.test(wrapped));
    }
    return true;
  }

  const norm = (text) => text.replace(/\s+/g, " ").trim();
  const BOX = /^(?:\[[ x✓✔]?\]|[☐☒✓✔])\s*/i;
  const squash = (text) => text.replace(/\s+/g, "");
  function written(run, questions, lines) {
    const above = squash(lines.slice(0, run[0].index).map(bare).join(""));
    return (questions || []).find((q) => {
      const options = q.options || [];
      const asked = squash(bare(q.question || ""));
      if (!asked || !above.includes(asked)) return false;
      if (!options.length || options.length > run.length) return false;
      return options.every((choice, i) => {
        const shown = norm(run[i].first.replace(BOX, "").replace(HOTKEY, ""));
        const label = norm(choice.label || "");
        return !!shown && !!label && (label.startsWith(shown) || shown.startsWith(label));
      });
    }) || null;
  }

  function unwrap(rows, width) {
    const inner = rows.map((line) => (/^\s*│/.test(line) ? line.replace(/^\s*│ ?/, "") : line).trimEnd());
    return inner.reduce((out, text, i) => {
      const next = /^\s*│/.test(rows[i]) ? text : text.trim();
      const before = rows[i - 1].trimEnd();
      const token = /\S*$/.exec(before)[0].length + /^\S*/.exec(next)[0].length;
      const joins = next.startsWith(" ") || (before.length + 1 >= width && token + 4 >= width);
      return `${out}${joins ? "" : " "}${next}`;
    }).trim();
  }
  function claudeAsks(lines, last, width) {
    const gutter = /^\s*│/.test(lines[last]);
    let first = last;
    while (first > 0 && last - first < 11 && bare(lines[first - 1]) && /^\s*│/.test(lines[first - 1]) === gutter) first -= 1;
    if (gutter) return unwrap(lines.slice(first, last + 1), width);
    while (first < last && !/^\s*do you want to\b/i.test(lines[first])) first += 1;
    return first < last ? unwrap(lines.slice(first, last + 1), width) : "";
  }

  const GEMINI_FOOTER = /↑\/↓|\besc\s+skip\b/i;
  const geminiLasts = (text) => {
    const said = text.replace(/'.*'|'.*$/, "");
    if (/settings\.json|\bpersist/i.test(text)) return true;
    return /\balways\b|^(?:yes|no), and\b|(?:…|\.\.\.)$/i.test(said.trim()) && !/\bin this conversation\b/i.test(said);
  };
  const lastRow = (lines, option) => {
    let end = option.index + 1;
    while (end < lines.length && lines[end].trim() && !GEMINI_FOOTER.test(lines[end])) end += 1;
    return end;
  };
  const BANNER = /^\s*┃\s*ctrl\+k approve\b/;
  function bannerPrompt(lines) {
    const from = Math.max(0, lines.length - 20);
    const at = lines.findIndex((text, i) => i >= from && BANNER.test(text));
    if (at < 0) return null;
    const title = lines.slice(from, at).filter((text) => / needs approval for /.test(text)).pop();
    return {
      question: title ? bare(title) : "",
      options: [{ label: "approve once", detail: "", seq: "\x0b" }, { label: "manage", detail: "opens the subagent's own dialog", seq: "\x1bj" }],
    };
  }

  function parse(lines, questions, kind) {
    const banner = bannerPrompt(lines);
    if (banner) return banner;
    const run = numberedRun(lines);
    const yn = yesNoLine(lines);
    let menu = cursorMenu(lines);
    if (menu && run && run[run.length - 1].index > menu.last) menu = null;
    if (yn >= 0 && (!run || yn > run[run.length - 1].index) && (!menu || yn > menu.last)) {
      return {
        question: lines[yn].trim(),
        options: [{ label: "y  yes", seq: "y\r" }, { label: "n  no", seq: "n\r" }],
      };
    }
    if (menu) {
      const question = askedAbove(lines, menu.first);
      return {
        question,
        options: menu.options.map(({ label, seq, index }) => ({ label: index === menu.cursor ? `❯ ${label}` : label, seq })),
      };
    }
    if (!run) return null;
    const width = Math.max(...lines.map((l) => l.trimEnd().length));
    let question = "";
    for (let i = run[0].index - 1; i >= Math.max(0, run[0].index - 4); i--) {
      const text = lines[i].replace(/[─-╿|]/g, "").trim();
      if (text) {
        question = claudeAsks(lines, i, width) || text;
        break;
      }
    }
    if (kind === "codex") for (const option of run) option.text = option.text.split(/\s{3,}/)[0];
    for (const option of run) option.first = option.text;
    run.forEach((option, i) => {
      const next = run[i + 1];
      option.detail = "";
      if (!next && kind !== "gemini") return;
      const until = next ? next.index : lastRow(lines, option);
      let above = lines[option.index].trimEnd().length;
      for (let j = option.index + 1; j < until; j++) {
        if (!bare(lines[j])) continue;
        const more = lines[j].replace(/[│┃|]/g, "").trim();
        if (!more) continue;
        const wrapped = !option.detail && above + 1 + more.split(/\s/)[0].length > width;
        if (wrapped) option.text += ` ${more}`;
        else option.detail += `${option.detail ? " " : ""}${more}`;
        above = lines[j].trimEnd().length;
      }
    });
    const asked = written(run, questions, lines);
    if (asked) {
      asked.options.forEach((choice, i) => {
        const box = BOX.exec(run[i].first);
        run[i].text = `${box ? box[0] : ""}${choice.label}`;
        run[i].detail = choice.description || "";
      });
      question = asked.question;
    }
    const permission = kind === "gemini" && !asked
      && !lines.slice(Math.max(0, run[0].index - 12), run[0].index).some((text) => /^\s*Question \d+\/\d+:/.test(text));
    if (permission) {
      for (const option of run) {
        option.text = `${option.text} ${option.detail}`.trim();
        option.detail = "";
      }
    }
    return {
      question,
      options: run.filter(({ text }) => !permission || !geminiLasts(text)).map(({ n, text, detail }) => {
        const hotkey = HOTKEY.exec(text);
        const label = text.replace(HOTKEY, "").replace(HINT, "").trim();
        return { label: `${n}  ${label}`, detail, seq: hotkey ? hotkey[1].toLowerCase() : String(n) };
      }),
    };
  }

  return { parse, asksPermission, unwrap };
})();

window.FwHubMobile = function (ctx) {
  const { $, el, state, store, api, toast, copyText, sessionById, agentStatus } = ctx;
  const term = () => ctx.term();

  const coarse = window.matchMedia("(pointer: coarse)");
  const FONT_MIN = 8;
  const FONT_MAX = 24;
  const HISTORY_MAX = 50;
  const MIN_ROWS = 16;

  const defaultFont = () => (Math.min(window.screen.width, window.innerWidth) < 500 ? 11 : 13);
  const fontSize = () => {
    const kept = ctx.prefs.get("appearance.font_size", null);
    return Number.isInteger(kept) && kept >= FONT_MIN && kept <= FONT_MAX ? kept : defaultFont();
  };
  const keybarPref = () => {
    const kept = ctx.prefs.get("keyboard.key_bar", "auto");
    return ["auto", "on", "off"].includes(kept) ? kept : "auto";
  };
  const keybarWanted = () => keybarPref() === "on" || (keybarPref() === "auto" && coarse.matches);

  const viewport = window.visualViewport;
  let lastHeight = 0;
  function syncViewport() {
    const root = document.documentElement;
    const height = viewport ? viewport.height : window.innerHeight;
    const top = viewport ? viewport.offsetTop : 0;
    root.style.setProperty("--app-height", `${Math.round(height)}px`);
    root.style.setProperty("--app-top", `${Math.round(top)}px`);
    const keyboard = window.innerHeight - height > 120 || (coarse.matches && lastHeight - height > 120);
    document.body.classList.toggle("kb-open", keyboard && coarse.matches);
    if (!keyboard) lastHeight = Math.max(lastHeight, height);
    if (window.scrollY || window.scrollX) window.scrollTo(0, 0);
  }
  if (viewport) {
    viewport.addEventListener("resize", syncViewport);
    viewport.addEventListener("scroll", syncViewport);
  }
  window.addEventListener("resize", syncViewport);
  window.addEventListener("orientationchange", () => {
    lastHeight = 0;
    setTimeout(syncViewport, 250);
  });
  syncViewport();

  const mods = { ctrl: 0, alt: 0 };

  function controlChar(ch) {
    if (/^[a-zA-Z]$/.test(ch)) return String.fromCharCode(ch.toUpperCase().charCodeAt(0) & 0x1f);
    const table = { "@": "\x00", " ": "\x00", "[": "\x1b", "\\": "\x1c", "]": "\x1d", "^": "\x1e", "_": "\x1f", "?": "\x7f", "2": "\x00", "3": "\x1b", "4": "\x1c", "5": "\x1d", "6": "\x1e", "7": "\x1f", "8": "\x7f", "/": "\x1f", "-": "\x1f", "|": "\x1c", "~": "\x1e" };
    return table[ch] ?? ch;
  }

  function release() {
    let changed = false;
    for (const key of ["ctrl", "alt"]) {
      if (mods[key] === 1) {
        mods[key] = 0;
        changed = true;
      }
    }
    if (changed) renderMods();
  }

  function transformInput(data) {
    if (!data || (!mods.ctrl && !mods.alt)) return data;
    const chars = Array.from(data);
    let first = chars[0];
    if (mods.ctrl) first = controlChar(first);
    if (mods.alt) first = `\x1b${first}`;
    release();
    return first + chars.slice(1).join("");
  }

  function arrow(letter) {
    const mod = 1 + (mods.alt ? 2 : 0) + (mods.ctrl ? 4 : 0);
    if (mod > 1) return `\x1b[1;${mod}${letter}`;
    const app = term() && term().modes && term().modes.applicationCursorKeysMode;
    return `${app ? "\x1bO" : "\x1b["}${letter}`;
  }

  function tilde(code) {
    const mod = 1 + (mods.alt ? 2 : 0) + (mods.ctrl ? 4 : 0);
    return mod > 1 ? `\x1b[${code};${mod}~` : `\x1b[${code}~`;
  }
  const withAlt = (seq) => (mods.alt ? `\x1b${seq}` : seq);

  function send(data) {
    if (!state.attached || state.exited) return;
    ctx.sendData(data);
  }

  const PRIMARY = [
    { label: "esc", title: "Escape", seq: () => withAlt("\x1b") },
    { label: "←", title: "Left", seq: () => arrow("D"), repeat: true },
    { label: "↑", title: "Up", seq: () => arrow("A"), repeat: true },
    { label: "↓", title: "Down", seq: () => arrow("B"), repeat: true },
    { label: "→", title: "Right", seq: () => arrow("C"), repeat: true },
    { label: "↵", title: "Enter", seq: () => (mods.alt ? "\x1b\r" : "\r"), wide: true },
    { label: "^c", title: "Ctrl+C (interrupt)", seq: () => "\x03", danger: true },
  ];
  const SECONDARY = [
    { label: "tab", title: "Tab", seq: () => (mods.alt ? "\x1b\t" : "\t") },
    { label: "⇧tab", title: "Shift+Tab (Claude: cycle permission mode)", seq: () => withAlt("\x1b[Z") },
    { label: "ctrl", title: "Ctrl (sticky: tap for the next key, twice to lock)", mod: "ctrl" },
    { label: "alt", title: "Alt (sticky: tap for the next key, twice to lock)", mod: "alt" },
    { label: "/", title: "Slash", seq: () => transformInput("/") },
    { label: "|", title: "Pipe", seq: () => transformInput("|") },
    { label: "~", title: "Tilde", seq: () => transformInput("~") },
    { label: "-", title: "Dash", seq: () => transformInput("-") },
    { label: "pgup", title: "Page Up", seq: () => tilde(5), repeat: true },
    { label: "pgdn", title: "Page Down", seq: () => tilde(6), repeat: true },
  ];

  function keyButton(key) {
    const button = el("button", {
      type: "button",
      className: `kb-key${key.mod ? " mod" : ""}${key.wide ? " wide" : ""}${key.danger ? " danger" : ""}`,
      textContent: key.label,
      title: key.title,
      "aria-label": key.title,
      dataset: key.mod ? { mod: key.mod } : {},
    });
    if (key.mod) {
      holdFocus(button);
      button.addEventListener("click", () => {
        mods[key.mod] = (mods[key.mod] + 1) % 3;
        renderMods();
      });
      return button;
    }
    let delay = 0;
    let timer = 0;
    const stop = () => {
      clearTimeout(delay);
      clearInterval(timer);
      delay = 0;
      timer = 0;
      button.classList.remove("held");
    };
    const fire = () => {
      send(key.seq());
      ctx.onKey();
    };
    button.addEventListener("pointerdown", (event) => {
      event.preventDefault();
      if (event.button !== 0) return;
      button.setPointerCapture(event.pointerId);
      button.classList.add("held");
      fire();
      if (key.repeat) {
        delay = setTimeout(() => {
          timer = setInterval(() => send(key.seq()), 60);
        }, 380);
      }
      release();
    });
    for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) {
      button.addEventListener(type, stop);
    }
    button.addEventListener("click", (event) => {
      if (event.detail === 0) {
        fire();
        release();
      }
    });
    return button;
  }

  function holdFocus(button) {
    button.addEventListener("pointerdown", (event) => event.preventDefault());
  }

  function toolButton(label, title, onclick, extra) {
    const button = el("button", {
      type: "button",
      className: `kb-key tool${extra ? ` ${extra}` : ""}`,
      textContent: label,
      title,
      "aria-label": title,
      onclick,
    });
    holdFocus(button);
    return button;
  }

  function renderMods() {
    document.querySelectorAll("#keybar [data-mod]").forEach((button) => {
      const level = mods[button.dataset.mod];
      button.classList.toggle("armed", level === 1);
      button.classList.toggle("locked", level === 2);
      button.setAttribute("aria-pressed", String(level > 0));
    });
  }

  function buildKeybar() {
    const bar = $("#keybar");
    const primary = el(
      "div",
      { className: "kb-row kb-primary", role: "toolbar", "aria-label": "Terminal keys" },
      PRIMARY.map(keyButton),
    );
    const more = el(
      "div",
      { className: "kb-keys", role: "toolbar", "aria-label": "More keys" },
      SECONDARY.map(keyButton),
      toolButton("a−", "Smaller text", () => setFont(fontSize() - 1)),
      toolButton("a+", "Larger text", () => setFont(fontSize() + 1)),
    );
    const message = el("button", {
      type: "button",
      id: "kb-msg",
      className: "kb-msg",
      title: "Write to the agent (Compose)",
      onclick: () => openCompose(),
    });
    holdFocus(message);
    const tools = el(
      "div",
      { className: "kb-tools" },
      toolButton("keys", "More keys: tab, ctrl, alt, symbols, text size", toggleMoreKeys, "keys-toggle"),
      toolButton("kbd", "Show / hide the keyboard", toggleKeyboard, "kbd-toggle"),
      toolButton("compose", "Write a prompt (Compose)", () => openCompose(), "compose-btn"),
    );
    bar.replaceChildren(primary, el("div", { className: "kb-row kb-second" }, more, message, tools));
    renderMods();
    renderMoreKeys();
  }

  const moreKeysOn = () => store.get("kb-more", false) === true;
  function toggleMoreKeys() {
    store.set("kb-more", !moreKeysOn());
    renderMoreKeys();
    updateBar();
  }
  function renderMoreKeys() {
    document.body.classList.toggle("kb-more", moreKeysOn());
    const button = document.querySelector("#keybar .keys-toggle");
    if (button) button.setAttribute("aria-pressed", String(moreKeysOn()));
  }

  function quietKeyboard() {
    const t = term();
    const area = t && t.textarea;
    if (area && document.activeElement !== area) area.inputMode = "none";
  }
  function showKeyboard() {
    const t = term();
    const area = t && t.textarea;
    if (!area) return;
    if (area.inputMode === "none" && document.activeElement === area) t.blur();
    area.inputMode = "";
    t.focus();
  }
  function toggleKeyboard() {
    const t = term();
    if (!t) return;
    if (document.activeElement === t.textarea && t.textarea.inputMode !== "none") t.blur();
    else showKeyboard();
  }

  function setFont(size, keep = true) {
    const next = Math.max(FONT_MIN, Math.min(FONT_MAX, Math.round(size)));
    for (const pane of ctx.panes()) {
      const t = pane.term;
      if (!t || t.options.fontSize === next) continue;
      t.options.fontSize = next;
      pane.refit();
    }
    if (keep) ctx.prefs.set("appearance.font_size", next, { device: true });
  }

  function fitTerminal(pane = ctx.pane()) {
    const t = pane && pane.term;
    const f = pane && pane.fit;
    if (!t || !f) return;
    const dims = f.proposeDimensions();
    if (!dims || !Number.isFinite(dims.cols) || !Number.isFinite(dims.rows)) return;
    const cols = Math.max(2, dims.cols);
    const rows = ctx.phone() ? Math.max(MIN_ROWS, dims.rows) : Math.max(2, dims.rows);
    pane.host.classList.toggle("floored", rows > dims.rows);
    if (t.cols !== cols || t.rows !== rows) t.resize(cols, rows);
  }

  function screenLines(live) {
    const t = term();
    if (!t) return [];
    const buffer = t.buffer.active;
    const top = live ? buffer.baseY : buffer.viewportY;
    const lines = [];
    for (let y = 0; y < t.rows; y++) {
      const line = buffer.getLine(top + y);
      const text = line ? line.translateToString(true) : "";
      if (line && line.isWrapped && lines.length) lines[lines.length - 1] += text;
      else lines.push(text);
    }
    return lines;
  }

  let quickKey = "";
  let quickFor = null;
  let answeredKey = "";
  function renderQuick() {
    const bar = $("#quick");
    const session = sessionById(state.attached);
    const agent = session && !state.exited && keybarWanted() ? agentStatus(session) : null;
    if (!agent || agent.status !== "blocked") {
      answeredKey = "";
      if (!bar.hidden) {
        bar.hidden = true;
        quickKey = "";
        updateBar();
      }
      return;
    }
    const lines = screenLines(true);
    if (window.FwHubAgents.of(session.kind)?.blankRedraw && lines.filter((line) => line.trim()).length < 2) {
      if (!bar.hidden && quickFor !== state.attached) {
        bar.hidden = true;
        quickKey = "";
        updateBar();
      }
      return;
    }
    const prompt = window.FwHubPrompt.parse(lines, agent.questions, session.kind);
    const asksLeave = window.FwHubPrompt.asksPermission(agent.detail, lines);
    const endsTurn = asksLeave && window.FwHubAgents.noEndsTurn(session.kind);
    const options = (prompt ? prompt.options : []).map((o) => (endsTurn && /^(\d+\s+)?no\b/i.test(o.label) ? { ...o, detail: "ends the turn" } : o));
    const subject = agent.detail === "permission to use Bash" ? dialogSubject(screenLines(true)) : "";
    const question = (agent.detail && subject ? `${agent.detail}: ${subject}` : agent.detail) || (prompt && prompt.question) || "waiting on you";
    const key = JSON.stringify([state.attached, question, options]);
    if (key === answeredKey) {
      if (!bar.hidden) {
        bar.hidden = true;
        updateBar();
      }
      return;
    }
    if (key === quickKey && !bar.hidden) return;
    quickKey = key;
    quickFor = state.attached;
    const answer = (seq) => () => {
      if (answeredKey === key) return;
      renderQuick();
      if (quickKey !== key || bar.hidden) return;
      answeredKey = key;
      bar.hidden = true;
      updateBar();
      send(seq);
      ctx.onKey();
    };
    const buttons = options.map((option) => {
      const button = el(
        "button",
        {
          type: "button",
          className: "qa",
          title: `Answer: ${option.label}${option.detail ? ` (${option.detail})` : ""}`,
          onclick: answer(option.seq),
        },
        el("span", { className: "qa-label", textContent: option.label }),
      );
      if (option.detail) button.append(el("span", { className: "qa-detail", textContent: option.detail }));
      holdFocus(button);
      return button;
    });
    if (!options.length) {
      const enter = el("button", { type: "button", className: "qa", textContent: "↵  enter", onclick: answer("\r") });
      holdFocus(enter);
      buttons.push(enter);
    }
    const cancel = el("button", { type: "button", className: "qa-esc", textContent: "esc", title: "Escape (cancel)", onclick: answer("\x1b") });
    holdFocus(cancel);
    const always = ctx.allowAlways && window.FwHubAgents.rules(session.kind) && asksLeave
      ? el("button", {
          type: "button",
          className: "qa-esc qa-always",
          textContent: "always…",
          title: "Always allow this: preview the narrowest rule",
          onclick: () => ctx.allowAlways(state.attached),
        })
      : null;
    bar.replaceChildren(
      el(
        "div",
        { className: "qa-head" },
        el("div", { className: "qa-question" }, el("b", { textContent: "blocked" }), " ", question),
        always,
        cancel,
      ),
      el("div", { className: "qa-options" }, buttons),
    );
    bar.hidden = false;
    updateBar();
  }

  function dialogSubject(lines) {
    const rules = [];
    lines.forEach((l, i) => {
      if (/^\s*╌{10,}\s*$/.test(l)) rules.push(i);
    });
    if (rules.length < 2) return "";
    const [a, b] = rules.slice(-2);
    const rows = lines.slice(a + 1, b).filter((line) => line.trim());
    const text = !rows.length ? "" : /^\s*│/.test(rows[0])
      ? window.FwHubPrompt.unwrap(rows, lines[a].trim().length)
      : rows[0].trim();
    return text.length > 120 ? `${text.slice(0, 119)}…` : text;
  }

  let quickTimer = 0;
  const scheduleQuick = () => {
    clearTimeout(quickTimer);
    quickTimer = setTimeout(renderQuick, 120);
  };

  const history = () => {
    const kept = store.get("compose-history", []);
    return Array.isArray(kept) ? kept.filter((t) => typeof t === "string") : [];
  };
  let historyAt = -1;
  let draft = "";
  let composeFor = null;

  function openCompose() {
    if (!state.attached) return;
    const panel = $("#compose");
    panel.hidden = false;
    updateBar();
    document.body.classList.add("composing");
    const area = $("#compose-text");
    if (composeFor !== state.attached) {
      composeFor = state.attached;
      const saved = store.get(`draft.${composeFor}`, "");
      area.value = typeof saved === "string" ? saved : "";
      $("#compose-pos").textContent = "";
    }
    $("#compose-queue").hidden = !ctx.canQueue(sessionById(composeFor));
    historyAt = -1;
    autosize();
    area.focus();
  }

  function closeCompose(refocus) {
    const panel = $("#compose");
    if (panel.hidden) return;
    panel.hidden = true;
    updateBar();
    document.body.classList.remove("composing");
    $("#compose-text").blur();
    if (refocus && term()) showKeyboard();
  }

  function switchCompose() {
    if (composeFor === null || composeFor === state.attached) return;
    closeCompose(false);
    composeFor = null;
    $("#compose-text").value = "";
    $("#compose-pos").textContent = "";
    historyAt = -1;
  }

  function pruneDrafts(ids) {
    const keep = new Set(ids);
    try {
      for (let i = window.localStorage.length - 1; i >= 0; i--) {
        const key = window.localStorage.key(i);
        if (key && key.startsWith("fw-hub.draft.") && !keep.has(key.slice("fw-hub.draft.".length))) {
          window.localStorage.removeItem(key);
        }
      }
    } catch (_) {
    }
  }

  function forget() {
    pruneDrafts([]);
    try {
      window.localStorage.removeItem("fw-hub.compose-history");
    } catch (_) {
    }
    composeFor = null;
    $("#compose-text").value = "";
  }

  function autosize() {
    const area = $("#compose-text");
    area.style.height = "auto";
    area.style.height = `${Math.min(area.scrollHeight + 2, Math.round(window.innerHeight * 0.4))}px`;
  }

  function recall(step) {
    const list = history();
    if (!list.length) return;
    const area = $("#compose-text");
    if (historyAt === -1) draft = area.value;
    historyAt = Math.max(-1, Math.min(list.length - 1, historyAt + step));
    area.value = historyAt === -1 ? draft : list[historyAt];
    autosize();
    area.setSelectionRange(area.value.length, area.value.length);
    $("#compose-pos").textContent = historyAt === -1 ? "" : `${historyAt + 1}/${list.length}`;
  }

  async function sendCompose(how) {
    const area = $("#compose-text");
    const text = area.value.replace(/\s+$/, "");
    const id = composeFor;
    if (!id || id !== state.attached || !text.trim()) {
      area.focus();
      return;
    }
    const button = $(`#compose-${how === "run" ? "send" : how}`);
    button.disabled = true;
    try {
      if (how === "queue") await ctx.queuePrompt(id, text);
      else await api("POST", `/api/sessions/${id}/paste`, { text, run: how === "run" });
      const list = history().filter((t) => t !== text);
      list.unshift(text);
      store.set("compose-history", list.slice(0, HISTORY_MAX));
      area.value = "";
      store.set(`draft.${id}`, "");
      historyAt = -1;
      $("#compose-pos").textContent = "";
      autosize();
      closeCompose(false);
    } catch (error) {
      toast(`${how === "queue" ? "Not queued" : "Not sent"}: ${error.message}`, { tone: "bad", timeout: 7000 });
    } finally {
      button.disabled = false;
    }
  }

  function bindCompose() {
    const area = $("#compose-text");
    area.addEventListener("input", () => {
      autosize();
      if (composeFor) store.set(`draft.${composeFor}`, area.value);
    });
    area.addEventListener("keydown", (event) => {
      if (event.isComposing) return;
      if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
        event.preventDefault();
        sendCompose("run");
      } else if (event.key === "Escape") {
        event.preventDefault();
        closeCompose(true);
      } else if (event.key === "ArrowUp" && area.selectionStart === 0 && area.selectionEnd === 0) {
        event.preventDefault();
        recall(1);
      } else if (event.key === "ArrowDown" && historyAt >= 0 && area.selectionStart === area.value.length) {
        event.preventDefault();
        recall(-1);
      }
    });
    $("#compose-send").addEventListener("click", () => sendCompose("run"));
    $("#compose-paste").addEventListener("click", () => sendCompose("paste"));
    $("#compose-queue").addEventListener("click", () => sendCompose("queue"));
    $("#compose-prev").addEventListener("click", () => recall(1));
    $("#compose-next").addEventListener("click", () => recall(-1));
    $("#compose-close").addEventListener("click", () => closeCompose(false));
  }

  function cells() {
    const t = term();
    const screen = t && t.element && t.element.querySelector(".xterm-screen");
    if (!screen) return null;
    const rect = screen.getBoundingClientRect();
    if (!rect.width || !t.cols || !t.rows) return null;
    return { rect, width: rect.width / t.cols, height: rect.height / t.rows };
  }

  function scrollMode(t) {
    if (t.modes.mouseTrackingMode !== "none") return "wheel";
    return t.buffer.active.type === "alternate" ? "arrows" : "history";
  }

  function isCurrentScroll(scroll) {
    return scroll && state.attached === scroll.session && term() === scroll.t && scrollMode(scroll.t) === scroll.mode;
  }

  function scrollPixels(scroll, geo, pixels, limit) {
    const { t, mode } = scroll;
    scroll.carry += pixels;
    const rows = Math.trunc(scroll.carry / geo.height);
    if (!rows) return 0;
    scroll.carry -= rows * geo.height;
    const lines = -Math.sign(rows) * Math.min(Math.abs(rows), limit);
    if (mode === "history") {
      t.scrollLines(lines);
    } else if (mode === "wheel") {
      const screen = t.element.querySelector(".xterm-screen");
      for (let i = 0; i < Math.abs(lines); i++) {
        screen.dispatchEvent(new WheelEvent("wheel", {
          deltaY: Math.sign(lines),
          deltaMode: WheelEvent.DOM_DELTA_LINE,
          clientX: geo.rect.left + geo.rect.width / 2,
          clientY: geo.rect.top + geo.rect.height / 2,
          bubbles: true,
          cancelable: true,
        }));
      }
    } else {
      const seq = arrow(lines < 0 ? "A" : "B");
      send(seq.repeat(Math.abs(lines)));
    }
    return Math.abs(lines);
  }

  const touch = {
    mode: null,
    startX: 0,
    startY: 0,
    lastX: 0,
    lastY: 0,
    lastT: 0,
    scroll: null,
    hold: 0,
    anchor: null,
    pinchFrom: 0,
    fontFrom: 0,
    momentum: 0,
  };

  function cellAt(x, y) {
    const geo = cells();
    const t = term();
    if (!geo) return null;
    const col = Math.max(0, Math.min(t.cols - 1, Math.floor((x - geo.rect.left) / geo.width)));
    const row = Math.max(0, Math.min(t.rows - 1, Math.floor((y - geo.rect.top) / geo.height)));
    return { col, row: row + t.buffer.active.viewportY };
  }

  function wordAt(cell) {
    const line = term().buffer.active.getLine(cell.row);
    if (!line) return { start: cell.col, length: 1 };
    const text = line.translateToString(false);
    const isWord = (ch) => ch && !/\s/.test(ch);
    if (!isWord(text[cell.col])) return { start: cell.col, length: 1 };
    let start = cell.col;
    let end = cell.col;
    while (start > 0 && isWord(text[start - 1])) start--;
    while (end < text.length - 1 && isWord(text[end + 1])) end++;
    return { start, length: end - start + 1 };
  }

  function selectBetween(a, b) {
    const t = term();
    const [from, to] = a.row < b.row || (a.row === b.row && a.col <= b.col) ? [a, b] : [b, a];
    const length = (to.row - from.row) * t.cols + (to.col - from.col) + 1;
    t.select(from.col, from.row, length);
  }

  function stopMomentum() {
    cancelAnimationFrame(touch.momentum);
    touch.momentum = 0;
  }

  function flingFrom(scroll) {
    if (!isCurrentScroll(scroll)) return;
    const { mode, velocity } = scroll;
    const geo = cells();
    if (!geo || mode === "arrows" || Math.abs(velocity) < 0.25) return;
    let remaining = mode === "wheel" ? 24 : Infinity;
    let v = Math.sign(velocity) * Math.min(Math.abs(velocity), 3);
    let last = performance.now();
    const step = (now) => {
      touch.momentum = 0;
      if (!isCurrentScroll(scroll) || now - last > 100) return;
      const dt = Math.max(0, now - last);
      last = now;
      const limit = mode === "wheel" ? Math.min(remaining, 4) : Infinity;
      remaining -= scrollPixels(scroll, geo, v * dt, limit);
      v *= Math.pow(0.996, dt);
      if (remaining && Math.abs(v) > 0.05) touch.momentum = requestAnimationFrame(step);
    };
    touch.momentum = requestAnimationFrame(step);
  }

  function bindTouch() {
    const area = $("#terminal");
    const distance = (e) =>
      Math.hypot(e.touches[0].clientX - e.touches[1].clientX, e.touches[0].clientY - e.touches[1].clientY);

    area.addEventListener("touchstart", (event) => {
      stopMomentum();
      touch.scroll = null;
      hideSelectionPop();
      if (event.touches.length === 2) {
        clearTimeout(touch.hold);
        touch.mode = "pinch";
        touch.pinchFrom = distance(event);
        touch.fontFrom = fontSize();
        return;
      }
      if (event.touches.length !== 1) return;
      quietKeyboard();
      const point = event.touches[0];
      touch.mode = "pending";
      touch.startX = touch.lastX = point.clientX;
      touch.startY = touch.lastY = point.clientY;
      touch.lastT = event.timeStamp;
      const t = term();
      if (t) touch.scroll = { session: state.attached, t, mode: scrollMode(t), carry: 0, velocity: 0 };
      clearTimeout(touch.hold);
      touch.hold = setTimeout(() => {
        if (touch.mode !== "pending" || !term()) return;
        const cell = cellAt(touch.startX, touch.startY);
        if (!cell) return;
        touch.mode = "select";
        const word = wordAt(cell);
        touch.anchor = { col: word.start, row: cell.row };
        term().select(word.start, cell.row, word.length);
        if (navigator.vibrate) navigator.vibrate(10);
      }, 450);
    }, { passive: true, capture: true });

    area.addEventListener("touchmove", (event) => {
      if (!touch.mode) return;
      if (touch.mode === "pinch") {
        if (event.touches.length !== 2) return;
        event.preventDefault();
        const scale = distance(event) / touch.pinchFrom;
        setFont(touch.fontFrom * scale, false);
        return;
      }
      const point = event.touches[0];
      if (!isCurrentScroll(touch.scroll)) touch.scroll = null;
      if (touch.mode === "pending") {
        const dx = point.clientX - touch.startX;
        const dy = point.clientY - touch.startY;
        if (Math.hypot(dx, dy) < 8) return;
        clearTimeout(touch.hold);
        const pane = ctx.pane();
        touch.mode = Math.abs(dx) > Math.abs(dy) && pane && pane.panRoom && pane.panRoom() > 0 ? "pan" : "scroll";
      }
      event.preventDefault();
      event.stopPropagation();
      if (touch.mode === "select") {
        const cell = cellAt(point.clientX, point.clientY);
        if (cell && touch.anchor) selectBetween(touch.anchor, cell);
        return;
      }
      if (touch.mode === "pan") {
        const pane = ctx.pane();
        if (pane && pane.panBy) pane.panBy(touch.lastX - point.clientX);
        touch.lastX = point.clientX;
        return;
      }
      const scroll = touch.scroll;
      if (!scroll) return;
      const dy = point.clientY - touch.lastY;
      const dt = Math.max(8, event.timeStamp - touch.lastT);
      touch.lastY = point.clientY;
      touch.lastT = event.timeStamp;
      const geo = cells();
      if (!geo) return;
      const mode = scroll.mode;
      const speed = Math.abs(dy / dt);
      const gain = mode === "history" ? 1 + Math.min(1.5, Math.max(0, speed - 0.3)) : 1;
      const pixels = dy * gain;
      scroll.velocity = 0.65 * (pixels / dt) + 0.35 * scroll.velocity;
      scrollPixels(scroll, geo, pixels, mode === "history" ? Infinity : 8);
    }, { passive: false, capture: true });

    const end = (event) => {
      clearTimeout(touch.hold);
      const mode = touch.mode;
      if (mode === "pinch") {
        if (event.touches.length) return;
        ctx.prefs.set("appearance.font_size", term().options.fontSize, { device: true });
      } else if (mode === "scroll") {
        if (event.timeStamp - touch.lastT < 80) flingFrom(touch.scroll);
        event.preventDefault();
      } else if (mode === "pan") {
        event.preventDefault();
      } else if (mode === "select") {
        event.preventDefault();
        showSelectionPop(touch.lastX, touch.startY);
      }
      touch.scroll = null;
      touch.mode = null;
    };
    area.addEventListener("touchend", end, { passive: false, capture: true });
    area.addEventListener("touchcancel", () => {
      clearTimeout(touch.hold);
      touch.scroll = null;
      touch.mode = null;
    }, { capture: true });
    area.addEventListener("touchmove", (event) => {
      if (event.touches.length) touch.lastX = event.touches[0].clientX;
    }, { passive: true });
  }

  function showSelectionPop(x, y) {
    const t = term();
    if (!t || !t.hasSelection()) return;
    const pop = $("#sel-pop");
    const stage = $("#stage").getBoundingClientRect();
    pop.hidden = false;
    const width = pop.offsetWidth;
    const height = pop.offsetHeight;
    let over = y;
    let under = y;
    const range = t.getSelectionPosition && t.getSelectionPosition();
    const geo = cells();
    if (range && geo) {
      const view = t.buffer.active.viewportY;
      over = geo.rect.top + Math.max(0, range.start.y - view) * geo.height;
      under = geo.rect.top + Math.min(t.rows, range.end.y - view + 1) * geo.height;
    }
    const left = Math.max(4, Math.min(stage.width - width - 4, x - stage.left - width / 2));
    const above = over - stage.top - height - 8;
    const top = above >= 4 ? above : Math.max(4, Math.min(stage.height - height - 4, under - stage.top + 8));
    pop.style.left = `${left}px`;
    pop.style.top = `${top}px`;
  }

  function hideSelectionPop() {
    $("#sel-pop").hidden = true;
  }

  async function copy(text) {
    const ok = await copyText(text);
    toast(ok ? "Copied." : "Copy failed: select the text and use the system copy.", { tone: ok ? "" : "bad" });
  }

  function bindSelectionPop() {
    const pop = $("#sel-pop");
    pop.replaceChildren(
      el("button", {
        type: "button",
        className: "slab",
        textContent: "Copy",
        onclick: () => {
          const text = term().getSelection();
          hideSelectionPop();
          term().clearSelection();
          copy(text);
        },
      }),
      el("button", {
        type: "button",
        className: "slab ghost",
        textContent: "To agent…",
        title: "Send the selection to another agent session",
        onclick: () => {
          const text = term().getSelection();
          hideSelectionPop();
          term().clearSelection();
          if (ctx.sendSelection) ctx.sendSelection(text);
        },
      }),
      el("button", {
        type: "button",
        className: "slab ghost",
        textContent: "Select\u2026",
        title: "Open the text view: select any of it with the phone's own handles",
        onclick: () => openText(),
      }),
      el("button", {
        type: "button",
        className: "slab ghost",
        textContent: "×",
        title: "Clear selection",
        "aria-label": "Clear selection",
        onclick: () => {
          hideSelectionPop();
          term().clearSelection();
        },
      }),
    );
  }

  const TEXT_LINES = 5000;
  let textFor = null;

  function bufferText(t) {
    const buffer = t.buffer.active;
    const lines = [];
    for (let i = 0; i < buffer.length; i++) {
      const line = buffer.getLine(i);
      if (!line) continue;
      const text = line.translateToString(false);
      if (line.isWrapped && lines.length) lines[lines.length - 1] += text;
      else lines.push(text);
    }
    const trimmed = lines.map((line) => line.replace(/\s+$/, ""));
    while (trimmed.length && !trimmed[trimmed.length - 1]) trimmed.pop();
    return trimmed.slice(-TEXT_LINES).join("\n");
  }

  const TABLE_ROW = /[─━═│┃║┌┐└┘├┤┬┴┼╭╮╰╯]|^\s*\|.*\|\s*$/;

  function fillText(box, text) {
    box.textContent = "";
    const runs = [];
    for (const line of text.split("\n")) {
      const table = TABLE_ROW.test(line);
      const last = runs[runs.length - 1];
      if (last && last.table === table) last.lines.push(line);
      else runs.push({ table, lines: [line] });
    }
    runs.forEach((run, i) => {
      const chunk = run.lines.join("\n") + (i < runs.length - 1 ? "\n" : "");
      box.append(run.table ? el("span", { className: "tv-table", textContent: chunk }) : chunk);
    });
  }

  function textSelection() {
    const selection = window.getSelection();
    if (!selection || selection.isCollapsed || !selection.rangeCount) return "";
    const box = $("#tv-text");
    const range = selection.getRangeAt(0);
    return box.contains(range.commonAncestorContainer) ? selection.toString() : "";
  }

  function openText() {
    const t = term();
    const session = sessionById(state.attached);
    if (!t || !session) return;
    hideSelectionPop();
    t.clearSelection();
    textFor = session.id;
    const sheet = $("#textview");
    $("#tv-title").textContent = session.name;
    $("#tv-replies").hidden = !ctx.isAgent(session);
    $("#tv-copy-sel").disabled = true;
    const box = $("#tv-text");
    fillText(box, bufferText(t));
    sheet.hidden = false;
    $("#text-toggle").setAttribute("aria-pressed", "true");
    box.scrollTop = box.scrollHeight;
    sheet.focus({ preventScroll: true });
  }

  function closeText() {
    const sheet = $("#textview");
    if (sheet.hidden) return;
    sheet.hidden = true;
    textFor = null;
    $("#tv-text").textContent = "";
    $("#text-toggle").setAttribute("aria-pressed", "false");
  }

  function bindText() {
    $("#text-toggle").addEventListener("click", () => ($("#textview").hidden ? openText() : closeText()));
    $("#tv-close").addEventListener("click", closeText);
    $("#textview").addEventListener("keydown", (event) => {
      if (event.key === "Escape") {
        event.preventDefault();
        closeText();
      }
    });
    holdFocus($("#tv-copy-sel"));
    $("#tv-copy-sel").addEventListener("click", () => {
      const text = textSelection();
      if (text) copy(text);
    });
    $("#tv-copy-all").addEventListener("click", () => copy($("#tv-text").textContent));
    $("#tv-replies").addEventListener("click", () => {
      const id = textFor;
      closeText();
      if (id && ctx.openReplies) ctx.openReplies(id);
    });
    document.addEventListener("selectionchange", () => {
      if ($("#textview").hidden) return;
      $("#tv-copy-sel").disabled = !textSelection();
    });
  }

  function renderTextButton(session) {
    const button = $("#text-toggle");
    const show = !!session && coarse.matches;
    if (button.hidden === !show) return;
    button.hidden = !show;
    if (!show) closeText();
  }

  function updateBar() {
    const empty = $("#keybar").hidden && $("#compose").hidden && $("#quick").hidden;
    $("#mobilebar").hidden = empty;
    placeToasts();
  }

  let barAbove = null;
  function placeToasts() {
    const bar = $("#mobilebar");
    let above = 0;
    if (!bar.hidden) {
      const top = bar.getBoundingClientRect().top;
      const viewport = window.visualViewport ? window.visualViewport.height : window.innerHeight;
      above = top > 0 ? Math.max(0, Math.round(viewport - top)) : 0;
    }
    if (above === barAbove) return;
    barAbove = above;
    document.documentElement.style.setProperty("--bar-above", `${above}px`);
  }
  if (window.ResizeObserver) new ResizeObserver(placeToasts).observe($("#mobilebar"));
  if (window.visualViewport) window.visualViewport.addEventListener("resize", placeToasts);
  window.addEventListener("resize", placeToasts);

  function render() {
    const session = sessionById(state.attached);
    const running = !!(session && session.live && session.state === "running" && !state.exited);
    const show = running && keybarWanted();
    document.body.classList.toggle("keybar-on", show);
    $("#keybar").hidden = !show;
    const agentBar = show && ctx.isAgent(session);
    document.body.classList.toggle("agent-bar", agentBar);
    if (agentBar) {
      const label = `Message ${session.name}\u2026`;
      const message = $("#kb-msg");
      if (message.textContent !== label) {
        message.textContent = label;
        message.setAttribute("aria-label", `Write to ${session.name} (Compose)`);
      }
    }
    renderTextButton(session);
    if (textFor && textFor !== state.attached) closeText();
    switchCompose();
    if (!running) closeCompose(false);
    renderQuick();
    updateBar();
  }

  const isBlocked = (session) => {
    const agent = session ? agentStatus(session) : null;
    return !!agent && agent.status === "blocked";
  };

  function paletteItems(cmd) {
    if (state.attached) cmd("Compose a prompt", "multi-line, sent as one paste + Enter", () => openCompose(), "pen");
    const pref = keybarPref();
    const next = { auto: keybarWanted() ? "off" : "on", on: "off", off: "auto" }[pref];
    cmd(`Key bar: ${next}`, `now ${pref}${pref === "auto" ? (coarse.matches ? " (touch: shown)" : " (shown on touch screens)") : ""}`, () => {
      ctx.prefs.set("keyboard.key_bar", next, { device: true });
      render();
    }, "gear");
    cmd("Text: larger", `${fontSize()}px`, () => setFont(fontSize() + 1), "plus");
    cmd("Text: smaller", `${fontSize()}px`, () => setFont(fontSize() - 1), "chev");
  }

  function attachTerminal(t) {
    t.onWriteParsed(() => {
      if (t !== term()) return;
      if (!$("#quick").hidden || isBlocked(sessionById(state.attached))) scheduleQuick();
    });
  }

  bindTouch();
  buildKeybar();
  bindCompose();
  bindSelectionPop();
  bindText();
  coarse.addEventListener("change", () => render());

  return {
    fontSize, setFont, fitTerminal, transformInput, attachTerminal, render, paletteItems, openCompose,
    pruneDrafts, forget,
  };
};
