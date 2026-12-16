"use strict";

async function restoreWorkspace() {
  const remembered = workspaceById(state.currentWorkspace);
  const order = [remembered, ...state.workspaces.filter((w) => w !== remembered)].filter(Boolean);
  for (const workspace of order) {
    let layout;
    try {
      layout = await ensureLayout(workspace.id);
    } catch (_) {
      continue;
    }
    if (state.attached || window.location.hash) return;
    if (!layout || !layout.tabs.length) continue;
    const view = viewOf(workspace.id);
    const tab = layout.tabs.find((t) => t.id === view.tab) || layout.tabs[0];
    const leaves = L.panes(tab.root).filter((leaf) => leaf.session && sessionById(leaf.session));
    const leaf = leaves.find((p) => p.id === view.focus[tab.id]) || leaves[0];
    const session = leaf ? leaf.session
      : layout.tabs.flatMap((t) => L.sessionsOf(t.root)).find((id) => sessionById(id));
    if (session) {
      await openSession(session);
      return;
    }
  }
}

async function boot() {
  const fonts = document.fonts
    ? Promise.all([
      document.fonts.load('13px "FW Term"'),
      document.fonts.load('600 13px "FW Term"'),
      document.fonts.load('13px "FW Symbols"', "\u23bf"),
    ])
    : Promise.resolve();
  await Promise.all([
    Promise.race([fonts, new Promise((r) => setTimeout(r, 1500))]).catch(() => {}),
    Promise.race([settings.start(), new Promise((r) => setTimeout(r, 1500))]).catch(() => {}),
  ]);
  theme = themePref();
  applyTheme(theme, false);
  loadKinds();
  document.querySelectorAll("kbd").forEach((k) => {
    if (k.textContent === "Alt") k.textContent = MOD;
  });
  document.querySelectorAll("[title]").forEach((node) => {
    node.title = node.title.replace(/\bAlt\b/g, MOD);
  });
  await machines.start();
  try {
    await refresh();
  } catch (error) {
    showError(error);
  }
  const panelLink = /^#(flywheel|gate|digest)=(.+)$/.exec(window.location.hash);
  if (panelLink) {
    history.replaceState(null, "", window.location.pathname);
    const value = decodeURIComponent(panelLink[2]);
    if (panelLink[1] === "flywheel") flywheel.open(value);
    else if (panelLink[1] === "digest") digests.follow(`#digest=${value}`);
    else if (/^[A-Za-z0-9_-]{1,128}$/.test(value)) {
      flywheel.reload().catch(() => {}).then(() => flywheel.openGate(value)).then((found) => {
        if (!found) commands.toast("That gate is no longer waiting: it was decided, or its run moved on.", { timeout: 6000 });
      });
    }
  }
  const match = /^#session=([0-9a-f]+)$/.exec(window.location.hash);
  if (match) {
    if (sessionById(match[1])) openSession(match[1]);
    else detach(STALE_LINK, "Session removed.");
  } else if (!phone()) {
    await restoreWorkspace().catch(() => {});
  }
  let hashSeq = 0;
  const followHash = async (event) => {
    const seq = ++hashSeq;
    const target = /^#session=([0-9a-f]+)$/.exec(new URL(event.newURL).hash);
    if (!target) {
      if (state.attached) detach();
      return;
    }
    if (target[1] === state.attached) return;
    const before = state.attached;
    const nav = state.navSeq;
    if (!sessionById(target[1])) await refresh().catch(() => {});
    if (seq !== hashSeq || nav !== state.navSeq) return;
    if (state.attached && state.attached !== before) return;
    const hash = window.location.hash;
    if (hash && hash !== target[0] && hash !== `#session=${before}`) return;
    if (sessionById(target[1])) await openSession(target[1]);
    else if (state.attached) history.replaceState(null, "", `#session=${state.attached}`);
    else detach(STALE_LINK, "Session removed.");
  };
  window.addEventListener("hashchange", (event) => followHash(event).finally(() => { state.hashSettled++; }));
  startPolling();
  connectEvents();
  if (!panelLink) digests.start();
  specs.start();
}

boot();
