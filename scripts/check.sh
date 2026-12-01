#!/usr/bin/env bash
# check.sh -- the gate, run locally and quietly. There is no hosted CI.
#
# Runs rustfmt -> clippy -> tests, each through the run_silent.sh
# backpressure wrapper. A clean tree prints three "ok" lines; the first failing
# gate dumps only its own output and stops. Run this before reporting a task
# done and before pushing to main.
#
# Usage:
#   scripts/check.sh               # tests scoped to what changed since origin/main
#   CHECK_FULL=1 scripts/check.sh  # every test (before a release)
#
# Scoped tests: the crates changed since origin/main (committed, staged,
# unstaged, untracked) and every crate that depends on them; docs/ counts as
# flywheel-hub (its docs-drift test, and flywheel embeds docs). The serial
# self-update tests (~4 min alone) run only when self-update code or the
# flywheel test support changed. Anything else that can change a build
# (Cargo.toml/lock, toolchain, .config, scripts) runs everything, as does a
# tree with no changes or no origin/main. Root docs and .github/.claude run
# no tests. fmt and clippy always cover the whole workspace.
#
# Set RUN_SILENT_VERBOSE=1 to stream each gate's output live. Docker-backed
# tests (Postgres, container backend) skip themselves when no daemon is
# reachable; run them on a machine with Docker before a release.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

