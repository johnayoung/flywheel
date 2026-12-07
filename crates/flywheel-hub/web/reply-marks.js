"use strict";

window.FwHubReplyMarks = function (ctx) {
  const { el, icon, sessionById } = ctx;
  const LOOKBACK = 200;
  const RESCAN_MS = 250;
  const MAX_MARKS = 64;
  const BULLETS = { claude: /^[●⏺] (?=\S)/, codex: /^• (?=\S)/ };
  const CLAUDE_TOOL = /^[●⏺] [A-Za-z][\w:.-]*(?: - [^(]*)?\(/;
  const TOOL_OUTPUT = /^ {2}[⎿└]/;
  const NOT_TEXT = /\(ctrl\+o to expand\)$|^\s*(?:─{3,}|Worked for \d)/;
  const LIST_ITEM = /^\s*(?:[-*+•◦▪]|\d{1,9}[.)])\s/;

  function attach(pane) {
    const host = pane.host;
    let marks = [];
    let stale = true;
    let scannedAt = 0;
    let scanTimer = 0;
    let pointer = null;
    let shown = null;
    let frame = 0;

    const term = () => pane.term;
    const kindOf = () => {
      const session = sessionById(pane.sessionId);
      return session && (session.kind === "claude" || session.kind === "codex") ? session.kind : null;
    };

    function clearShown() {
      if (shown) shown.decoration.dispose();
      shown = null;
    }

    function clearMarks() {
      clearShown();
      for (const mark of marks) mark.marker.dispose();
      marks = [];
    }

    function logicalRows(buffer, from, to) {
      const out = [];
      while (from > 0) {
        const line = buffer.getLine(from);
        if (!line || !line.isWrapped) break;
        from -= 1;
      }
      for (let y = from; y < to; y++) {
        const line = buffer.getLine(y);
        if (!line) break;
        const text = line.translateToString(true);
        const last = out[out.length - 1];
        if (line.isWrapped && last) {
          last.text += text;
          last.rows += 1;
        } else {
          out.push({ y, rows: 1, text: text.replace(/\s+$/, "") });
        }
      }
      for (const row of out) row.text = row.text.replace(/\s+$/, "");
      return out;
    }

    function scan() {
      const t = term();
      const kind = kindOf();
      clearMarks();
      stale = false;
      scannedAt = performance.now();
      if (!t || !kind || pane.disposed) return;
      ctx.replies.ensure(pane.sessionId);
      const buffer = t.buffer.active;
      const top = buffer.viewportY;
      const rows = logicalRows(buffer, Math.max(0, top - LOOKBACK), Math.min(buffer.length, top + t.rows));
      const bullet = BULLETS[kind];
      const cursor = buffer.baseY + buffer.cursorY;
      for (let i = 0; i < rows.length; i++) {
        if (!bullet.test(rows[i].text)) continue;
        let end = i + 1;
        while (end < rows.length && (rows[end].text === "" || rows[end].text.startsWith("  ")) && !NOT_TEXT.test(rows[end].text)) end++;
        while (end > i + 1 && rows[end - 1].text === "") end--;
        const region = rows.slice(i, end);
        const tool = (kind === "claude" && CLAUDE_TOOL.test(region[0].text)) ||
          (region[1] && TOOL_OUTPUT.test(region[1].text));
        if (tool) continue;
        const marker = t.registerMarker(region[0].y - cursor);
        if (!marker) continue;
        const lines = region.map((r, n) => (n === 0 ? r.text.replace(bullet, "") : r.text.replace(/^ {2}/, "")));
        marks.push({
          marker,
          rows: region.reduce((n, r) => n + r.rows, 0),
          lines,
          rendered: ctx.replies.reduce(lines.join("\n")),
        });
        i = end - 1;
      }
      while (marks.length > MAX_MARKS) marks.shift().marker.dispose();
    }

    function asDrawn(mark) {
      const width = Math.max(10, (term() ? term().cols : 80) - 2);
      const out = [];
      for (const line of mark.lines) {
        const prev = out[out.length - 1];
        const word = line.trim().split(/\s+/)[0] || "";
        const wrapped = prev !== undefined && prev.trim() && line.trim() && !LIST_ITEM.test(line) &&
          prev.length + 1 + word.length > width - 4;
        if (wrapped) out[out.length - 1] = `${prev} ${line.trim()}`;
        else out.push(line);
      }
      return out.join("\n").replace(/\s+$/, "");
    }

    async function copyMark(mark) {
      const reply = ctx.replies.match(pane.sessionId, mark.rendered);
      if (reply) {
        await ctx.replies.copy(reply.text, "(the reply's Markdown)");
      } else {
        await ctx.replies.copy(asDrawn(mark), "(as drawn: its transcript line is not read yet)");
      }
      if (pane.focus) pane.focus();
    }

    function rowAt(point) {
      const t = term();
      const screen = t && t.element && t.element.querySelector(".xterm-screen");
      if (!screen || !t.rows) return null;
      const box = screen.getBoundingClientRect();
      if (point.x < box.left || point.x > box.right || point.y < box.top || point.y >= box.bottom) return null;
      return t.buffer.active.viewportY + Math.floor(((point.y - box.top) / box.height) * t.rows);
    }

    function place() {
      frame = 0;
      const t = term();
      if (!t || !pointer || !kindOf() || pane.disposed || (ctx.paneHidden && ctx.paneHidden(pane))) {
        clearShown();
        return;
      }
      if (stale) {
        const wait = RESCAN_MS - (performance.now() - scannedAt);
        if (wait > 0) {
          clearTimeout(scanTimer);
          scanTimer = setTimeout(() => {
            scanTimer = 0;
            if (pointer) place();
          }, wait);
          return;
        }
        scan();
      }
      const row = rowAt(pointer);
      const mark = row === null
        ? null
        : marks.find((m) => !m.marker.isDisposed && m.marker.line >= 0 && row >= m.marker.line && row < m.marker.line + m.rows);
      if (!mark) {
        clearShown();
        return;
      }
      const buffer = t.buffer.active;
      const line = Math.max(mark.marker.line, buffer.viewportY);
      if (shown && shown.mark === mark && shown.line === line) return;
      clearShown();
      const marker = t.registerMarker(line - (buffer.baseY + buffer.cursorY));
      if (!marker) return;
      const decoration = t.registerDecoration({ marker, anchor: "right", width: 3, layer: "top" });
      if (!decoration) {
        marker.dispose();
        return;
      }
      decoration.onDispose(() => marker.dispose());
      const matched = !!ctx.replies.match(pane.sessionId, mark.rendered);
      decoration.onRender((node) => {
        if (node.firstChild) return;
        node.classList.add("reply-mark");
        node.append(
          el(
            "button",
            {
              type: "button",
              className: "reply-mark-btn",
              title: matched ? "Copy this reply (its Markdown, from the transcript)" : "Copy this reply as drawn (its transcript line is not read yet)",
              "aria-label": "Copy this reply",
              onmousedown: (event) => {
                event.preventDefault();
                event.stopPropagation();
              },
              onclick: (event) => {
                event.preventDefault();
                event.stopPropagation();
                copyMark(mark);
              },
            },
            icon("copy"),
          ),
        );
      });
      shown = { mark, line, decoration };
    }

    function schedule() {
      if (!frame) frame = requestAnimationFrame(place);
    }

    const onMove = (event) => {
      pointer = { x: event.clientX, y: event.clientY };
      schedule();
    };
    const onLeave = () => {
      pointer = null;
      clearTimeout(scanTimer);
      clearShown();
    };
    host.addEventListener("mousemove", onMove, { passive: true });
    host.addEventListener("mouseleave", onLeave);

    return {
      refresh() {
        stale = true;
        if (pointer) schedule();
      },
      reset() {
        stale = true;
        clearMarks();
      },
      dispose() {
        host.removeEventListener("mousemove", onMove);
        host.removeEventListener("mouseleave", onLeave);
        clearTimeout(scanTimer);
        cancelAnimationFrame(frame);
        clearMarks();
      },
    };
  }

  return { attach };
};
