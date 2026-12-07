#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

fail() { echo "FAIL: $*" >&2; exit 1; }

if [[ -z "${PLAYWRIGHT:-}" ]]; then
  if (cd "$REPO_ROOT" && node -e 'require.resolve("playwright")' >/dev/null 2>&1); then
    :
  else
    pw=$(ls -d "$HOME"/.npm/_npx/*/node_modules/playwright 2>/dev/null | while IFS= read -r d; do
      printf '%s %s\n' "$(stat -c %Y "$d")" "$d"
    done | sort -n | tail -1 | cut -d' ' -f2- || true)
    [[ -n "$pw" ]] || fail "playwright not found: set \$PLAYWRIGHT, install it for node, or run npx playwright once (looked in ~/.npm/_npx/*/node_modules/playwright)"
    export PLAYWRIGHT="$pw"
  fi
fi

if [[ -z "${CHROMIUM:-}" ]]; then
  ch=$(ls -d "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux64/chrome 2>/dev/null | sort -t- -k2 -n | tail -1 || true)
  [[ -n "$ch" && -x "$ch" ]] || fail "chromium not found: set \$CHROMIUM or install it (looked in ~/.cache/ms-playwright/chromium-*/chrome-linux64/chrome)"
  export CHROMIUM="$ch"
fi

build_and_run() {
  local tree=$1 out rc
  (cd "$tree" && cargo build -p flywheel --bin fw >&2) || fail "cargo build failed in $tree"
  set +e
  out=$(cd "$tree" && FW="${CARGO_TARGET_DIR:-$tree/target}/debug/fw" node crates/flywheel-hub/e2e/layout.mjs 2>&1)
  rc=$?
  set -e
  printf '%s\n' "$out" >"$LOG"
  return $rc
}

work=$(mktemp -d)
LOG="$work/layout.log"
cleanup() {
  git -C "$REPO_ROOT" worktree remove --force "$work/wt" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

if ! build_and_run "$REPO_ROOT"; then
  grep -E "^FAIL|check\(s\) failed" "$LOG" >&2 || tail -40 "$LOG" >&2
  fail "layout.mjs failed on the current tree"
fi
if grep -qE 'console error|uncaught page error' "$LOG"; then
  fail "layout.mjs reported console or page errors"
fi
echo "ok   layout.mjs passes with no console errors"

git worktree add --detach "$work/wt" HEAD >/dev/null 2>&1 || fail "cannot create throwaway worktree"
cp "$REPO_ROOT/crates/flywheel-hub/e2e/layout.mjs" "$work/wt/crates/flywheel-hub/e2e/layout.mjs"
target=$work/wt/crates/flywheel-hub/web/app-base.js
{ echo "console.error('probe');"; cat "$target"; } >"$target.new"
mv "$target.new" "$target"

if build_and_run "$work/wt"; then
  fail "layout.mjs passed despite console.error('probe')"
fi
grep -q 'probe' "$LOG" || { tail -40 "$LOG" >&2; fail "layout.mjs failed but its output does not name the probe"; }
echo "ok   layout.mjs fails naming the probe error"
