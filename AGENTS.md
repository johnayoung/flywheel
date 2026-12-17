# AGENTS.md

Flywheel is a Rust orchestration loop for AI coding agents; the product is the `flywheel` / `fw` binary pair (`crates/flywheel`). Crate map and specs: `docs/README.md` (`docs/` specs override behavior inferred from code). Test layout and setup: `CONTRIBUTING.md`.

## Judgment no check makes

- `flywheel-core` owns the lifecycle of a **single task** and knows nothing about its caller. Cross-task concepts (DAG, scheduling, claims) go in `flywheel-orchestrator`. Test: would one `run_task(task, lifecycle, store)` call need it? If not, it goes above core.
- `Task` is input-source agnostic: `Task::new` is first-class; no field names a path/file/payload/raw/source.
- Agent claims are untrusted; the harness owns transitions. The original task definition is immutable; clarifications go in lifecycle records.
- Agents are external CLIs driven through `flywheel-agents`; no in-process SDK.
- The worker never commits to the operator's branch; landing is the `SubmitStrategy`'s job. Nothing lands unverified against the exact base it lands on.
- No verb writes into the repo tree; runtime artifacts live under `$FLYWHEEL_HOME/projects/<id>/` (paths: `crates/flywheel-orchestrator/src/home.rs`).
- Verbs that run repo commands load config with `Access::Execute`; read verbs with `Access::ReadOnly` (`config.rs`, trust gate).
- New feature work is specced in `fw project path --specs`.

## Working here

- Gate: `scripts/check.sh` (scoped to changes; `CHECK_FULL=1` for all). Wrap other long commands in `scripts/run_silent.sh "<desc>" <command>`.
- Many agents share this CPU: iterate with `cargo check -p <crate>`, `scripts/lint-ratchet.sh -p <crate>` (shares the gate's clippy cache), filtered tests; `cargo build` only for a binary you need. Never edit `Cargo.lock` or Cargo/rustc config without asking.
- Files over ~800 lines: serena `get_symbols_overview` / `find_symbol`, not a whole-file read.
- After editing Rust, by role:
  - Default: `scripts/check.sh` green before reporting done.
  - Hub session started by another session: `cargo fmt`, `scripts/lint-ratchet.sh -p <crate>`, targeted tests; the lead runs `check.sh` and one review per milestone before landing.
  - Flywheel worker run (prompt asks for a `<!-- LOOP_STATUS -->` envelope): same scoped checks plus the task's graders; never `check.sh`.

## Rules

No emojis anywhere. Checks below name their fix; `scripts/guard-test.sh` verifies the pointers.

| Rule | Enforced by |
|---|---|
| No comments but `// SAFETY:`, shebangs, clap `///` help | `scripts/comments.sh` |
| Core `task.rs`, `lifecycle.rs`, `envelope.rs` pure; I/O in `loaders.rs` | `crates/flywheel-core/tests/it/module_purity.rs:assert_pure` |
| Hub doc prose: per-page budgets, links resolve, no stale routes/events (tables render from code: add a flag or route, edit no doc) | `crates/flywheel-hub/src/docs_drift.rs` |
| Never edit or commit in the control checkout | `scripts/guard.sh:control checkout`, `scripts/hooks/pre-commit` |
| No `CARGO_TARGET_DIR`, `-j`/`--jobs` | `scripts/guard.sh:ctd_msg`, `scripts/guard.sh:jobs_msg` |
| `scripts/check.sh` bare, never piped or `; echo` | `scripts/guard.sh:pipe_msg`, `scripts/guard.sh:echo_msg` |
| Ask before `cargo add/remove/update/clean`, `--release` | `scripts/guard.sh:found_ask` |
| Conventional Commits; no AI co-author trailer | `scripts/hooks/commit-msg`, `scripts/commits.sh` |
| New feedback memory only from a repeated correction or operator instruction | `scripts/guard.sh:memory_msg` |
| Workspace crate edges only from the allow-list | `scripts/layers.sh:ALLOWED` |
| Licenses, advisories, sources pass cargo-deny | `deny.toml:allow` |
| Ratchet lints never exceed `scripts/lint-baseline.txt`; deny lints never fire | `scripts/lint-ratchet.sh:baseline` |
