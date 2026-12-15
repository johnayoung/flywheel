"use strict";

window.FwHubFmt = (() => {
  function tokens(n) {
    n = n || 0;
    if (n < 1000) return String(n);
    if (n < 1e6) return `${(n / 1e3).toFixed(n < 1e4 ? 1 : 0)}k`;
    return `${(n / 1e6).toFixed(2)}M`;
  }

  function dollars(usd) {
    if (!usd) return "$0";
    if (usd < 0.01) return `$${usd.toFixed(4)}`;
    if (usd < 100) return `$${usd.toFixed(2)}`;
    return `$${Math.round(usd)}`;
  }

  function plural(n, word) {
    return `${n} ${word}${n === 1 ? "" : "s"}`;
  }

  function bytes(n) {
    n = n || 0;
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
    if (n < 1024 * 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)} MiB`;
    return `${(n / 1024 / 1024 / 1024).toFixed(2)} GiB`;
  }

  function kindLabel(session) {
    const kind = session.kind || "shell";
    if (!session.fallback_command) return kind;
    const program = kind === "shell" && session.command && session.command[0];
    const was = kind === "shell" ? (program ? program.split("/").pop() : "command") || "command" : kind;
    return `${was} (now a shell)`;
  }

  function withKey(text, key) {
    return key ? `${text} (${key})` : text;
  }

  function pathTail(path) {
    return path || "";
  }

  function placeUnder(pop, trigger, width, { margin = 8, gap = 6 } = {}) {
    const box = trigger.getBoundingClientRect();
    const w = Math.min(width, window.innerWidth - 2 * margin);
    const left = Math.max(margin, Math.min(box.left, window.innerWidth - w - margin));
    const top = box.bottom + gap;
    pop.style.width = `${w}px`;
    pop.style.left = `${Math.round(left)}px`;
    pop.style.top = `${Math.round(top)}px`;
    pop.style.maxHeight = `min(70vh, 34rem, ${Math.max(120, Math.floor(window.innerHeight - top - margin))}px)`;
  }

  function stillRunning(snap) {
    const shells = snap.shells || 0;
    const agents = Math.max(0, (snap.background || 0) - shells);
    return [agents ? plural(agents, "agent") : "", shells ? plural(shells, "command") : ""].filter(Boolean).join(", ");
  }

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

  return { tokens, dollars, plural, bytes, kindLabel, withKey, pathTail, placeUnder, stillRunning, markdown, inlineMarkdown: inline };
})();
