#!/usr/bin/env bash
# test-comment-limits.sh -- limits of the comment counter/gate: speed, coverage, no silent pass.
#
# 1. `comments.sh --check --base HEAD` finishes in under 10 s and reads exactly the
#    in-scope file set (git ls-files by extension minus web/vendor/ and the counter
#    fixtures), skipping none, with the same largest file as wc -l reports.
# 2. In a throwaway worktree, an unterminated /* in a .rs file, and an unterminated
#    string in a .js file, each make the gate fail naming that file.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
COMMENTS="$REPO_ROOT/scripts/comments.sh"

fail() { echo "FAIL: $*" >&2; exit 1; }

"$COMMENTS" --self-test >/dev/null 2>&1 || fail "--self-test does not pass"
rustfmt --edition 2024 --check "$REPO_ROOT/crates/flywheel/tools/comments/main.rs" >/dev/null 2>&1 || fail "crates/flywheel/tools/comments/main.rs is not rustfmt-clean"

in_scope_files() {
  git ls-files | grep -E '(\.(rs|js|mjs|css|sql|sh|toml|ya?ml|html)|(^|/)Dockerfile)$' |
    grep -v -e '^crates/flywheel-hub/web/vendor/' -e '^crates/flywheel/tools/comments/fixtures/' || true
}

expected_count=$(in_scope_files | wc -l)
expected_largest=$(in_scope_files | while IFS= read -r f; do [[ -f "$f" ]] && wc -l <"$f"; done | sort -n | tail -1)
[[ "$expected_count" -gt 0 ]] || fail "no in-scope files found"

start=$(date +%s.%N)
set +e
out=$("$COMMENTS" --check --base HEAD 2>&1)
status=$?
set -e
end=$(date +%s.%N)
elapsed=$(awk -v a="$start" -v b="$end" 'BEGIN { printf "%.2f", b - a }')

summary=$(grep -E '^files: ' <<<"$out" || true)
[[ -n "$summary" ]] || fail "gate printed no 'files:' summary (exit $status): $out"
got_count=$(sed -E 's/^files: ([0-9]+) .*/\1/' <<<"$summary")
got_largest=$(sed -E 's/.*\(([0-9]+) lines\).*/\1/' <<<"$summary")
grep -q 'skipped: 0$' <<<"$summary" || fail "gate skipped files: $summary"
grep -q 'cannot tokenize' <<<"$out" && fail "gate cannot tokenize a tracked file: $(grep 'cannot tokenize' <<<"$out")"
awk -v e="$elapsed" 'BEGIN { exit !(e < 10) }' || fail "gate took ${elapsed}s, limit 10s"
[[ "$got_count" -eq "$expected_count" ]] || fail "gate read $got_count files, git ls-files says $expected_count"
[[ "$got_largest" -eq "$expected_largest" ]] || fail "gate largest file $got_largest lines, wc -l says $expected_largest"
echo "ok   gate read $got_count files (largest $got_largest lines) in ${elapsed}s"

work=$(mktemp -d)
cleanup() {
  git -C "$REPO_ROOT" worktree remove --force "$work/wt" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
git worktree add --detach "$work/wt" HEAD >/dev/null 2>&1 || fail "cannot create throwaway worktree"

expect_named_failure() {
  local file=$1 what=$2 outp rc
  set +e
  outp=$(cd "$work/wt" && "$COMMENTS" --check 2>&1)
  rc=$?
  set -e
  [[ "$rc" -ne 0 ]] || fail "gate passed with $what in $file"
  grep -q "cannot tokenize" <<<"$outp" || fail "gate did not report a tokenize failure for $what: $outp"
  grep -qE "(^|[^[:alnum:]_/.-])$file:[0-9]+: cannot tokenize" <<<"$outp" || fail "gate did not name $file for $what: $outp"
  echo "ok   unterminated $what in $file fails the gate and names it"
}

rs_file=crates/flywheel-core/src/lifecycle.rs
printf '\n/* never closed\n' >>"$work/wt/$rs_file"
expect_named_failure "$rs_file" "block comment"
git -C "$work/wt" checkout -q -- "$rs_file"

js_file=crates/flywheel-hub/web/app-base.js
printf '\nconst broken = "never closed;\n' >>"$work/wt/$js_file"
expect_named_failure "$js_file" "string"
