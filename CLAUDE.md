# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Flywheel is a Rust orchestration loop for AI coding agents — it owns the execution lifecycle of a single task (invoke, validate envelopes, verify via graders, record attempts, retry). The product is the `flywheel` / `fw` binary pair (crate `crates/flywheel`).

## Workspace layout (the hard line)

A Cargo workspace of eight crates under `crates/`, each with its source in `crates/<name>/src/`. The dependency arrow points one way only — core imports nothing downstream:

- **`flywheel-agents`** — bottom of the stack, below core: the multi-agent execution layer (adapters, normalized events, execution hosts; Claude Code and Codex adapters shipped). Depends on no other flywheel crate. Design doc: `docs/agent-harness.md`.
- **`flywheel-core`** — the lifecycle of a **single task**. Knows nothing about who calls it. Its workflow entry points are hidden verbs on the binary (`flywheel workflow run|is-done|set-model`). This is the only crate most contributors touch.
- **`flywheel-orchestrator`** — built on core: drives **many** tasks (selection over a prerequisite DAG, work sources, claims/leases, multi-worker, phases, the autopilot intake daemon). Owns its own store (`task_claims`). Library only.
- **`flywheel-worktree`** — built on the orchestrator: the git-worktree submit strategy + daemon, one worked example of a consumer. Library only; spawned via `flywheel worker`.
- **`flywheel-container`** — built on the orchestrator: the Docker sandbox execution backend (the agent CLI in headless stream-json via `docker exec` against a bind-mounted worktree, driven through the `flywheel-agents` claude-code adapter under `DockerExecHost`). A sibling consumer of the orchestrator like `flywheel-worktree`. Library only; activated via `fw worker --sandbox container --image IMAGE`.
- **`flywheel-eval`** — built on the orchestrator: `fw eval` (frozen task sets from past work, replayed under pinned agent-setup variants as `fw worker` subprocesses in throwaway clones, judged by held-out oracles, reported with the measured noise). Owns its own store tables (`eval_*`). Library only.
- **`flywheel-hub`** — `fw hub`: the web workspace for AI coding agents (axum server owning one PTY per session, workspaces of git repos, token auth, REST + WebSocket API, the embedded plain-JS web UI under `crates/flywheel-hub/web/`, and session telemetry under `src/telemetry/`: every agent session's tool calls, turns, plan, context, and cost as events in `telemetry.db`, folded into the fleet board and forwarded to a collector hub). Depends on no other flywheel crate; nothing below `flywheel` depends on it. Docs: `docs/hub.md` (front door: security, quickstart, feature map) + `docs/hub/{reference,api,security,workflows,internals}.md`; `crates/flywheel-hub/src/docs_drift.rs` fails the build when they drift from the CLI, `hub.toml` keys, keymap, routes, or plugin events.
- **`flywheel`** — top of stack: the unified product shell. Binaries `flywheel` and `fw` (one implementation, two entries) route every operator verb and own the operator console.

Cross-task concepts (prerequisites/DAG, scheduling, claims) live in the orchestrator, never in core. When adding to core, ask: would a single `run_task(task, lifecycle, store)` invocation — one task, no scheduler — need it? If not, it belongs above the line.

The flywheel home (`$FLYWHEEL_HOME`, default `~/.flywheel`) and project identity (`flywheel.projectid` in the repo's `.git/config`) live in `crates/flywheel-orchestrator/src/home.rs`, the single source for every home path; `flywheel-hub` mirrors only its default state dir (`$FLYWHEEL_HOME/hub`), pinned by a test in the `flywheel` crate. Store verbs default to `$FLYWHEEL_HOME/projects/<id>/`; a repo's legacy `flywheel.toml` / `.flywheel/` is ignored with a one-line notice. Every runtime artifact (tasks, store, worktrees, logs, merge lock, held-out registry) lives under the project dir; no verb writes into the repo tree beyond the `.git/config` id. There is no policy file: `WorkPolicy` (`policy.rs`) is synthesized from the home project, the config, and verb flags (`RunFlags`: `fw worker --source/--repo/--label/--require-triage-receipt/--sandbox/--image/--agent`).

Config is eight keys from `$FLYWHEEL_HOME/config.toml` (user), the committed `.flywheel.toml` (repo: `verify`, `protected_paths`, `land`, `project_id` only, honored after `fw trust`), and `$FLYWHEEL_HOME/projects/<id>/config.toml` (personal); precedence flag > env > personal > repo > user > default. Loader: `crates/flywheel-orchestrator/src/config.rs`; trust (`trust.json`, keyed by local project id + file sha256): `trust.rs`. Verbs that run repo commands load with `Access::Execute` (refuse untrusted unattended), read verbs with `Access::ReadOnly`.

Plugins (stores, work sources, submit strategies, agent adapters) are compile-time registries (`crates/*/src/*registry.rs`); there is no runtime plugin discovery.

Authoritative specs in `docs/` override any inferred behavior. Full index: `docs/README.md`.

- `docs/vision.md` — what the loop is and is not
- `docs/task-schema.md` — `Task`/`Grader`/`Context` shape and validation rules
- `docs/task-lifecycle.md` — `Lifecycle`/`Attempt`/`Status`/`Outcome` and transition rules
- `docs/loop.md` — iteration envelope (`<!-- LOOP_STATUS -->`) and harness behavior
- `docs/persistence-tables.md` — the store catalog; canonical DDL is `crates/flywheel-core/schema/persistence-schema.sql` (SQLite, WAL, foreign keys on, optimistic concurrency on `version`; Postgres mirror `persistence-schema-postgres.sql` alongside). Every table but the schema-version sentinels is partitioned by an opaque `project_id` key the opener supplies (core never resolves projects); a behind schema is refused naming `fw db upgrade`
- `docs/data-taxonomy.md` — authoritative state vs. telemetry split
- `docs/orchestration.md` — multi-task scheduling, claims/leases, the orchestrator store and ledgers
- `docs/work-sources.md` — the `WorkSource` seam and shipped sources (directory, github, github_ci, github_review)
- `docs/strategy.md` — the `SubmitStrategy`/`SandboxHandle` landing seam and shipped strategies (merge, PR, container)
- `docs/sandbox.md` + `docs/container-backend.md` — the sandbox-as-deploy model, its built-in defaults, and the Docker backend
- `docs/held-out-gate.md` — the execute-time held-out landing gate
- `docs/configuration.md` — the eight config keys, repo-file trust, verb flags, and where every removed setting went
- `docs/cli.md` — the `flywheel`/`fw` verbs and operator console
- `docs/autopilot.md` — the autopilot intake daemon (tiers, scoring, CLI, console)
- `docs/workflow.md` — how flywheel develops itself: the spec-driven authoring pipeline and the runtime loop
- `docs/team-mode.md` — team mode: GitHub as the shared control plane
- `docs/eval.md` — `fw eval`: sets, variants, replays, judging, reports

Curated docs (`cli`, `configuration`, `task-schema`, `loop`, `workflow`, `strategy`, `sandbox`, `held-out-gate`, `autopilot`, `eval`, `team-mode`, `hub`, `hub-reference`, `hub-api`, `hub-security`, `hub-workflows`, `hub-internals`) are embedded in the binary for `fw docs` (`crates/flywheel/src/docs.rs`); a rebuild picks up edits.

New feature work is specced in the project's central specs dir (`fw project path --specs`, under `$FLYWHEEL_HOME/projects/<id>/specs/`; `fw spec export DIR` copies it out). There is no `docs/roadmap.md`.

## Commands

```bash
scripts/check.sh                                  # gate: rustfmt -> clippy -D warnings -> tests scoped to what changed, quiet on success
CHECK_FULL=1 scripts/check.sh                     # every test (before a release)
cargo test -p flywheel-core --test it module_purity  # one integration-test module (iterating)
cargo test -p flywheel-core harness               # one crate, one name filter (iterating)
cargo test -p flywheel-core -- --nocapture        # show test output (iterating)
cargo build --release -p flywheel                 # target/release/{flywheel,fw}
cargo install --path crates/flywheel              # install flywheel + fw from this checkout
```

Stable Rust, `rust-version` 1.91, edition 2024. Unit tests live in-module (`#[cfg(test)]`); integration tests in `crates/<name>/tests/`, mostly as modules of one `tests/it/main.rs` binary per crate (add a `mod` there, not a new top-level file: each file is another link step). Docker-backed tests (Postgres, container backend) skip themselves without a daemon.

**Run the full suite through `scripts/check.sh`, not bare `cargo test`.** It wraps each gate in `scripts/run_silent.sh` (context-efficient backpressure): output is suppressed on success — one `ok` line per gate — and dumped in full only on the first failure. Use the bare `cargo test` forms above only while iterating; set `RUN_SILENT_VERBOSE=1` to stream output live. Run any other verification command the same way: `scripts/run_silent.sh "<desc>" <command>`.

**Many agents share this machine's CPU.** While iterating:
- `cargo check -p <crate>` / `cargo clippy -p <crate> --all-targets`; `cargo build` only when you need a binary to run, never `--release` unless the task asks.
- Scope to the crate you changed (`-p`) and filter tests to your change; `scripts/check.sh` once, at the end.
- Do not add, remove, or upgrade dependencies (or touch `Cargo.lock`) without asking; never run `cargo clean`, `cargo update`, or change Cargo/rustc config.

## Reading large modules

The `serena` MCP server (auto-loaded from the committed `.mcp.json`) provides language-server-backed symbol retrieval. For any file over ~800 lines — e.g. `crates/flywheel-orchestrator/src/autopilot.rs`, `crates/flywheel-core/src/workflow.rs`, `crates/flywheel-worktree/src/submitter.rs`, `crates/flywheel-worktree/src/daemon.rs`, `crates/flywheel-orchestrator/src/policy.rs`, `crates/flywheel-orchestrator/src/claims.rs` — use `get_symbols_overview` to map it, then `find_symbol` to pull only the target symbol and `find_referencing_symbols` for its callers. Do not `Read` a whole large module to make a localized edit: whole-file reads of these modules are the dominant per-task context cost, and reading one repeatedly across an iteration is what triggers auto-compaction.

## Non-negotiable invariants

- **IMPORTANT: `task.rs`, `lifecycle.rs`, and `envelope.rs` in `flywheel-core` are pure.** No `std::fs`/`std::io`/`std::env`/`std::process`/`std::net`/`tokio::`/`File::`/`read_to_string`. Enforced by `crates/flywheel-core/tests/it/module_purity.rs`. Do not weaken the test to make a feature fit — move file/JSON code into `crates/flywheel-core/src/loaders.rs` instead.
- **IMPORTANT: `Task` is input-source agnostic.** Direct struct construction (`Task::new`) is a first-class API; loaders are optional conveniences. No `Task` field may name a path/file/payload/raw/source.
- **Agent claims are untrusted.** Agent-reported status feeds verification, never authoritative lifecycle state. The harness owns transitions.
- **Original task definition is immutable.** Execution-time clarifications belong in lifecycle records, not in the `Task`.
- **Agents are external CLIs.** Flywheel drives the `claude` (stream-json) and `codex` CLIs as subprocesses through `flywheel-agents`; there is no in-process agent SDK and no transport setting. `flywheel-agents` must not depend on any other flywheel crate.
- **The worker never commits to the operator's branch.** Landing is the `SubmitStrategy`'s job (FF-merge or PR); phase bookkeeping lives in the `refs/flywheel/loop-base/<phase>` ref namespace, materialized into a `.loop-base` dotfile only when a phase archives. Nothing lands that was not verified against the exact base it lands on (submit-time rebase re-runs command graders).

## Conventions

- Commits use Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`, `refactor:`, `test:`) — matches existing history.
- No emojis anywhere — code, commits, docs, comments.

## After editing Rust

Before reporting the task done, run the full gate with `scripts/check.sh` (rustfmt -> clippy -D warnings -> cargo test; there is no hosted CI, this is the gate) and confirm it is green. Treat clippy warnings as build failures; fix them in the same turn.

**Exception: hub sessions started by another session** (a lead's child): run `cargo fmt`, `cargo clippy -p <crate> --all-targets -- -D warnings`, and the targeted tests for what you changed, then report. The lead runs `scripts/check.sh` and one review per milestone, just before landing.

**Exception: flywheel worker runs** (your prompt asks for a `<!-- LOOP_STATUS -->` envelope). Do not run `scripts/check.sh`: the landing runs it as the standing verify on the exact tree that lands, so running it yourself only repeats a ~7 min suite. Instead run `cargo fmt`, `cargo clippy -p <each crate you touched> --all-targets -- -D warnings`, and the targeted tests your change affects (`cargo test -p <crate> <filter>`), then the task's own graders.
