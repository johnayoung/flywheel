# CLAUDE.md

Flywheel is a Rust orchestration loop for AI coding agents: it owns the lifecycle of a single task (invoke, validate envelopes, verify via graders, record attempts, retry). The product is the `flywheel` / `fw` binary pair (crate `crates/flywheel`).

## Workspace layout (the hard line)

Eight crates under `crates/<name>/src/`. Dependencies point one way; core imports nothing downstream.

- **`flywheel-agents`**: below core. Agent adapters (Claude Code, Codex), normalized events, execution hosts. Depends on no flywheel crate. `docs/agent-harness.md`.
- **`flywheel-core`**: the lifecycle of a **single task**; knows nothing about its caller. Entry points are hidden verbs (`flywheel workflow run|is-done|set-model`). Most contributors only touch this.
- **`flywheel-orchestrator`**: **many** tasks: prerequisite DAG, work sources, claims/leases, multi-worker, phases, autopilot. Owns `task_claims`.
- **`flywheel-worktree`**: git-worktree submit strategy + daemon (`flywheel worker`).
- **`flywheel-container`**: Docker sandbox backend (`fw worker --sandbox container --image IMAGE`).
- **`flywheel-eval`**: `fw eval` (frozen task sets replayed under pinned variants, held-out oracles). Owns `eval_*` tables.
- **`flywheel-hub`**: `fw hub` web workspace (axum, one PTY per session, REST + WebSocket, plain-JS UI in `web/`, telemetry in `src/telemetry/`). Depends on no flywheel crate. Docs: `docs/hub.md` + `docs/hub/*.md` hold prose; verb, flag, hub.toml, key, route, and event tables render from code (`src/reference.rs`, `<!-- generated: NAME -->` markers, `fw docs hub-reference`): add a flag or route, edit no doc.
- **`flywheel`**: top of stack; routes every operator verb.

Cross-task concepts (DAG, scheduling, claims) live in the orchestrator, never core. Test: would one `run_task(task, lifecycle, store)` call need it? If not, it goes above the line.

Home and project identity: `crates/flywheel-orchestrator/src/home.rs` (single source for every home path; `$FLYWHEEL_HOME`, default `~/.flywheel`; project id in `.git/config` `flywheel.projectid`). All runtime artifacts live under `$FLYWHEEL_HOME/projects/<id>/`; no verb writes into the repo tree. No policy file: `WorkPolicy` (`policy.rs`) is synthesized from home project, config, and verb flags.

Config: eight keys; precedence flag > env > personal (`projects/<id>/config.toml`) > repo (`.flywheel.toml`, honored after `fw trust`) > user (`$FLYWHEEL_HOME/config.toml`) > default. Loader `config.rs`, trust `trust.rs`. Verbs running repo commands load with `Access::Execute`, read verbs `Access::ReadOnly`.

Plugins are compile-time registries (`crates/*/src/*registry.rs`); no runtime discovery.

## Docs

`docs/` specs override inferred behavior; index in `docs/README.md`. Most used: `task-schema.md`, `task-lifecycle.md`, `loop.md`, `persistence-tables.md` (canonical DDL `crates/flywheel-core/schema/persistence-schema.sql`, Postgres mirror alongside; every table partitioned by `project_id`), `orchestration.md`, `strategy.md`, `configuration.md`, `cli.md`. Curated docs are embedded for `fw docs` (`crates/flywheel/src/docs.rs`). New feature work is specced in `fw project path --specs`.

## Commands

```bash
scripts/check.sh                                     # gate: rustfmt -> clippy -D warnings -> tests scoped to changes -> hub browser checks if hub changed
CHECK_FULL=1 scripts/check.sh                        # every test
cargo test -p flywheel-core --test it module_purity  # one integration-test module
cargo test -p flywheel-core harness                  # one crate, one filter
cargo install --path crates/flywheel                 # install flywheel + fw
```

Stable Rust 1.91, edition 2024. Unit tests in-module; integration tests as modules of one `tests/it/main.rs` per crate (add a `mod`, not a new file). Docker-backed tests skip without a daemon.

Run the suite via `scripts/check.sh`, not bare `cargo test`: quiet on success, dumps output on failure. Wrap other long commands: `scripts/run_silent.sh "<desc>" <command>`.

Many agents share this CPU: iterate with `cargo check -p <crate>` / `cargo clippy -p <crate> --all-targets` and filtered tests; `cargo build` only for a binary you need. Never touch `Cargo.lock` or Cargo/rustc config without asking.

For files over ~800 lines (`autopilot.rs`, `workflow.rs`, `submitter.rs`, `daemon.rs`, `policy.rs`, `claims.rs`), use serena `get_symbols_overview` / `find_symbol`, not a whole-file read.

## Non-negotiable invariants

- **`Task` is input-source agnostic.** `Task::new` is first-class; no field may name a path/file/payload/raw/source.
- **Agent claims are untrusted.** Agent status feeds verification; the harness owns transitions.
- **The original task definition is immutable.** Clarifications go in lifecycle records.
- **Agents are external CLIs** (`claude` stream-json, `codex`) driven through `flywheel-agents`; no in-process SDK.
- **The worker never commits to the operator's branch.** Landing is the `SubmitStrategy`'s job; phase bookkeeping lives in `refs/flywheel/loop-base/<phase>`. Nothing lands unverified against the exact base it lands on.

## Rules

No emojis anywhere. Checks below name their fix; `scripts/guard-test.sh` verifies the pointers.

| Rule | Enforced by |
|---|---|
| No comments but `// SAFETY:`, shebangs, clap `///` help | `scripts/comments.sh` |
| Core `task.rs`, `lifecycle.rs`, `envelope.rs` pure; I/O in `loaders.rs` | `crates/flywheel-core/tests/it/module_purity.rs:assert_pure` |
| Hub doc prose: per-page budgets, links resolve, no stale routes/events | `crates/flywheel-hub/src/docs_drift.rs` |
| Never edit or commit in the control checkout | `scripts/guard.sh:control checkout`, `scripts/hooks/pre-commit` |
| No `CARGO_TARGET_DIR`, `-j`/`--jobs` | `scripts/guard.sh:ctd_msg`, `scripts/guard.sh:jobs_msg` |
| `scripts/check.sh` bare, never piped or `; echo` | `scripts/guard.sh:pipe_msg`, `scripts/guard.sh:echo_msg` |
| Ask before `cargo add/remove/update/clean`, `--release` | `scripts/guard.sh:found_ask` |
| Conventional Commits; no AI co-author trailer | `scripts/hooks/commit-msg`, `scripts/commits.sh` |

## After editing Rust

- **Default:** run `scripts/check.sh` and confirm green before reporting done; clippy warnings are failures.
- **Hub session started by another session:** `cargo fmt`, `cargo clippy -p <crate> --all-targets -- -D warnings`, targeted tests; the lead runs `check.sh` and one review per milestone before landing.
- **Flywheel worker run** (prompt asks for a `<!-- LOOP_STATUS -->` envelope): same scoped checks plus the task's graders; never `check.sh` (the landing runs it).
