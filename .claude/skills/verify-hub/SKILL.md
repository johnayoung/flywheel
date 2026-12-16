---
name: verify-hub
description: "Launch an isolated fw hub, health-check it, drive a named hub feature (session view, sidebar, needs-you cards, fleet board, rulings) on desktop and phone, and leave screenshot evidence. Use before calling any hub UI change ready, to reproduce a hub UI bug, or when asked to pilot the hub as the operator."
---

# Verify the hub

Drive the real hub UI through `fw hub drive` (one headless Chromium, one isolated hub). Feature recipes: [features/README.md](features/README.md).

Never drive the operator's live hub: a phone viewport attached alone resizes the shared PTY, and clicks answer real agents. `launch` is isolated by default; `--hub URL --token-file F` only when explicitly asked.

## Launch

```bash
export FW_HUB_DRIVE_DIR="$FLYWHEEL_SCRATCH/hub-drive"   # also the default
SKILL=.claude/skills/verify-hub                          # from the repo root
mkdir -p "$FLYWHEEL_SCRATCH/seed" "$FLYWHEEL_SCRATCH/claude-config"
PATH="$PWD/$SKILL/bin:$PATH" FW_SEED_DIR="$FLYWHEEL_SCRATCH/seed" \
  CLAUDE_CONFIG_DIR="$FLYWHEEL_SCRATCH/claude-config" SHELL=/bin/sh \
  fw hub drive launch --viewport desktop --json
```

- Empty state, `--no-flywheel`, port 0. The JSON gives the hub URL, token path, state dir (`$FW_HUB_DRIVE_DIR/state`).
- Ready = launch returned 0: logged in and the app shell is usable. A listening port alone is not ready.
- `launch` starts the hub with the caller's whole environment (`PATH`, `CLAUDE_CONFIG_DIR`, `SHELL`, `FW_SEED_DIR`) and its sessions inherit it, so `claude` resolves to the fake in `bin/` ([seeding](#seeding-state)). Omit the prefix to pilot real agents.
- Testing a branch: `cargo build -p flywheel --bin fw` in the worktree, then `export PATH="$PWD/target/debug:$PATH"` before launch so every `fw` (yours, the hub's, the fake's `fw hub report`) is your change, not the last upgrade.

## Doctor

`fw hub drive doctor --json`: read-only. Run it first, after anything surprising, and after every failed drive. Each failing line names its fix. A healthy doctor with a wedged UI: `fw hub drive open /` and re-drive, or stop and relaunch.

## Drive

| Verb | Use |
|---|---|
| `open ROUTE` | `/`, `#session=ID` |
| `click TARGET` / `type TEXT TARGET [--submit]` / `press KEY` | user actions (`Escape`, `Control+k`, `Alt+n`) |
| `select OPTION TARGET` | pick a `<select>` option by label |
| `wait TARGET [--gone] [--timeout MS]` | wait on state, never sleep |
| `snapshot [TARGET]` | aria tree as text: assert on it |
| `viewport desktop\|phone\|WxH` | 1440x900 / 390x844 touch |
| `eval JS` | last resort; reads `state.attached`, `state.sessions` |

`open "#session=ID"` is a same-page hash change: an open sheet (fleet board, needs you) stays on top. `press Escape` first and check the screenshot shows what you claim.

TARGET preference: `--name NAME [--role ROLE] [--exact]` > `--attr data-action=VALUE` / `--testid` > `--text` > `--css`. Names match by substring: add `--exact` or `--role` when an error lists candidates. Terminal input goes through `fw hub send SESSION TEXT --enter --state-dir "$FW_HUB_DRIVE_DIR/state"`; read it back with `fw hub read`.

## Evidence

```bash
E="$FLYWHEEL_ARTIFACTS/verify-hub/needs-you"
fw hub drive screenshot "$E/needs-you-desktop-card.png"
fw hub drive snapshot > "$E/needs-you-desktop-card.aria.txt"
```

- Name `feature-viewport-state.png` (`sidebar-phone-open.png`). Prove each journey on desktop and phone.
- Capture the action's before and after, plus the side effect (the agent received the reply, the CLI shows the change), not only the final screen.
- Evidence lives in `$FLYWHEEL_ARTIFACTS`, never the repo or `$FLYWHEEL_SCRATCH` (wiped at session end).

## Cleanup

`fw hub drive stop --json` kills only what launch started (browser, hub). Then `ls "$E"`: the evidence must still be there. Stop after every failed iteration too. `rm -rf "$FW_HUB_DRIVE_DIR"` only when relaunching from empty: the stopped hub records its sessions for restore.

## Seeding state

The isolated hub starts empty. `ST="$FW_HUB_DRIVE_DIR/state"`; every `fw hub` verb takes `--state-dir "$ST"`.

- Workspace + shell session: `git init -q -b main "$FLYWHEEL_SCRATCH/repo"; fw hub new verify --create --folder "$FLYWHEEL_SCRATCH/repo" --kind shell --name sh1 --state-dir "$ST"`.
- Fake agent session (the e2e pattern, `bin/claude`): the prompt `seed:NAME` makes it write `$FW_SEED_DIR/NAME.id` (session id, report secret) and capture what it receives in `NAME.raw`, reporting one turn per reply that ends in Enter (so an answered ask clears). With `NAME.ask.json` present it raises that ask (an `ask_operator` body, as in `crates/flywheel-hub/e2e/needs.mjs`) as a needs-you card. With `NAME.turn` present it reports one finished turn (status `done`); without either it never reports, so it has no status and no fleet lane.

```bash
HUB="http://$(jq -r .listen "$ST/server.json")"; TOK=$(cat "$ST/token")
WS=$(fw hub ls --state-dir "$ST" --json | jq -r '.workspaces[] | select(.name=="verify") | .id')
fw_session() { curl -fsS -H "Authorization: Bearer $TOK" -H 'content-type: application/json' \
  -d "{\"workspace_id\":\"$WS\",\"kind\":\"claude\",\"name\":\"$1\",\"prompt\":\"seed:$1\",\"cols\":100,\"rows\":30}" "$HUB/api/sessions"; }
fw_mcp() { read -r SID SEC < "$FW_SEED_DIR/$1.id"; curl -fsS -H 'content-type: application/json' \
  -H "x-flywheel-session: $SID" -H "x-flywheel-secret: $SEC" \
  -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$2\",\"arguments\":$3}}" "$HUB/api/telemetry/mcp"; }
```

- `workspace_id` must be the id, not the name. `fw_mcp NAME TOOL ARGS_JSON` calls a hub MCP tool as that session (rulings, labels, messages).
- Real agents (pilot as operator): `fw hub new verify --kind claude --name pilot1 --state-dir "$ST"` without the fake on PATH. Claude's folder-trust prompt shows as a hold (cursor on "No, exit"): answer the card, or `fw hub send pilot1 $'\x1b[B\r' --raw --state-dir "$ST"`. Do not tell them how to behave; answer their cards as the operator would and check what each received.
- Fake transcript JSONL must be compact (`"type":"text"`, no spaces): the hub pre-filters byte-exact.

## Maintain

- A hub UI change that lands updates its feature file (handles, routes, sequence) in the same branch; a new user-facing feature gets a file and an index row.
- Gotchas found while driving go in that feature's `Gotchas`, not in memory.
- Behavior the map describes that the app no longer does: fix the map if the change was intended, otherwise report a regression; never weaken a journey to pass.
- Not provable headless: Android Gboard typing into xterm, native selection handles. Ask the operator for on-device feedback.
