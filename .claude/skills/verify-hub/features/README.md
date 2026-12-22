# Hub feature map

One file per user-facing hub feature; the shared vocabulary for hub UX verification. Read the matching file before driving.

| Feature | File | What it is |
|---|---|---|
| Session view | [session-view.md](session-view.md) | One session's terminal, header pills, drawers; phone agent bar, Compose, Text |
| Rail and sidebar | [sidebar.md](sidebar.md) | Workspace rail, Everything triage list, per-workspace list, filter |
| Needs-you cards | [needs-you.md](needs-you.md) | Agent asks, approvals, holds: sidebar cards, Needs you sheet, session pane |
| Fleet board and Velocity | [fleet-board.md](fleet-board.md) | Every agent session in Lanes/Work/Map/List/Insights; Velocity of a git folder |
| New session | [new-session.md](new-session.md) | The launch form: agent, prompt, settings rows, templates, worktree |
| Accounts | [accounts.md](accounts.md) | Logins per agent: Settings, launcher, resume, handoff, fan-out, worker |
| Rulings | [rulings.md](rulings.md) | Operator rulings an agent records; event log only, no UI on main |

## Baseline (every recipe)

- Launched per [SKILL.md](../SKILL.md#launch) with the fake on PATH; `ST="$FW_HUB_DRIVE_DIR/state"`; `fw_session` / `fw_mcp` defined per [Seeding](../SKILL.md#seeding-state).
- Workspace `verify` on a fresh git repo: `git init -q -b main "$FLYWHEEL_SCRATCH/repo"; fw hub new verify --create --folder "$FLYWHEEL_SCRATCH/repo" --kind shell --name sh1 --state-dir "$ST"`.
- `fw hub drive doctor` green before the first drive.
- Evidence to `E="$FLYWHEEL_ARTIFACTS/verify-hub/<feature>"`, named `feature-viewport-state.png`; desktop first, then `fw hub drive viewport phone` and repeat.

## Feature file shape

H1 + one line, then exactly: `Sub-features`, `How to get to it (user POV)`, `Driving it with fw hub drive` (preconditions, desktop, phone), `Gotchas`. User paths and stable handles only; no implementation detail.
