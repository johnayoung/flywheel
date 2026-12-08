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
- **`flywheel-hub`**: `fw hub` web workspace (axum, one PTY per session, REST + WebSocket, plain-JS UI in `web/`, telemetry in `src/telemetry/`). Depends on no flywheel crate. Docs: `docs/hub.md` + `docs/hub/*.md`; `src/docs_drift.rs` fails the build when they drift from the CLI, `hub.toml` keys, keymap, routes, or plugin events.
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

Run the suite through `scripts/check.sh`, not bare `cargo test`: it is quiet on success and dumps output only on failure. Wrap other long commands the same way: `scripts/run_silent.sh "<desc>" <command>`.

Many agents share this machine's CPU:
- Iterate with `cargo check -p <crate>` / `cargo clippy -p <crate> --all-targets` and filtered tests; `cargo build` only for a binary you need, never `--release` unless asked.
- Never add/remove/upgrade dependencies or touch `Cargo.lock` without asking; never `cargo clean`, `cargo update`, or change Cargo/rustc config.

For files over ~800 lines (`autopilot.rs`, `workflow.rs`, `submitter.rs`, `daemon.rs`, `policy.rs`, `claims.rs`), use serena `get_symbols_overview` / `find_symbol` / `find_referencing_symbols` instead of reading the whole file.

## Non-negotiable invariants

- **`task.rs`, `lifecycle.rs`, `envelope.rs` in `flywheel-core` are pure**: no `std::fs/io/env/process/net`, `tokio::`, `File::`, `read_to_string`. Enforced by `tests/it/module_purity.rs`; never weaken it, move I/O into `loaders.rs`.
- **`Task` is input-source agnostic.** `Task::new` is first-class; no field may name a path/file/payload/raw/source.
- **Agent claims are untrusted.** Agent status feeds verification; the harness owns transitions.
- **The original task definition is immutable.** Clarifications go in lifecycle records.
- **Agents are external CLIs** (`claude` stream-json, `codex`) driven through `flywheel-agents`; no in-process SDK.
- **The worker never commits to the operator's branch.** Landing is the `SubmitStrategy`'s job; phase bookkeeping lives in `refs/flywheel/loop-base/<phase>`. Nothing lands unverified against the exact base it lands on.

## Conventions

Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`, `refactor:`, `test:`). No emojis anywhere.

## After editing Rust

- **Default:** run `scripts/check.sh` and confirm green before reporting done; clippy warnings are failures.
- **Hub session started by another session:** `cargo fmt`, `cargo clippy -p <crate> --all-targets -- -D warnings`, targeted tests; the lead runs `check.sh` and one review per milestone before landing.
- **Flywheel worker run** (prompt asks for a `<!-- LOOP_STATUS -->` envelope): same scoped checks plus the task's graders; never `check.sh` (the landing runs it).

## Comments

Do not write comments in code. The only allowed kinds: `// SAFETY:` notes on unsafe code, shebang lines, and `///` help on clap-derived CLI items (it is `fw --help` text). `scripts/check.sh` runs a comment gate that fails on any other comment, naming file:line; `scripts/comments.sh --base <rev>` reports counts.
