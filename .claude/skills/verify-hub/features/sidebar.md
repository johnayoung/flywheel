# Rail and sidebar

The left sidebar: a rail of tiles (Everything, one per workspace, New workspace, tools) and a list beside it. Everything shows triage groups (Needs you, Moving, Resting); a workspace tile shows that workspace's sessions.

## Sub-features

- `sb-everything`: `Everything` tile lists Needs you cards, `Moving`, and a folded `Resting` group (names inline when folded).
- `sb-workspace`: a workspace tile scopes the list to it; the list title becomes its name with `N sessions`; clicking the picked tile again hides or shows the list (desktop only).
- `sb-row`: a session row (`NAME, KIND, STATE`) attaches it; the active row has `aria-current`.
- `sb-filter`: `Filter sessions` box takes name words, `ws:WORKSPACE`, `is:STATE`; `Enter` attaches the first match, `Escape` clears.
- `sb-tools`: rail tools `Search every session`, `Fleet board`, `Loops`, `Activity`, `Settings`, `More` (palette, fan-out, theme, alerts, relaunch all, machines, sharing, sign out).
- `sb-empty`: no sessions shows `No sessions yet. start one`; nothing active shows `Nothing needs you. Nothing is moving.`
- `sb-phone`: below 760px the sidebar is a drawer behind `Show sessions`; picking a session closes it.

## How to get to it (user POV)

- Always visible on desktop; on a phone tap `Show sessions` (top left of the header).
- `Alt /` focuses the filter (and opens the drawer on a phone).
- `Alt Shift N` new workspace, `Alt N` new session.

## Driving it with fw hub drive

Preconditions: baseline; a second workspace `other` (`git init -q -b main "$FLYWHEEL_SCRATCH/other"; fw hub new other --create --folder "$FLYWHEEL_SCRATCH/other" --kind shell --name sh2 --state-dir "$ST"`); one fake agent `fw_session idle`.

Desktop:

- **Everything.** `fw hub drive click --name Everything --role button`; `fw hub drive snapshot --name "Workspaces and sessions"` lists `Moving` or `Resting` with `idle`, `sh1`, `sh2`; screenshot `sidebar-desktop-everything.png`.
- **Resting fold.** `fw hub drive click --name Resting --role button`; the group toggles `aria-expanded`; screenshot `sidebar-desktop-resting-open.png`.
- **Workspace scope.** `fw hub drive click --name other --role button --exact`; list title reads `other`, only `sh2` listed; screenshot `sidebar-desktop-workspace.png`. Click it again: the list hides; again: it returns.
- **Filter.** `fw hub drive type "ws:verify" --name "Filter sessions" --role searchbox`; only `verify` rows remain; screenshot `sidebar-desktop-filter.png`; `fw hub drive press Escape`.
- **Attach.** `fw hub drive click --name "sh1, shell" --role button`; header crumb reads `sh1`.

Phone (`fw hub drive viewport phone`, `fw hub drive open /`):

- **Open drawer.** `fw hub drive click --name "Show sessions"`; `fw hub drive wait --name "sh1, shell" --role button`; screenshot `sidebar-phone-open.png`.
- **Pick closes.** `fw hub drive click --name "sh1, shell" --role button`; the header crumb reads `sh1` (`fw hub drive snapshot --css "#term-header"`) and the screenshot `sidebar-phone-attached.png` shows the terminal, not the list.

## Gotchas

- Names match by substring. A tile's name gains its needs (`verify: 1 needs you`, `Everything: 1 needs you`), so `--exact` on a tile fails while anything asks; pick workspace names that are not prefixes of each other. Rows: `"NAME, KIND"`.
- The phone drawer slides off-canvas but stays in the aria tree: prove it closed by screenshot and the header, never `wait --gone` on a row.
- `Show sessions` gains a suffix (`Show sessions (1 done elsewhere)`): never `--exact`.
- Scope, `Resting` open, list hidden, and dense rows persist in the browser profile: a later recipe starts where this one left. `Resting` defaults open on a phone, folded on desktop.
- `--side` must stay 18.5rem on desktop (16.5rem at 761-1100px): wider squeezes the header path meter. Layout regressions: `scripts/hub-e2e.sh layout`.
- Needs-you cards in this list are covered in [needs-you.md](needs-you.md).
