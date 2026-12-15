"use strict";

window.FwHubPwa = function () {
  const supported = "serviceWorker" in navigator && window.isSecureContext;
  let ready = null;

  function register() {
    if (!supported) return Promise.resolve(null);
    if (!ready) {
      ready = navigator.serviceWorker
        .register("/sw.js", { scope: "/" })
        .then(() => navigator.serviceWorker.ready)
        .catch(() => null);
    }
    return ready;
  }

  function forget() {
    if (supported && navigator.serviceWorker.controller) {
      navigator.serviceWorker.controller.postMessage({ type: "fw-hub-forget" });
    }
  }

  const standalone = () =>
    window.matchMedia("(display-mode: standalone)").matches || navigator.standalone === true;

  function onMessage(handler) {
    if (!supported) return;
    navigator.serviceWorker.addEventListener("message", (event) => handler(event.data || {}));
  }

  function keepShell(registration) {
    if (!registration || !registration.active) return;
    const urls = [
      ...(window.FwHubLazy && navigator.serviceWorker.controller ? window.FwHubLazy.urls() : []),
      ...[...document.querySelectorAll("script[src]")].map((s) => s.src),
      ...[...document.querySelectorAll('link[rel="stylesheet"], link[rel="preload"], link[rel="icon"]')].map((l) => l.href),
    ];
    registration.active.postMessage({ type: "fw-hub-shell", urls });
  }

  register().then(keepShell);
  document.documentElement.classList.toggle("standalone", standalone());

  return { supported, register, forget, standalone, onMessage };
};

window.FwHubLazy = (() => {
  const v = document.currentScript && new URL(document.currentScript.src, location.href).searchParams.get("v");
  const MODULES = {
    "needs-flow": ["needs-flow.css", "needs-flow.js"],
    fleet: ["app-fleet.css", "fleet.js"],
    loops: ["app-loops.css", "loops.js"],
    evals: ["app-evals.css", "evals.js"],
  };
  const loads = new Map();
  const url = (file) => new URL(`/assets/${file}${v ? `?v=${encodeURIComponent(v)}` : ""}`, location.href).href;
  const one = (file) =>
    new Promise((resolve, reject) => {
      const css = file.endsWith(".css");
      const node = document.createElement(css ? "link" : "script");
      if (css) node.rel = "stylesheet";
      node[css ? "href" : "src"] = url(file);
      node.onload = resolve;
      node.onerror = () => {
        node.remove();
        reject(new Error(`could not load ${file}`));
      };
      document.head.append(node);
    });
  const load = (name) => {
    if (!loads.has(name))
      loads.set(
        name,
        Promise.all(MODULES[name].map(one)).catch((error) => {
          loads.delete(name);
          throw error;
        }),
      );
    return loads.get(name);
  };
  const module = (name, make) => {
    let made = null;
    return {
      now: () => made,
      get: () => (made ? Promise.resolve(made) : load(name).then(() => (made = made || make()))),
    };
  };
  return { load, module, urls: () => Object.values(MODULES).flat().map(url) };
})();
