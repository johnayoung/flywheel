# Contributing to Flywheel

Flywheel is pre-release. Public APIs and on-disk layouts may shift between
commits; coordinate on the [project tracker](https://github.com/johnayoung/flywheel/issues)
before starting non-trivial work.

For project context and scope, read [docs/vision.md](docs/vision.md) before
opening a pull request. Feature work follows the spec-driven pipeline in
[docs/workflow.md](docs/workflow.md), installable into any repo as the
`/fw-*` skills via `flywheel init --skills`.

## Dev setup

Stable Rust (`rust-version` 1.91, edition 2024) via [rustup](https://rustup.rs/).

```bash
git clone https://github.com/johnayoung/flywheel
cd flywheel
cargo build                          # all eight crates under crates/
cargo install --path crates/flywheel # optional: put flywheel + fw on PATH
scripts/bootstrap.sh                 # pinned gate tools (cargo-nextest, cargo-deny, sccache); checks jq
```

## Running tests

Unit tests live in-module (`#[cfg(test)]`); integration tests in
`crates/<name>/tests/`, mostly as modules of one `tests/it/main.rs` binary per
crate (add a `mod` there rather than a new top-level file). Docker-backed tests (Postgres, container backend) skip
themselves when no Docker daemon is reachable.

```bash
cargo test -p flywheel-core --test it module_purity   # one integration-test module (iterating)
cargo test -p flywheel-core harness                # one crate, one name filter (iterating)
cargo test -p flywheel-core -- --nocapture         # show test output (iterating)
```

## The gate

`scripts/check.sh` gates every change on rustfmt, clippy (`-D warnings`), and the tests of the crates changed since `origin/main` plus their dependents (`CHECK_FULL=1` runs every test; do that before a release); there is no hosted CI.
Run all three before opening a PR:

```bash
scripts/check.sh
```

Each gate runs through `scripts/run_silent.sh`, a context-efficient
backpressure wrapper: a clean tree prints one `ok` line per gate; the first
failing gate dumps only its own output and stops. Set `RUN_SILENT_VERBOSE=1`
to stream output live. Treat clippy warnings as build failures.

The gate also runs `scripts/layers.sh` (allowed workspace crate edges), `cargo deny` (`deny.toml`), and `scripts/lint-ratchet.sh`: one workspace clippy pass (`-D warnings` semantics) where the lints in `scripts/lint-baseline.txt` (`<crate> <lint> <count>`) may not exceed their per-crate counts. `-p <crate>` (repeatable) runs the identical clippy pass, so it shares the gate's cache; it still fails on a rise in any crate, and `--update -p <crate>` rewrites only those crates' lines. Lower the baseline with `scripts/lint-ratchet.sh --update [-p <crate>]` when counts drop; moving code between crates is the one case that may move counts from one crate's line to another's.

## Commit style

Commits use Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`,
`refactor:`, `test:`) -- match the existing `git log` history. Keep
subjects under 72 characters and write the body in the imperative mood.
