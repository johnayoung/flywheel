#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

fail() { echo "FAIL: $*" >&2; exit 1; }

line=$(grep -n 'scripts/comments.sh' scripts/check.sh | head -1 | cut -d: -f1 || true)
[[ -n "$line" ]] || fail "scripts/check.sh does not call the comment gate"
grep -q '"comment gate"' scripts/check.sh || fail "scripts/check.sh does not label the step 'comment gate'"
start=$(grep -n '^scope_tests()' scripts/check.sh | cut -d: -f1)
end=$(awk -v s="$start" 'NR > s && /^}/ { print NR; exit }' scripts/check.sh)
if [[ "$line" -ge "$start" && "$line" -le "$end" ]]; then
  fail "check.sh calls the gate inside scope_tests (line $line)"
fi
run_tests_start=$(grep -n '^run_tests()' scripts/check.sh | cut -d: -f1)
run_tests_end=$(awk -v s="$run_tests_start" 'NR > s && /^}/ { print NR; exit }' scripts/check.sh)
if [[ "$line" -ge "$run_tests_start" && "$line" -le "$run_tests_end" ]]; then
  fail "check.sh calls the gate inside run_tests (line $line)"
fi
echo "ok   check.sh calls the gate outside test scoping (line $line)"

work=$(mktemp -d)
cleanup() {
  git -C "$REPO_ROOT" worktree remove --force "$work/wt" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
git worktree add --detach "$work/wt" HEAD >/dev/null 2>&1 || fail "cannot create throwaway worktree"
wt="$work/wt"

gate() { (cd "$wt" && scripts/run_silent.sh "comment gate" scripts/comments.sh --check 2>&1); }

reset() { git -C "$wt" checkout -q -- . ; }

gate >/dev/null || fail "gate fails on an unmodified tree"
echo "ok   gate passes on a clean tree"

expect_fail() {
  local file=$1 text=$2 what=$3 out rc
  printf '%s\n' "$text" >>"$wt/$file"
  local n
  n=$(wc -l <"$wt/$file")
  set +e
  out=$(gate)
  rc=$?
  set -e
  [[ "$rc" -ne 0 ]] || fail "gate passed with $what in $file"
  grep -q "FAIL comment gate" <<<"$out" || fail "gate step did not report FAIL for $what: $out"
  grep -q "$file:$n:" <<<"$out" || fail "gate did not print $file:$n for $what: $out"
  grep -q "fix: .*scripts/comments.sh --strip" <<<"$out" || fail "gate did not name the fix for $what: $out"
  echo "ok   $what in $file fails the gate at $file:$n"
  reset
}

expect_fail crates/flywheel-core/src/lifecycle.rs '// note' "// note"
expect_fail crates/flywheel-hub/web/app-base.js '/* x */' "block comment"
expect_fail crates/flywheel-eval/schema/eval-schema.sql '-- x' "-- comment"

expect_pass() {
  local file=$1 text=$2 what=$3 out rc
  printf '%s\n' "$text" >>"$wt/$file"
  set +e
  out=$(gate)
  rc=$?
  set -e
  [[ "$rc" -eq 0 ]] || fail "gate failed on $what in $file: $out"
  echo "ok   $what in $file passes the gate"
  reset
}

expect_pass crates/flywheel-core/src/lifecycle.rs $'// SAFETY: test\nfn gate_probe() { unsafe { std::hint::unreachable_unchecked() } }' "SAFETY note above unsafe block"

clap_file=$(git -C "$wt" grep -l 'derive(.*Args' -- 'crates/flywheel-hub/src/*.rs' | sed -n 1p)
[[ -n "$clap_file" ]] || fail "no clap Args file found in flywheel-hub"
expect_pass "$clap_file" $'#[derive(clap::Args)]\nstruct GateProbeArgs {\n    /// help text\n    #[arg(long)]\n    probe: bool,\n}' "/// on a clap Args field"

scratch=$(mktemp -d)
cp scripts/check.sh scripts/run_silent.sh "$scratch/"
mkdir -p "$scratch/scripts"
mv "$scratch/check.sh" "$scratch/run_silent.sh" "$scratch/scripts/"
set +e
out=$(cd "$scratch" && GIT_CEILING_DIRECTORIES="$(dirname "$scratch")" CHECK_GATE_ONLY=1 bash -c '
  source <(sed -n "/^if git rev-parse --is-inside-work-tree/,/^fi$/p" scripts/check.sh)' 2>&1)
rc=$?
set -e
rm -rf "$scratch"
[[ "$rc" -eq 0 ]] || fail "gate step failed outside a git work tree: $out"
grep -q 'comment gate.*: skipped (not a git work tree)' <<<"$out" || fail "gate step did not print the skip line outside a git work tree: $out"
echo "ok   gate step skips outside a git work tree"
