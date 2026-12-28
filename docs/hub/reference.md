# Hub reference

Every `fw hub` verb, flag, and file. `<!-- generated -->` sections are rendered from code by `fw docs hub-reference`. Front door: [hub](../hub.md).

## Conventions

- `SESSION` / `WS`: id, unique id prefix, or name (exact name beats prefix; `activity` also takes names its journal or a machine knows).
- A closed output pipe (`| head -1`) ends a verb quietly (exit 0).
- Exit codes: 0 ok, 1 failed, 2 bad usage/config, 3 no hub for the state dir, 4 handoff refused (incompatible), 5 hub busy (retry). `doctor`, `tls`, `config` work hubless (exit 0), saying so.
- Every verb but `report` and `role` takes `--state-dir DIR` (default `$FLYWHEEL_HOME/hub`).
- `{remote}` = `[--url URL] [--token T] [--fingerprint SHA256]`: a hub elsewhere; prefer `FW_HUB_TOKEN` (argv is world-readable).
- `{machine}` = `[--machine NAME]`: a machine registered on that hub, via its proxy; `{at}` = `{remote} {machine}`.
- `{serve}` = the [serve flags](#serve-flags).
- `{target}` = `--name N [--role R] [--exact]|--text S|--testid I|--attr K=V|--css S`: the element a `drive` verb acts on.

## Verbs

Generated from the clap tree (`fw docs hub-reference`; on GitHub, `fw hub VERB --help`). Grouped: [hub](../hub.md#verbs). More: [hub-workflows](workflows.md), [hub-internals](internals.md).

<!-- generated: verbs -->

## Serve flags

Taken by `serve`, `start`, `install-service`; each sets its row's [hub.toml](#hubtoml) key (flag wins); `--notify-url` overrides `notify.toml` `url` (shows in `ps`: prefer the file).

<!-- generated: serve-flags -->

## hub.toml

`<state-dir>/hub.toml`; **flag > file > default** (a list flag replaces it). Unknown keys, bad values: errors (`serve` exits 2). Re-read within 1 s: live keys apply, the rest at restart; invalid edits ignored.

<!-- generated: hub-toml -->

**Build budget:** sessions get `MAKEFLAGS`/`CARGO_MAKEFLAGS` (`-j<jobs> --jobserver-auth=fifo:<state-dir>/build-jobserver.fifo`, `jobs - 1` tokens) and `RUST_TEST_THREADS`/`NEXTEST_TEST_THREADS`;
in a Cargo linked worktree, `CARGO_BUILD_BUILD_DIR=<state-dir>/builds/<worktree>-<hash>` (deleted with it; bins: `target/`) and `SCCACHE_BASEDIRS` += worktree, build dir (sccache 0.21+ keys match across worktrees).
The hub's own values win (jobserver pair together). Unheld: refilled.

**Build sweep:** linked worktrees' `target/` (Cargo, git-ignored); hub build dirs; in `roots` (2 deep) `CACHEDIR.TAG` caches (idle 1h), untagged targets' profiles;
ended sessions' Cargo targets, `node_modules`, venvs, Go modules, `.scratch-wiped-*`; eval `target/*`, `validate/*/*` unless `validate.lock` held; in all/folders' `target/incremental/`: units' older sessions, idle ones whole.
Kept: what a live session/process uses (cwd, files, maps, mounts; `incremental/`: cargo/rustc), a root `.fw-keep-build` (line 1: RFC 3339 expiry), idle under `merged_idle` (`stale_idle`: unmerged worktrees, units), anything unsure. Rechecked per delete, oldest first, every 10m.

**Worktree reap** runs every 10m. Lossless close removes a clean, unlocked linked worktree idle past `worktree_idle` if no live session or process uses it, no `.fw-keep-build` or ignored files except build output remain, and its branch is an ancestor of its base. Detached heads and squash merges stay. Gone changes are forgotten.
The hub remembers the newest recorded base for that worktree and branch across session and change removal and restarts. A missing base protects the worktree. Without a match the hub uses the default branch. Legacy records lacking checkout identity never match.

## notify.toml

`<state-dir>/notify.toml`, `chmod 600`. Behaviour: [hub-internals](internals.md#push-notifications).

```toml
url = "https://ntfy.example.com/hub"
token = "tk_..."  # optional Bearer (or user:pass@ in the URL: Basic)
events = ["blocked", "done"]  # default both
debounce_secs = 30  # one push per session and status per window
settle_secs = 3  # a status must hold this long to push (max 60)
detail = false  # leave out what a blocked agent asks (default true)
```

## plugin.toml

**A plugin runs as you, unsandboxed.** Copy a dir to `<state-dir>/plugins/<name>/`; **disabled** until `fw hub plugin enable NAME`; re-scanned every 2 s. Sample: `plugins/hello`. Protocol: [hub-api](api.md#plugins).

```toml
description = "Ping me when an agent is stuck"
command = ["./hook.sh"]  # argv, no shell; ./x in the plugin dir, bare names on PATH
timeout_secs = 10  # 1-300
[[events]]
on = "status.changed"  # any event in api.md#plugin-events
statuses = ["blocked", "done"]  # optional (status.changed)
kinds = ["claude", "codex"]  # optional (broadcast.sent: any target; never fanout.finished)
[[actions]]  # palette "Plugin: <title>", Settings > Plugins
id = "summarize"
title = "Summarize this session"
context = "session"  # an attached session (default "hub")
command = ["./summarize.py"]  # optional: else the top-level one
```

## UI settings

`Alt ,` or the sidebar gear; stored by the hub (`settings.json`), any kept for **this device** only.

Sections: Appearance, Terminal, Keyboard, Notifications, Agents, Plugins, Digest (writes hub.toml `[digest]`), Server (hub.toml, read-only).

**Key bindings**: up to 4 per action, `mod+...+key`. Refused (422): keys the browser/OS keep (`ctrl+w`, `ctrl+t`, `alt+tab`, `meta+`), keys terminals need (no modifier, `ctrl+c`, `ctrl+d`), duplicates per scope.

## Keyboard shortcuts

In a terminal (fixed): **Shift+Enter** types `^J` (a new prompt line in agents). **Ctrl+C** copies a selection (none: `^C`); **Ctrl+V** pastes (image-only clipboard: `^V`, for Claude Code).

`session.reference` (`alt+i`) puts another session into the focused one, unsent: a reference its agent reads live (`fw hub read <id> --source recent --lines 200`, same machine), or its last 200 lines.

Defaults, all rebindable (Settings > Keyboard). `mod` = Ctrl (Cmd on macOS); `alt` = Alt (Ctrl Option on macOS); `prefix.*` keys follow `prefix.arm` when on.

<!-- generated: keys -->

Also: `F2`/double-click renames, `Delete` closes a focused sidebar row.

## Environment

| Variable | |
|---|---|
| `FLYWHEEL_HOME` | default `~/.flywheel` |
| `FW_HUB_TOKEN` | token for `{remote}` verbs |
| `FW_HUB_MACHINE_SECRET` | `machine add` secret |
| `FLYWHEEL_PG_DSN`, `DATABASE_URL` | Flywheel panel Postgres DSN |
| `BROWSER` | `fw hub open`'s opener |
| `CLAUDE_CONFIG_DIR`, `CODEX_HOME` | transcripts/rollouts (`~/.claude`, `~/.codex`) |
| set in sessions | `FLYWHEEL_HUB_SESSION`, `FLYWHEEL_HUB_WORKSPACE`, `TERM=xterm-256color`; agents `FLYWHEEL_HUB_REPORT_SOCKET`, `FLYWHEEL_HUB_REPORT_SECRET`, `FLYWHEEL_ARTIFACTS`, `FLYWHEEL_SCRATCH` |
| set by an account | Claude: `CLAUDE_CODE_OAUTH_TOKEN`, minus the outranking `ANTHROPIC_API_KEY`/`ANTHROPIC_AUTH_TOKEN`; Codex: `CODEX_HOME`, minus `OPENAI_API_KEY`/`CODEX_API_KEY`/`CODEX_ACCESS_TOKEN` |

## State dir

All files 0600, the dir 0700.

- `token`; `logins.json` (login-cookie digests); `state.json` (workspaces, sessions, layouts, templates, fan-outs, queues; schema 7); `settings.json`; `hub.toml`, `notify.toml`; `coord.db` (leases), `reviews.db`, `specs.db`, `reports/`, `artifacts/<id>` (`scratch/` wiped at its process's exit, not hub stop/relaunch; the rest kept to `artifacts rm`).
- `server.json`, `serve.lock`, `report.sock`, `handoff.sock` (address, lock, sockets); `hub.log[.1..3]`.
- `machines.json` (plaintext credentials), `peers.json`, `shares.json` (digests); `commands/<id>.json` (blocks, replies, usage), `usage-archive.json` (removed sessions').
- `recordings/`, `plugins/`, `plugins.json`, `plugin-logs/`, `agent-detection/` (detection overrides), `tls/` (local CA); `activity*.jsonl`, `activity-clients.json`; `digest.json`, `digest.lock`; `loops.json`, `loops/`; `open-<id>.html`; `claude-accounts/<name>.token`; `codex-accounts/<name>/` (a login's `CODEX_HOME`), `codex-accounts/conversations.json` (which login held which).
