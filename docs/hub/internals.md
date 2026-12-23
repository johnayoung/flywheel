# Hub internals

## Model

- **Workspace**: unique name + 1..32 **folders** (git or plain dirs), optionally labelled; a **missing** one refuses new sessions.
- **Session**: one PTY in one folder: `shell` (`$SHELL` or an argv), `claude`, `codex` or `gemini` (its `agy`; on `PATH`, else 400). `running`, `exited` (code or signal; scrollback stays), or `stopped` (hub stopped; `last_cwd`, `restore_error`).
- `state.json`: atomic, schema 6; older migrate, newer refused. Kill hangs up the leader's group and background jobs (Linux: `/proc`).
- One terminal size (max 500x300): a pane resizes the PTY only while focused or sole viewer; others clip. Input past 4 MiB queued for a stalled terminal is dropped.
- Env: [hub-reference](reference.md#environment), minus enclosing-agent markers (`CLAUDECODE`, `CLAUDE_CODE_*`, `AI_AGENT`, `CODEX_SANDBOX`, ...).

## Terminal emulation

- One `alacritty_terminal` emulator per session; attach = a **snapshot** (scrollback, screens, cursor, pen, modes, title, palette), then live bytes. 2 MiB scrollback; a client behind gets the screen.
- Weak links: recent output (kept across `upgrade`) resumes a dropped viewer, row diffs pace slow ones ([hub-api](api.md#terminal-websocket)).
- Not replayed: custom tab stops, blink/overline. Not emulated: `?47`/`?1047`, kitty keyboard.
- The server answers terminal queries (DA, DSR, DECRQM, OSC 4/10/11/12) once; clients must not. Colours: the last viewer-reported theme (dark first).
- Bounds: OSC strings 64 KiB, titles 4 KiB (stack 10), links 2 KiB, 8 combining marks a cell.

## Lifecycle and restore

- `start` runs `fw hub serve` detached into `hub.log`; not ready (`server.json`) by `--timeout`: SIGTERM, log tail. `stop` SIGTERMs, waits for the lock; `--force` SIGKILLs (no restore record).
- One hub per state dir (`serve.lock`); a stale `server.json` is removed.
- Shutdown records running sessions `stopped`, then SIGHUP, SIGKILL (`nohup`ed children too); SIGTERM during startup waits until serving.
- `install-service`: `~/.config/systemd/user/<name>.service` (`Type=notify`, `KillMode=mixed`) + enable/linger steps.

**Restore** (each start unless `--no-restore`) of `stopped` sessions: same id, name, order; fresh PTY.

| Recorded as | Comes back as |
|---|---|
| interactive shell (at most `-l`/`-i`) | same shell in its last cwd (Linux), else its folder |
| claude with a transcript | `claude --resume <agent_session_id>`, fresh hooks |
| codex with a rollout for its thread id | `codex <hooks> resume <thread-id>` |
| gemini with a transcript | `agy --conversation <id>`, same runtime dir, fresh secret |
| else, or agents under `--no-agent-resume` | a fresh shell (never re-runs the command) |
| folder gone | stays `stopped` with `restore_error`, retried each start |
| found `running` (crash) | not restored; `fw hub relaunch` |

## Live handoff (`fw hub upgrade`)

Replaces the hub process **ending no session**: same pids, screens, scrollback, port, status, hook secrets. Linux only.

- Binary: `--binary`, else `fw` on `PATH`, else this one; inherits the old hub's env. Older agents' hooks keep the old binary's path: upgrade in place.
- Over `handoff.sock` the old hub freezes (503, PTYs paused), closes WebSockets (**1012**), passes listener, locks, PTY masters, pidfds, snapshots, held input, resume ring; exits on ack. Input meanwhile: `nack`ed, resent.
- Failure before commit thaws the old hub; a stuck new one dies at `--timeout`. Refused (exit 4, nothing changed): protocol skew, a pre-handoff hub, a `Type=simple` unit (`install-service --force`, restart once), a binary without `--handoff`; `--allow-restart` restarts instead (sessions restored).
- Agents keep old tools, marked `stale`. `--relaunch safe-points` (default) resumes each in place, one at a time, once its turn ends idle. Never: `--never`, unresumable, ending. A failed resume stays exited.
- systemd: the new hub joins the unit's cgroup; once the manager's child (orphaned), the old one sends `MAINPID` + `BARRIER`, then exits.
- Handed-over processes are not children: exits via pidfd, no code. `attach`, `wait` reconnect within 2 min.

## Agent status

| Status | Meaning | Claude Code | Codex |
|---|---|---|---|
| `working` | busy | `UserPromptSubmit`, `PreToolUse`, `PostToolUse[Failure]` (not a subagent's after `Stop`) | `UserPromptSubmit`, `PreToolUse`, `PostToolUse`; screen: `Working (12s • esc to interrupt)` |
| `blocked` | waits on a person | `PermissionRequest`; `Notification` permission / elicitation / `agent_needs_input`; screen: a known dialog 3 s unhooked | `PermissionRequest` once its dialog shows; screen: approvals, MCP forms, folder trust, hooks review |
| `done` | finished a turn **this client** has not viewed | `Stop`, `StopFailure` | `Stop`, `Interrupt`; rollout: a failed turn |
| `idle` | seen, or waiting for a first prompt | `SessionStart`; viewed `done`; `idle_prompt` while working | `SessionStart`; viewed `done`; screen: the composer (`›`) |
| `unknown` | no signal, or agent ended | `SessionEnd`, exit | `SessionEnd`, exit; no rule matches 3 s |

- **Shown** (`state`, the UI): adds `asking`, `compacting`, `failed`, `background` (subagents or background commands outlive the turn; a command lost for 2h is dropped).
- **Idle is not authorization**: an unknown prompt is idle or unknown.
- Hook / `notify` reports win; screen rules fill gaps. Esc fires no Claude hook: a seen turn at the prompt 3 s is `idle`, a dialog closing onto a running turn `working`.
- Seen is per client id (REST: anyone): a visible, focused page used in 5 min; a turn watched from start, to 30 min.
- Rollup: a workspace's most urgent shown session, blocked > working > done > idle. Fan-out candidates roll up `idle` until a pick; an unseen grading is one `done`.
- Claude: `--session-id <uuid>` (`agent_session_id`), hooks via `--settings` (merged with yours) POST to the hub or run `<this binary> hub report`.
- Codex 0.156+: 12 hooks by `-c hooks.*`, trusted by the hashes `codex app-server` lists for exactly those commands (cached per login and version in `codex-hooks.json`; never "trust all"), in one `hooks.state` with the trust a login carries over, `--no-daemon`. Older, or no hashes: `notify` and the screen only (`fw hub explain`, doctor say so). The rollout adds tokens, quota, failed turns.
- A lost Codex or Gemini stop report: 10 s after the rollout's `task_complete` / `turn_aborted`, or agy's idle status line (or at Codex's next prompt), the hub ends the turn itself, once.
- A Codex command with no result at the stop is `background` until its rollout row says it ended; a subagent's tokens come from its own rollout.

**Gemini** (`agy`, 1.6.2+): hooks, MCP and rules live in `<state-dir>/gemini/<session>/` (0700, reused by every resume of its conversation, removed with its last session), passed by `--add-dir` / `--settings`; nothing goes to the repo or `~/.gemini`.

- Hooks and status line are translated to Claude's events. A turn is `done` once the root and every subagent stopped; Esc and approvals show only in the status line and on the screen (Esc: `idle`, not `done`); its account email is dropped unread. A command still running at the stop is `background`. Its own question is answered by keys, each sent only while the screen shows that question.
- agy connects MCP after its first prompt, so the hub opens and closes `/mcp` first (not over your typing); the first prompt waits in the queue. Its server `flywheel` shadows a repo's own of that name.
- Compaction has no hook: a `CHECKPOINT` transcript row counts, and the next hook reply restates saved state and rulings.
- Not there: accounts, hub-written permission rules (agy keeps them in your `settings.json`; the hub never sends that option).

## Detection manifests

Per-kind TOML rules read against the screen's **live bottom**: `crates/flywheel-hub/detect/{claude,codex,gemini,shell}.toml`, each replaced wholesale by `<state-dir>/agent-detection/<kind>.toml` (re-read within 1 s; invalid: logged, ignored).

Fields: `kind` (file name), `version` (`explain` shows it); `[[rule]]`s, first whose every clause holds wins: `id`, `state` (`working` | `blocked` | `idle` | `hold`: keep the status), `detail`, `detail_line` (regexes; capture 1 is the detail);
`[[rule.when]]` clauses: `lines` (the last N non-empty rows, 1-100, 30), `line` / `not_line` (regexes), `any` / `all` / `none` (case-insensitive text).

- Pin `blocked` rules to a dialog's footer (quoted text must not match). Limits: 64 rules, 8 clauses, 16 patterns per list, 400 chars, 64 KiB per file; read every 250 ms at most. Shell rules only answer `explain`.
- `fw hub explain S` (UI `why?`): status, source (`hook`, `manifest` + rule, `heuristic`, `hub`), a fresh screen read with evidence, why each rule missed.

## Terminal client: `fw hub attach`

Local or over SSH (`--url`, `FW_HUB_TOKEN`).

- No SESSION: a picker. Attached: snapshot, then raw bytes; typing verbatim; the PTY follows this terminal; a relaunch elsewhere reattaches.
- Prefix `C-b` (`--prefix C-a`): `d` detach, `s` switch, `t` status bar (`--no-status`), `r` redraw, `?` keys, twice sends it.
- 256 KiB in flight at most (then a fresh snapshot); the terminal restored on any exit. Token rotated: a state-dir one is re-read, a given one exits 1.

## Layout: tabs and split panes

Per workspace: tabs of split trees, one session per pane, stored on the hub; active tab, focus, zoom per browser. Keys: [hub-reference](reference.md#keyboard-shortcuts).

- Tab bar: `+`, double-click renames, middle-click closes. A session dropped on a pane edge splits, mid-pane shows it. A new-shell split opens an agent's companion first.
- Panes stay 40x8 cells+ (else a new tab). Closing a pane leaves its session running; removing one closes its panes. Only the active tab attaches; 12 tabs, 12 panes each. Phones (< 760 px): one pane, chips.
- Browser checks: `scripts/hub-e2e.sh [suite]` (`e2e/*.mjs`); `check.sh` runs them on hub changes (`HUB_E2E=1|0`), skips without chromium. Page errors fail. Network: 400/150 kbps, 300 ms. A failed suite reruns once: `FLAKY hub browser: <suite> (passed on rerun; ...)`; two failures fail (`HUB_E2E_RERUN=0`: no rerun).
- Timing budgets fail only under 25% CPU busy (else `SLOW`); ceilings (cold load over wire 10000 ms, `cold_load_bytes` 1,000,000) fail at any load. `check.sh` prints `skipped N tests: Docker unavailable`.

## Web UI

- Sidebar: **rail** (Everything, workspace tiles) + **list** (Needs you, Moving, Resting; a tile: its sessions). Row: dot, name, one fact; leads nest kids; the rest: inspector (hover, `I`).
- Title, favicon count blocked, done; `#session=<id>` survives reloads. A dropped or silent (no pong in 6 s) socket keeps the screen and reconnects (2-10 s), catching up.
- Keys typed while down wait (`N queued`), sent in order once back; dropped (said) if the session changed. Unacked 500 ms: `sending…`. Assets: gzipped, `?v=`-addressed, cached for good.
- Drawers share the stage's right edge; phones: sheets. First run: import offers, a 30 s tour. Themes: auto, dark, light.
- Vendored (`web/vendor/`, licensed): xterm.js (+ fit, web-links, search), JetBrains Mono, JuliaMono for gaps.

## Phone

Pinned to the visual viewport (the keyboard shrinks the terminal); PTY 16+ rows. Beside another viewer it keeps that size (swipe sideways pans).

- **Needs you** (atop Everything; start screen: cards): blocked, asking, failed (oldest first), `N finished`.
- **Key bar** (touch): `esc` arrows `enter` `^c`; then `tab` `shift-tab` sticky `ctrl` `alt`, `/ | ~ -`, `pgup` `pgdn`, text size, `kbd`, `compose`. An agent's: a message field (Compose) under the keys, the rest behind `keys`.
- **Quick answers**: a blocked dialog's options as buttons (AskUserQuestion: from input, if shown). **Compose**: multi-line text, bracketed paste + Enter (Claude: per line, ^J joins); drafts per session.
- The keyboard rises only from `kbd` or Compose. Tools labelled, `copy` (Commands, Replies) and `text` first; **text**: scrollback as page text for native selection, Copy all. **Alerts** (per device, https or localhost): blocked or done while hidden or idle 5 min.
- **Lite mode** (Settings > Terminal; `auto`: the browser says slow, under 64 KB/s, or 3+ round trips at 300 ms+): paced terminals (protocol 2 `lite`), hidden panes none, side panels wait (60 s), re-lists every 3 s at most.
- **Install**: PWA; offline, cached.

## Search

`Ctrl Shift F`, `fw hub search`: one query across all sessions.

- Sources: `scrollback` (exited sessions too), `transcript` (text, tool calls, results; no thinking), `commands`.
- Literal or `regex` (linear-time), case-insensitive unless `case`, at most 1 KiB, one line. Newest first; 20 per session and source, 200 total; `offset` pages.
- Bounds: 1.5 s (then `partial`), 2 at once, transcript indexes 256 MiB (dropped 10 min unused).
- The UI also asks every reachable machine (6 s each); CLI `--machine`.

## Recording

`fw hub record start|stop SESSION` (or the `rec` pill); `fw hub record get NAME -o demo.cast`.

- Opt-in: `recordings/<session>-<UTC time>.cast`, asciinema v2, from a screen snapshot. `recordings.part_cap` rotates to `<base>.part<N>.cast`, opening on its last screen; `dir_cap` deletes the oldest finished.
- Ends on stop, exit, relaunch, hub stop; `upgrade` continues the file. An active one is not deleted (409).
- `/replay#<name>`: seek with marker ticks, 0.5-8x, idle gaps cut to 2 s, follows parts.

## Push notifications

ntfy-compatible POST when an agent becomes **blocked** or **done**. Config: [hub-reference](reference.md#notifytoml); test: palette "Send a test push".

- `<session> is blocked|done`, workspace, kind, branch, detail, `Click:` its URL (`Priority: high` if blocked); never terminal content, paths, tokens.
- Sent once the status held `settle_secs`, nobody views it, a done turn is unseen; once per spell, `debounce_secs` per session and status. One POST (10 s, no redirects or proxy env); failures logged.

## Doctor

`fw hub doctor`: `ok | info | warn | FAIL` per finding, each with a `fix:`; read-only.

Checks: `fw` / `flywheel` on PATH (a script or other program: FAIL; another build: warn), the running `hub`'s version, `claude` / `codex` / `agy` and `claude hooks` / `codex hooks` (missing, no `--version`, too old, hooks refused), `codex login`, each per login, `claude setup` (version, sign-in), `gemini setup` (also first run),
state dir and secrets (owner, 0700 / 0600), config files (`fw hub config check`), `recordings` (90%: info, past `dir_cap`: warn), `port`, `tailscale`, `browser`, `systemd` (linger, WSL, unit `Type`), `clock`, `disk` (< 2 GiB warn, < 512 MiB FAIL).
