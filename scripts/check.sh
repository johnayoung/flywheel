#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

scope_tests() {
  test_filter="" scope_note="all tests" hub_web=1
  if [[ "${CHECK_FULL:-0}" == 1 ]]; then scope_note="all tests (CHECK_FULL=1)"; return; fi
  local base changed f c self_update=0 crates=()
  if ! base=$(git merge-base HEAD origin/main 2>/dev/null); then
    scope_note="all tests (no origin/main to diff against)"; return
  fi
  changed=$({ git diff --name-only "$base"; git ls-files --others --exclude-standard; } | sort -u)
  if [[ -z "$changed" ]]; then scope_note="all tests (no changes since origin/main)"; return; fi
  hub_web=0
  if grep -qE '^(crates/flywheel-hub/|scripts/hub-e2e\.sh$)' <<<"$changed"; then hub_web=1; fi
  while IFS= read -r f; do
    case "$f" in
      crates/flywheel/src/self_update/* | crates/flywheel/tests/it/self_update* | crates/flywheel/tests/support/*)
        self_update=1 ;;&
      crates/*/*) c=${f#crates/}; c=${c%%/*} ;;
      docs/*) c=flywheel-hub ;;
      *.md | LICENSE | .github/* | .claude/* | .gitignore | .gitattributes | .mcp.json | examples/*) continue ;;
      *) scope_note="all tests ($f changed)" hub_web=1; return ;;
    esac
    if [[ ! -f "crates/$c/Cargo.toml" ]]; then scope_note="all tests ($f changed)" hub_web=1; return; fi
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

skip_summary() {
  local n
  n=$(sort -u "$FLYWHEEL_TEST_SKIP_LOG" 2>/dev/null | grep -c '^docker-unavailable ' || true)
  rm -f "$FLYWHEEL_TEST_SKIP_LOG"
  if ((n)); then echo "  ..   skipped $n tests: Docker unavailable"; fi
}

run_tests() {
  unset RUST_TEST_THREADS NEXTEST_TEST_THREADS
  FLYWHEEL_TEST_SKIP_LOG=$(mktemp)
  export FLYWHEEL_TEST_SKIP_LOG
  trap skip_summary EXIT
  if cargo nextest --version >/dev/null 2>&1; then
    scope_tests
    echo "  ..   tests: $scope_note (CHECK_FULL=1 runs all)"
    if [[ "$test_filter" == none ]]; then return; fi
    local filter_args=()
    if [[ -n "$test_filter" ]]; then filter_args=(-E "$test_filter"); fi
    scripts/run_silent.sh "cargo test" cargo nextest run --workspace --locked --no-fail-fast --no-tests=pass \
      "${filter_args[@]}"
    scripts/run_silent.sh "doctests"   cargo test --workspace --locked --doc
  else
    hub_web=1
    scripts/run_silent.sh "cargo test" cargo test --workspace --locked --no-fail-fast
  fi
  if [[ "${HUB_E2E:-}" == 0 ]]; then
    echo "  ..   hub browser checks: skipped (HUB_E2E=0)"
  elif ((hub_web)) || [[ "${HUB_E2E:-}" == 1 ]]; then
    scripts/hub-e2e.sh
  else
    echo "  ..   hub browser checks: skipped (crates/flywheel-hub unchanged; HUB_E2E=1 runs them)"
  fi
}

if [[ "${FLYWHEEL_CHECK_PHASE:-}" == tests ]]; then
  run_tests
  exit
fi

if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  scripts/run_silent.sh "comment gate" scripts/comments.sh --check
  if [[ "$(git config --get core.hooksPath || true)" != scripts/hooks ]]; then
    echo "  FAIL commit hooks: core.hooksPath is not scripts/hooks; run: git config core.hooksPath scripts/hooks" >&2
    exit 1
  fi
  scripts/run_silent.sh "commit hooks self-test" scripts/commits-test.sh
  scripts/run_silent.sh "commit messages" scripts/commits.sh
  scripts/run_silent.sh "guard rules" scripts/guard-test.sh
else
  echo "  ..   comment gate, commit rules, guard rules: skipped (not a git work tree)"
fi
scripts/run_silent.sh "rustfmt"    cargo fmt --all --check
scripts/run_silent.sh "layering"   scripts/layers.sh
if cargo deny --version >/dev/null 2>&1; then
  deny_net=()
  if [[ -d "${CARGO_HOME:-$HOME/.cargo}/advisory-dbs" ]]; then deny_net=(--offline); fi
  scripts/run_silent.sh "cargo deny" cargo deny "${deny_net[@]}" --locked check
else
  echo "  ..   cargo deny: skipped (not installed; cargo install --locked cargo-deny)"
fi
scripts/lint-ratchet.sh
scripts/run_silent.sh "build tests" cargo test --workspace --locked --no-run
run_dir=/tmp
if [[ -n "${XDG_RUNTIME_DIR:-}" && -d "$XDG_RUNTIME_DIR" && -w "$XDG_RUNTIME_DIR" ]]; then
  run_dir=$XDG_RUNTIME_DIR
fi
lock="$run_dir/flywheel-check.lock"
wait_secs="${FLYWHEEL_CHECK_LOCK_WAIT:-14400}"

ancestors() {
  local p=$$ up
  while up=$(sed 's/.*) //' "/proc/$p/stat" 2>/dev/null | cut -d' ' -f2) \
    && [[ -n "$up" && "$up" != 0 ]]; do
    echo "$up"
    p=$up
  done
}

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
