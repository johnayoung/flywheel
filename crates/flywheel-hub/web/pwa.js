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
  const own = document.currentScript;
  const build = own && new URL(own.src, location.href).searchParams.get("v");
  const MODULES = { "needs-flow": ["needs-flow.css", "needs-flow.js"] };
  const loads = new Map();
  const url = (file) => new URL(`/assets/${file}${build ? `?v=${encodeURIComponent(build)}` : ""}`, location.href).href;
  const fetchOne = (file) =>
    new Promise((resolve, reject) => {
      const sheet = file.endsWith(".css");
      const node = document.createElement(sheet ? "link" : "script");
      if (sheet) node.rel = "stylesheet";
      node[sheet ? "href" : "src"] = url(file);
      node.onload = () => resolve();
      node.onerror = () => {
        node.remove();
        reject(new Error(`could not load ${file}`));
      };
      document.head.append(node);
    });

  function load(name) {
    if (!loads.has(name)) {
      const files = MODULES[name];
      const pending = files ? Promise.all(files.map(fetchOne)) : Promise.reject(new Error(`no module ${name}`));
      pending.catch(() => loads.delete(name));
      loads.set(name, pending);
    }
    return loads.get(name);
  }

  return { load, urls: () => Object.values(MODULES).flat().map(url) };
})();
