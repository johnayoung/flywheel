#!/usr/bin/env bash
# help-diff.sh BASE -- prove `fw` help output is byte-identical at BASE and now.
#
# Builds fw at BASE in a throwaway worktree with the help-dump test cherry-picked
# onto it, dumps -h/--help of every verb (and every clap subcommand) there and in
# this tree, then diffs the two dumps. Exits nonzero on any difference, on a
# missing verb entry, on no nested subcommand under hub/eval/harness, or on a
# `steer` entry.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

base=${1:?usage: scripts/help-diff.sh BASE_REV}
test_file=crates/flywheel/tests/it/help_dump.rs

fail() { echo "FAIL: $*" >&2; exit 1; }

git rev-parse --verify "$base^{commit}" >/dev/null 2>&1 || fail "unknown revision $base"
dump_commit=$(git log --format=%H --diff-filter=A -1 -- "$test_file")
[[ -n "$dump_commit" ]] || fail "no commit adds $test_file"

work=$(mktemp -d)
cleanup() {
  git -C "$REPO_ROOT" worktree remove --force "$work/base" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

git worktree add --detach "$work/base" "$base" >/dev/null 2>&1 || fail "cannot create worktree at $base"
if ! git -C "$work/base" cat-file -e "HEAD:$test_file" 2>/dev/null; then
  git -C "$work/base" -c user.name=help-diff -c user.email=help-diff@localhost cherry-pick "$dump_commit" >/dev/null 2>&1 ||
    fail "cannot cherry-pick the help-dump commit $dump_commit onto $base"
fi

dump() {
  local tree=$1 out=$2
  mkdir -p "$out"
  (cd "$tree" && FLYWHEEL_HELP_DUMP_DIR="$out" scripts/run_silent.sh "help dump in $tree" \
    cargo test -p flywheel --test it help_dump) || fail "help-dump test failed in $tree"
}

dump "$work/base" "$work/before"
dump "$REPO_ROOT" "$work/after"

verbs="init worker autopilot autopilot-supervised triage status live history show say interrupt approve reject archive recover resolve pauses reland land recheck-blocked validate audit purge docs hub exec project spec config trust db eval harness self-update workflow next orchestrate"
for side in before after; do
  d="$work/$side"
  for v in $verbs; do
    for f in -h --help; do
      [[ -f "$d/fw__${v}__${f}.txt" ]] || fail "$side: missing dump for 'fw $v $f'"
    done
  done
  for f in -h --help; do
    [[ -f "$d/fw__${f}.txt" ]] || fail "$side: missing dump for 'fw $f'"
    [[ -f "$d/fw__--json__${f}.txt" ]] || fail "$side: missing dump for 'fw --json $f'"
  done
  for v in hub eval harness; do
    compgen -G "$d/fw__${v}__*__*.txt" >/dev/null || fail "$side: no nested subcommand dumped under $v"
  done
  compgen -G "$d/fw__steer*" >/dev/null && fail "$side: a steer entry exists"
done

count=$(ls "$work/after" | wc -l)
if diff -r "$work/before" "$work/after" >"$work/diff.txt"; then
  echo "ok   help output identical at $base and now ($count dumps)"
else
  head -80 "$work/diff.txt" >&2
  fail "help output differs between $base and now"
fi
