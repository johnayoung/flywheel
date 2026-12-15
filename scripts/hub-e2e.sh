#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

skip() {
  if [[ "${HUB_E2E:-}" == 1 ]]; then
    echo "  FAIL hub browser checks: $* (HUB_E2E=1 requires them)" >&2
    exit 1
  fi
  echo "  ..   hub browser checks: skipped, $* (HUB_E2E=1 makes this a failure)"
  exit 0
}

command -v node >/dev/null 2>&1 || skip "node not on PATH"

if [[ -z "${PLAYWRIGHT:-}" ]] && ! node -e 'require.resolve("playwright")' >/dev/null 2>&1; then
  PLAYWRIGHT=$(ls -d "$HOME"/.npm/_npx/*/node_modules/playwright 2>/dev/null | while IFS= read -r d; do
    printf '%s %s\n' "$(stat -c %Y "$d")" "$d"
  done | sort -n | tail -1 | cut -d' ' -f2- || true)
  [[ -n "$PLAYWRIGHT" ]] || skip "playwright not found (set \$PLAYWRIGHT or run npx playwright once)"
  export PLAYWRIGHT
fi

if [[ -z "${CHROMIUM:-}" ]]; then
  CHROMIUM=$(ls -d "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux64/chrome 2>/dev/null | sort -V | tail -1 || true)
  [[ -n "$CHROMIUM" && -x "$CHROMIUM" ]] || skip "chromium not found (set \$CHROMIUM or run npx playwright install chromium)"
  export CHROMIUM
fi

if [[ -z "${FW:-}" ]]; then
  target=$(cargo metadata --format-version 1 --no-deps | grep -o '"target_directory":"[^"]*"' | cut -d'"' -f4)
  scripts/run_silent.sh "build fw for hub browser checks" cargo build -p flywheel --bin fw
  FW="$target/debug/fw"
fi
export FW

suites=("$@")
if ((${#suites[@]} == 0)); then
  for f in $(ls -S crates/flywheel-hub/e2e/*.mjs); do suites+=("$(basename "$f" .mjs)"); done
fi

for s in "${suites[@]}"; do
  [[ -f "crates/flywheel-hub/e2e/$s.mjs" ]] || { echo "  FAIL hub browser: no suite crates/flywheel-hub/e2e/$s.mjs" >&2; exit 1; }
done

work=$(mktemp -d)
failed=0
trap '((failed)) || rm -rf "$work"' EXIT
jobs_max="${HUB_E2E_JOBS:-4}"

run_batch() {
  local tag=$1 s
  shift
  for s in "$@"; do
    while (($(jobs -rp | wc -l) >= jobs_max)); do wait -n || true; done
    (
      rc=0
      mkdir -p "$work/$s.$tag"
      TMPDIR="$work/$s.$tag" node "crates/flywheel-hub/e2e/$s.mjs" "$work/$s.$tag/shots" >"$work/$s.$tag.log" 2>&1 || rc=$?
      echo "$rc" >"$work/$s.$tag.rc"
    ) &
  done
  wait
}

passed() { [[ "$(cat "$work/$1.$2.rc" 2>/dev/null)" == 0 ]]; }

failure_lines() {
  local log=$1
  if grep -qE '^FAIL|check\(s\) failed|console error|page error' "$log"; then
    grep -E '^FAIL|check\(s\) failed|console error|page error' "$log"
  else
    tail -40 "$log"
  fi
}

first_failure() {
  local log=$1
  grep -m1 -E '^FAIL|console error|page error' "$log" || tail -5 "$log" | grep -m1 -E '[^[:space:]]' || echo "exited without output"
}

slow_lines() {
  grep -E '^SLOW ' "$1" | sed "s/^SLOW /  ..   hub browser: $2 timing over budget on a busy machine, not failed: /" || true
}

run_batch first "${suites[@]}"
rerun=()
for s in "${suites[@]}"; do
  passed "$s" first || rerun+=("$s")
done
if ((${#rerun[@]})) && [[ "${HUB_E2E_RERUN:-1}" != 0 ]]; then
  run_batch rerun "${rerun[@]}"
fi

for s in "${suites[@]}"; do
  if passed "$s" first; then
    echo "  ok   hub browser: $s"
    slow_lines "$work/$s.first.log" "$s"
  elif passed "$s" rerun; then
    echo "  FLAKY hub browser: $s (passed on rerun; first run: $(first_failure "$work/$s.first.log"); full log $work/$s.first.log)"
    slow_lines "$work/$s.rerun.log" "$s"
  else
    failed=1
    log="$work/$s.first.log"
    [[ -f "$work/$s.rerun.rc" ]] && log="$work/$s.rerun.log"
    echo "  FAIL hub browser: $s (node crates/flywheel-hub/e2e/$s.mjs; full log $log)"
    failure_lines "$log"
    if [[ -f "$work/$s.rerun.rc" ]]; then
      echo "       it failed on its automatic rerun too; first run: $(first_failure "$work/$s.first.log")"
    fi
  fi
done
exit "$failed"
