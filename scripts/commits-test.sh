#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HOOKS="$ROOT/scripts/hooks"
FIXTURES="$HOOKS/fixtures"
unset FLYWHEEL_HUB_SESSION CLAUDECODE GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t.invalid
export GIT_CONFIG_NOSYSTEM=1 HOME
HOME=$(mktemp -d)
work=$(mktemp -d)
trap 'rm -rf "$work" "$HOME"' EXIT

failures=0
pass() { echo "ok   $1"; }
fail() { echo "FAIL $1"; failures=$((failures + 1)); }
expect() {
  local want=$1 name=$2
  shift 2
  if "$@" >"$work/out" 2>&1; then got=0; else got=1; fi
  if [[ "$want" == ok && $got == 0 ]] || [[ "$want" == refused && $got == 1 ]]; then
    pass "$name ($want)"
  else
    fail "$name: wanted $want"
    sed 's/^/     /' "$work/out"
  fi
}

for f in "$FIXTURES"/pass/*.txt; do
  expect ok "commit-msg fixture pass/$(basename "$f")" "$HOOKS/commit-msg" "$f"
done
for f in "$FIXTURES"/fail/*.txt; do
  expect refused "commit-msg fixture fail/$(basename "$f")" "$HOOKS/commit-msg" "$f"
done

if "$HOOKS/commit-msg" "$FIXTURES/fail/real-784c0a40-ai-trailer.txt" 2>"$work/err"; then :; fi
if grep -q 'delete this Co-Authored-By line' "$work/err"; then pass "trailer refusal names the fix"; else fail "trailer refusal names the fix"; fi
if "$HOOKS/commit-msg" "$FIXTURES/fail/not-conventional.txt" 2>"$work/err"; then :; fi
if grep -q '<type>(<scope>)?: <subject>' "$work/err"; then pass "subject refusal names the format"; else fail "subject refusal names the format"; fi

repo="$work/flywheel"
git init -q -b main "$repo"
cd "$repo"
git config core.hooksPath "$HOOKS"
git config commit.gpgsign false
change() { echo "$RANDOM $1" >>"$1"; git add "$1"; }

change a; expect ok "real commit, conventional" git commit -q -m "feat: seed"
change a; expect refused "real commit, not conventional" git commit -q -m "Update a"
expect refused "real commit, AI trailer" git commit -q -m "fix: a" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git reset -q --hard

git checkout -q -b side; change b; git commit -q -m "feat: side"
git checkout -q main; change a; git commit -q -m "fix: main moves"
expect ok "git merge --no-ff default message" git merge -q --no-ff --no-edit side
git reset -q --hard HEAD^
expect ok "flywheel merge-fallback message" git merge -q --no-ff -m "flywheel: merge-fallback land of side onto main" side
git reset -q --hard HEAD^
expect ok "custom merge subject" git merge -q --no-ff -m "merge: integrate side (feat/side)" side
git reset -q --hard HEAD^
expect refused "merge with AI trailer" git merge -q --no-ff -m "Merge branch 'side'" -m "Co-Authored-By: Claude <noreply@anthropic.com>" side
git reset -q --hard

git checkout -q -b clash; echo clash-side >c; git add c; git commit -q -m "feat: clash side"
git checkout -q main; echo clash-main >c; git add c; git commit -q -m "feat: clash main"
git merge -q clash >/dev/null 2>&1 || true
echo resolved >c; git add c
expect ok "conflicted merge, commit --no-edit (submitter agent_resolve)" git commit -q --no-edit

change a; git commit -q -m "feat: to revert"
expect ok "git revert default message" git revert --no-edit HEAD
change a; git commit -q -m "feat: target"
change a; expect ok "git commit --fixup" git commit -q --fixup HEAD

change a
expect ok "pre-commit, main checkout, no agent env" git commit -q -m "chore: operator commit"
change a
expect refused "pre-commit, main checkout, CLAUDECODE=1" env CLAUDECODE=1 git commit -q -m "chore: agent commit"
expect refused "pre-commit, main checkout, FLYWHEEL_HUB_SESSION set" env FLYWHEEL_HUB_SESSION=s1 git commit -q -m "chore: agent commit"
if env CLAUDECODE=1 git commit -q -m "chore: agent commit" 2>"$work/err"; then :; fi
if grep -q 'git worktree add -b <branch> ../flywheel.worktrees/<task>' "$work/err"; then pass "pre-commit refusal names the worktree command"; else fail "pre-commit refusal names the worktree command"; fi
git reset -q --hard

mkdir -p "$work/bin"
printf '#!/bin/bash\ngit "$@"\n' >"$work/bin/fw"
chmod +x "$work/bin/fw"
change a
expect ok "pre-commit, main checkout, agent env, flywheel's own commit" env CLAUDECODE=1 "$work/bin/fw" commit -q -m "chore: archive completed phase 01-scope"

git worktree add -q -b task "$work/flywheel.worktrees/task"
cd "$work/flywheel.worktrees/task"
change d
expect ok "pre-commit, linked worktree, CLAUDECODE=1" env CLAUDECODE=1 FLYWHEEL_HUB_SESSION=s1 git commit -q -m "feat: worktree commit"
cd "$repo"

base=$(git rev-parse HEAD)
git checkout -q -b lint
change e; git commit -q -m "feat: clean"
change e; git commit -q --no-verify -m "fix: bad" -m "Co-Authored-By: Claude <noreply@anthropic.com>"
bad=$(git rev-parse --short=8 HEAD)
change e; git commit -q --no-verify -m "Tweak things"
bad2=$(git rev-parse --short=8 HEAD)
expect refused "commits.sh on a range with violations" "$ROOT/scripts/commits.sh" --range "$base..lint"
if grep -q "^$bad AI co-author" "$work/out" && grep -q "^$bad2 subject is not" "$work/out"; then
  pass "commits.sh names each refused commit"
else
  fail "commits.sh names each refused commit"
  sed 's/^/     /' "$work/out"
fi
expect ok "commits.sh on a clean range" "$ROOT/scripts/commits.sh" --range "$base..lint~2"
expect refused "commits.sh default range lints the branch's own commits" "$ROOT/scripts/commits.sh"
git checkout -q main
expect ok "commits.sh default range on main with no origin" "$ROOT/scripts/commits.sh"
git update-ref refs/remotes/origin/main "$base"
change f; git commit -q --no-verify -m "fix: unpushed" -m "Co-Authored-By: Claude <noreply@anthropic.com>"
git checkout -q -b fresh
change f; git commit -q -m "feat: new on the branch"
expect ok "commits.sh default range skips main's unpushed commits" "$ROOT/scripts/commits.sh"
git checkout -q main
expect refused "commits.sh default range on main lints its unpushed commits" "$ROOT/scripts/commits.sh"

if ((failures)); then
  echo "commits-test: $failures failed"
  exit 1
fi
echo "commits-test: all passed"
