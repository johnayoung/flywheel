"use strict";

window.FwHubFmt = (() => {
  function tokens(n) {
    n = n || 0;
    if (n < 1000) return String(n);
    if (n < 1e6) return `${(n / 1e3).toFixed(n < 1e4 ? 1 : 0)}k`;
    return `${(n / 1e6).toFixed(2)}M`;
  }

  function dollars(usd, estimated) {
    if (!usd) return "$0";
    const about = estimated ? "~" : "";
    if (usd < 0.01) return `${about}$${usd.toFixed(4)}`;
    if (usd < 100) return `${about}$${usd.toFixed(2)}`;
    return `${about}$${Math.round(usd)}`;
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

  function pauseLabel(account) {
    if (account === null || account === undefined) return "all accounts";
    if (account === "") return "cli login";
    return account.endsWith(":") ? `${account.slice(0, -1)} cli login` : `@${account}`;
  }

  return { pauseLabel, tokens, dollars, plural, bytes, kindLabel, withKey, pathTail, placeUnder, stillRunning };
})();
