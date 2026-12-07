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
      ...[...document.querySelectorAll("script[src]")].map((s) => s.src),
      ...[...document.querySelectorAll('link[rel="stylesheet"], link[rel="preload"], link[rel="icon"]')].map((l) => l.href),
    ];
    registration.active.postMessage({ type: "fw-hub-shell", urls });
  }

  register().then(keepShell);
  document.documentElement.classList.toggle("standalone", standalone());

  return { supported, register, forget, standalone, onMessage };
};