# cargo-nextest runs test binaries in parallel (one process per test); it
# does not run doctests, so those get their own step. Without nextest the
# plain `cargo test` covers both.
#
# Agent sessions may cap test threads (RUST_TEST_THREADS / NEXTEST_TEST_THREADS)
# so parallel suites do not swamp the machine. This suite runs alone under the
# lock below, so it takes every core.
#
# scope_tests sets test_filter (a nextest filterset; empty = every test,
# "none" = no tests) and scope_note (what runs, for the log line).
scope_tests() {
  test_filter="" scope_note="all tests"
  if [[ "${CHECK_FULL:-0}" == 1 ]]; then scope_note="all tests (CHECK_FULL=1)"; return; fi
  local base changed f c self_update=0 crates=()
  if ! base=$(git merge-base HEAD origin/main 2>/dev/null); then
    scope_note="all tests (no origin/main to diff against)"; return
  fi
  changed=$({ git diff --name-only "$base"; git ls-files --others --exclude-standard; } | sort -u)
  if [[ -z "$changed" ]]; then scope_note="all tests (no changes since origin/main)"; return; fi
  while IFS= read -r f; do
    case "$f" in
      crates/flywheel/src/self_update/* | crates/flywheel/tests/it/self_update* | crates/flywheel/tests/support/*)
        self_update=1 ;;&
      crates/*/*) c=${f#crates/}; c=${c%%/*} ;;
      docs/*) c=flywheel-hub ;;
      *.md | LICENSE | .github/* | .claude/* | .gitignore | .gitattributes | .mcp.json | examples/*) continue ;;
      *) scope_note="all tests ($f changed)"; return ;;
    esac
    if [[ ! -f "crates/$c/Cargo.toml" ]]; then scope_note="all tests ($f changed)"; return; fi
    [[ " ${crates[*]} " == *" $c "* ]] || crates+=("$c")
  done <<<"$changed"
  if ((${#crates[@]} == 0)); then
    test_filter=none scope_note="no tests (no crate changed since origin/main)"; return
  fi
  for c in "${crates[@]}"; do test_filter+="${test_filter:+ | }rdeps(=$c)"; done
  test_filter="($test_filter)"
  scope_note="${crates[*]} and their dependents"
  if ((self_update)); then
    scope_note+=", self-update included"
  else
    test_filter+=" and not (package(flywheel) and kind(test) and test(/^self_update_/))"
    scope_note+=", self-update skipped"
  fi
}

run_tests() {
  unset RUST_TEST_THREADS NEXTEST_TEST_THREADS
  if cargo nextest --version >/dev/null 2>&1; then
    scope_tests
    echo "  ..   tests: $scope_note (CHECK_FULL=1 runs all)"
    if [[ "$test_filter" == none ]]; then return; fi
    local filter_args=()
    if [[ -n "$test_filter" ]]; then filter_args=(-E "$test_filter"); fi
    scripts/run_silent.sh "cargo test" cargo nextest run --workspace --no-fail-fast --no-tests=pass \
      "${filter_args[@]}"
    scripts/run_silent.sh "doctests"   cargo test --workspace --doc
  else
    scripts/run_silent.sh "cargo test" cargo test --workspace --no-fail-fast
  fi
}

# The tests alone, under the lease below (check.sh runs itself again).
if [[ "${FLYWHEEL_CHECK_PHASE:-}" == tests ]]; then
  run_tests
  exit
fi

scripts/run_silent.sh "rustfmt"    cargo fmt --all --check
scripts/run_silent.sh "clippy"     cargo clippy --workspace --all-targets -- -D warnings
# Compile the test binaries before taking the lock, so only running them
# is serialized.
scripts/run_silent.sh "build tests" cargo test --workspace --no-run
# One test suite at a time per machine: each run uses every core, and
# several at once (parallel agent worktrees) run 3-4x slower and trip the
# hub's timing-sensitive tests. Others wait here; build and clippy above
# stay parallel. With a running hub that has leases, the turn is the hub
# lease cpu:test-suite (fair, visible on the board, dropped if this run
# dies) and the file lock too, so runs with and without a hub take turns;
# else the file lock alone. FLYWHEEL_CHECK_LOCK=0 opts out.
#
# The wait is bounded (FLYWHEEL_CHECK_LOCK_WAIT seconds, default 4h) and
# names the holder. A run nested inside one holding the lock (a tool or a
# check.sh its tests start) fails at once instead of waiting on itself:
# the holder lists itself in FLYWHEEL_FLOCKS_HELD for what it runs.
# The runtime dir only when it is there (a boot with no login session
# leaves XDG_RUNTIME_DIR naming a dir nobody made); `fw eval` agrees.
run_dir=/tmp
if [[ -n "${XDG_RUNTIME_DIR:-}" && -d "$XDG_RUNTIME_DIR" && -w "$XDG_RUNTIME_DIR" ]]; then
  run_dir=$XDG_RUNTIME_DIR
fi
lock="$run_dir/flywheel-check.lock"
wait_secs="${FLYWHEEL_CHECK_LOCK_WAIT:-14400}"

# This shell's ancestors' pids, one per line.
ancestors() {
  local p=$$ up
  while up=$(sed 's/.*) //' "/proc/$p/stat" 2>/dev/null | cut -d' ' -f2) \
    && [[ -n "$up" && "$up" != 0 ]]; do
    echo "$up"
    p=$up
  done
}

# Who holds the lock: a live holder /proc/locks names, else the one its
# file names (a holder notes itself there).
holder() {
  local pid label ino
  ino=$(stat -c %i "$lock" 2>/dev/null || true)
  local taker=""
  for pid in $(awk -v ino=":$ino" '$2 == "FLOCK" && substr($6, length($6) - length(ino) + 1) == ino { print $5 }' /proc/locks 2>/dev/null); do
    if [[ -r "/proc/$pid/cmdline" ]]; then
      echo "pid $pid ($(tr '\0' ' ' <"/proc/$pid/cmdline" | cut -c1-160))"
      return
    fi
    taker=$pid
  done
  read -r pid label <"$lock" 2>/dev/null || true
  if [[ -n "${pid:-}" && -e "/proc/$pid" ]]; then
    echo "pid $pid (${label:-?})"
  elif [[ -n "${taker}" ]]; then
    echo "a process that inherited it from pid $taker, now exited (see: fuser -v $lock)"
  else
    echo "an unknown process (see: fuser -v $lock)"
  fi
}

if [[ "${FLYWHEEL_CHECK_LOCK:-1}" != 0 && -n "${FLYWHEEL_FLOCKS_HELD:-}" && -e "$lock" ]]; then
  ups=" $(ancestors | tr '\n' ' ') "
  while read -r pid path; do
    if [[ -n "${pid:-}" && "$ups" == *" $pid "* && "$path" -ef "$lock" ]]; then
      cmd=$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null | cut -c1-160)
      echo "  FAIL scripts/check.sh: the test-suite lock $lock is already held by your ancestor pid $pid ($cmd): this run is inside that hold, so waiting would wait on itself (set FLYWHEEL_CHECK_LOCK=0 for nested runs)" >&2
      exit 1
    fi
  done <<<"$FLYWHEEL_FLOCKS_HELD"
fi
if [[ "${FLYWHEEL_CHECK_LOCK:-1}" != 0 ]] && command -v fw >/dev/null 2>&1 \
  && fw hub lease --help >/dev/null 2>&1; then
  FLYWHEEL_CHECK_PHASE=tests exec fw hub lease run cpu:test-suite --ttl 45m --wait "$wait_secs" \
    --note "scripts/check.sh in $REPO_ROOT" --or-flock "$lock" -- "$REPO_ROOT/scripts/check.sh"
fi
if [[ "${FLYWHEEL_CHECK_LOCK:-1}" != 0 ]] && command -v flock >/dev/null 2>&1; then
  # Opened to append: a waiter must not wipe the holder's note.
  exec 9>>"$lock"
  if ! flock -n 9; then
    echo "  ..   waiting for another scripts/check.sh test run on this machine: $(holder)"
    if ! flock -w "$wait_secs" 9; then
      echo "  FAIL waited ${wait_secs}s for the test-suite lock $lock, held by $(holder)" >&2
      exit 1
    fi
  fi
  printf '%s %s\n' "$$" "scripts/check.sh in $REPO_ROOT" >"$lock"
  export FLYWHEEL_FLOCKS_HELD="${FLYWHEEL_FLOCKS_HELD:+$FLYWHEEL_FLOCKS_HELD$'\n'}$$ $lock"
fi
run_tests
