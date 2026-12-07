"use strict";

window.FwHubNet = function (ctx) {
  const FPS = 4;
  const SLOW_RTT_MS = 300;
  const FAST_RTT_MS = 150;
  const MIN_SAMPLE = 24 * 1024;
  const SLOW_BPS = 64 * 1024;
  const FAST_BPS = 256 * 1024;
  const SAMPLES = 7;
  const MIN_RTT_SAMPLES = 3;
  const BURST_MS = 100;
  const DEFERRED_MS = 60000;
  const RELIST_MS = 3000;

  const REMEMBER_MS = 10 * 60 * 1000;
  const REMEMBER_KEY = "fw-hub-net-slow";

  const rtts = [];
  let rate = null;
  let rateAt = 0;
  const RATE_FOR_MS = 5 * 60 * 1000;
  let measuredSlow = (() => {
    try {
      return Date.now() - Number(localStorage.getItem(REMEMBER_KEY) || 0) < REMEMBER_MS;
    } catch (_) {
      return false;
    }
  })();
  function remember() {
    try {
      if (measuredSlow) localStorage.setItem(REMEMBER_KEY, String(Date.now()));
      else localStorage.removeItem(REMEMBER_KEY);
    } catch (_) {
    }
  }
  const listeners = new Set();
  const deferred = new Map();
  let shown = null;

  const connection = navigator.connection || navigator.mozConnection || navigator.webkitConnection || null;
  function connectionSlow() {
    if (!connection) return false;
    if (connection.saveData) return true;
    if (["slow-2g", "2g", "3g"].includes(connection.effectiveType)) return true;
    return (connection.rtt > 0 && connection.rtt >= SLOW_RTT_MS * 1.5) || (connection.downlink > 0 && connection.downlink < 1);
  }

  const median = (list) => {
    if (!list.length) return null;
    const sorted = [...list].sort((a, b) => a - b);
    return sorted[Math.floor(sorted.length / 2)];
  };

  function remeasure() {
    const rtt = median(rtts);
    if (rate !== null && Date.now() - rateAt > RATE_FOR_MS) rate = null;
    const rateSlow = rate !== null && rate < SLOW_BPS;
    const rateFast = rate !== null && rate > FAST_BPS;
    const rttSlow = rtt !== null && rtts.length >= MIN_RTT_SAMPLES && rtt >= SLOW_RTT_MS;
    const rttFast = rtt !== null && rtts.length >= MIN_RTT_SAMPLES && rtt < FAST_RTT_MS;
    const slowNow = rateSlow || (rttSlow && !rateFast);
    const fastNow = (rttFast && !rateSlow) || (rateFast && (rtt === null || rtt < SLOW_RTT_MS));
    if (!measuredSlow && slowNow) measuredSlow = true;
    else if (measuredSlow && fastNow && !connectionSlow()) measuredSlow = false;
    if (slowNow || fastNow) remember();
    changed();
  }

  function pref() {
    const value = ctx.prefs.get("terminal.lite", "auto");
    return ["auto", "on", "off"].includes(value) ? value : "auto";
  }

  const autoSlow = () => measuredSlow || connectionSlow();

  function lite() {
    const p = pref();
    return p === "on" || (p === "auto" && autoSlow());
  }

  function changed() {
    const now = lite();
    if (now === shown) return;
    shown = now;
    if (!now) flushDeferred();
    for (const fn of listeners) {
      try {
        fn(now);
      } catch (error) {
        console.error(error);
      }
    }
  }

  function flushDeferred() {
    const jobs = [...deferred.values()];
    deferred.clear();
    for (const fn of jobs) {
      try {
        fn();
      } catch (error) {
        console.error(error);
      }
    }
  }
  setInterval(() => {
    if (deferred.size && lite()) flushDeferred();
  }, DEFERRED_MS);

  function defer(key, fn) {
    if (!lite()) {
      fn();
      return;
    }
    deferred.set(key, fn);
  }

  let relistAt = 0;
  let relistTimer = 0;
  function relist(fn) {
    if (!lite()) {
      fn();
      return;
    }
    if (relistTimer) return;
    const wait = Math.max(0, relistAt + RELIST_MS - Date.now());
    relistTimer = setTimeout(() => {
      relistTimer = 0;
      relistAt = Date.now();
      fn();
    }, wait);
  }

  let rttAt = -Infinity;
  function noteRtt(ms) {
    if (!(ms >= 0) || ms > 60000) return;
    const now = performance.now();
    const burst = now - rttAt < BURST_MS;
    rttAt = now;
    if (burst) return;
    rtts.push(ms);
    while (rtts.length > SAMPLES) rtts.shift();
    remeasure();
  }

  function noteTransfer(bytes, ms) {
    if (bytes < MIN_SAMPLE || !(ms > 0)) return;
    rate = (bytes * 1000) / ms;
    rateAt = Date.now();
    remeasure();
  }

  function measurePage() {
    try {
      const [nav] = performance.getEntriesByType("navigation");
      if (nav && nav.responseStart > nav.requestStart) noteRtt(nav.responseStart - nav.requestStart);
      for (const entry of performance.getEntriesByType("resource")) {
        const ms = entry.responseEnd - entry.responseStart;
        if (entry.transferSize >= MIN_SAMPLE && ms > 0) noteTransfer(entry.transferSize, ms);
      }
    } catch (_) {
    }
  }

  if (connection && connection.addEventListener) connection.addEventListener("change", () => remeasure());
  ctx.prefs.onChange((ids) => {
    if (ids.includes("terminal.lite")) changed();
  });

  function toggle() {
    ctx.prefs.set("terminal.lite", lite() ? "off" : "on", { device: true });
    changed();
  }

  function describe() {
    const p = pref();
    const rtt = median(rtts);
    const facts = [
      rtt !== null ? `round trip ${Math.round(rtt)} ms` : "",
      rate !== null ? `${Math.round(rate / 1024)} KB/s` : "",
      connection && connection.effectiveType ? `browser says ${connection.effectiveType}` : "",
    ].filter(Boolean).join(", ");
    const state = lite() ? "on" : "off";
    return `Lite mode ${state} (${p}${p === "auto" && autoSlow() ? ": slow link" : ""})${facts ? ` -- ${facts}` : ""}`;
  }

  measurePage();
  window.addEventListener("load", () => setTimeout(measurePage, 0));
  shown = lite();

  return {
    FPS,
    lite,
    pref,
    toggle,
    describe,
    defer,
    relist,
    noteRtt,
    noteTransfer,
    pending: () => deferred.size,
    slowLink: autoSlow,
    onChange: (fn) => listeners.add(fn),
  };
};
