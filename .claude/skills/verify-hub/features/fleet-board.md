# Fleet board and Velocity

A sheet listing every agent session (shells excluded), with views: Lanes, Work, Map, List, Insights, Velocity. Velocity reads a workspace folder's git history: how fast `feat:`/`fix:` changes land and whether they stay in. Describes main; this UI is being reworked, so re-check handles after that lands.

## Sub-features

- `fb-open`: rail `Fleet board`, or the `NN live` counter in the Everything list header, opens the sheet `Every agent session`.
- `fb-lanes`: default view; lanes `Needs you`, `Moving`, `Waiting on time`, `Finished`, `Idle`, each labelled `TITLE: COUNT`.
- `fb-views`: tabs `Lanes`, `Work`, `Map`, `List` (status filters), `Insights`; the last view picked is remembered.
- `fb-velocity`: tab `Velocity`; chips `7 days` / `30 days` / `90 days`; sections `Shipping`, `Staying in`, `By week`, `Reworked features`; `Workspace` / `Folder` selects appear only when there is more than one git one.
- `fb-cli`: `fw hub fleet [--lanes|--work]`, `fw hub velocity --workspace W --days N`: the same numbers.

## How to get to it (user POV)

- Rail tool `Fleet board`, or the `NN live` counter atop the Everything list.
- `Close the fleet board` or `Escape` closes it.

## Driving it with fw hub drive

Preconditions: baseline; two fake agents: `fw_session idle`, and `gate` seeded per [needs-you.md](needs-you.md) and left unanswered (the `Needs you` lane); a git workspace with history, cloned from the control checkout (its `origin/HEAD` is main):

```bash
git clone -q "$(git worktree list | head -n 1 | cut -d' ' -f1)" "$FLYWHEEL_SCRATCH/velo-repo"
fw hub new velo --create --folder "$FLYWHEEL_SCRATCH/velo-repo" --kind shell --name velo-sh --state-dir "$ST"
fw hub velocity --workspace velo --days 30 --state-dir "$ST"    # the numbers the UI must show
```

Desktop:

- **Lanes.** `fw hub drive open /`; `fw hub drive click --name "Fleet board" --role button`; `fw hub drive wait --name "Every agent session"`; `fw hub drive snapshot --css "#fl-lanes"` shows `Needs you: 1` with `gate` and `idle` in another lane; screenshot `fleet-board-desktop-lanes.png`.
- **List.** `fw hub drive click --name List --role tab`; screenshot `fleet-board-desktop-list.png`.
- **Velocity.** `fw hub drive press Escape`; `fw hub drive click --name "velo-sh, shell" --role button` (Velocity follows the attached session's workspace); `fw hub drive click --name "Fleet board" --role button`; `fw hub drive click --name Velocity --role tab`; `fw hub drive wait --text "Reworked features" --timeout 30000`; `fw hub drive snapshot --css "#fl-velocity"`: `landings` / `features` / `fixes` equal the CLI's `shipping:` line; screenshot `fleet-board-desktop-velocity-30d.png`.
- **Window.** `fw hub drive click --name "7 days" --role button`; numbers match `fw hub velocity --workspace velo --days 7`; screenshot `fleet-board-desktop-velocity-7d.png`.

Phone (`fw hub drive viewport phone`): `fw hub drive click --name "Show sessions"`, then `fw hub drive click --name "Fleet board" --role button` (opening closes the drawer); repeat Lanes and Velocity; screenshots `fleet-board-phone-lanes.png`, `fleet-board-phone-velocity.png`.

## Gotchas

- The view is stored in the browser profile (`fw-fleet-view`): the next open starts on the last tab, not Lanes.
- Velocity with no git workspace says `No workspace with a git folder.`; a repo with no `feat:`/`fix:` commits in window shows only `Shipping` and `No feat:/fix: commits in window.` The baseline `verify` repo has no commits.
- A clone of a worktree points `origin/HEAD` at the worktree's branch, not main; clone the control checkout.
- A cold Velocity read takes seconds (`Reading N days of git history...`); wait on `Reworked features`, never sleep.
- No `select` verb: with several git workspaces, attach a session in the one you want instead of using the `Workspace` select.
