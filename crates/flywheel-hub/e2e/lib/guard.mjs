export function guardPages(browser, check, { droppedSockets = false } = {}) {
  const noise = (t) => t.startsWith("Failed to load resource") || (droppedSockets && t.startsWith("WebSocket connection to "));
  const newContext = browser.newContext.bind(browser);
  browser.newContext = async (...args) => {
    const ctx = await newContext(...args);
    ctx.on("page", (pg) => {
      pg.on("console", (m) => {
        if (m.type() === "error" && !noise(m.text())) check(false, `console error: ${m.text()}`);
      });
      pg.on("pageerror", (e) => check(false, `uncaught page error: ${e.message}`));
    });
    return ctx;
  };
}
