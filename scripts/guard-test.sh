#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
guard="$REPO_ROOT/scripts/guard.sh"
fixtures="$REPO_ROOT/scripts/guard/fixtures"
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR

base="${FLYWHEEL_SCRATCH:-${TMPDIR:-/tmp}}"
mkdir -p "$base"
T=$(mktemp -d "$base/guard-test.XXXXXX")
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/home"
main="$T/home/code/flywheel"
mkdir -p "$main"
git -C "$main" init -q -b main
printf '/tmp/\n/target/\n' >"$main/.gitignore"
git -C "$main" add .gitignore
git -C "$main" -c user.name=guard-test -c user.email=guard-test@localhost commit -q -m "chore: init"

export GUARD_T="$T"
rewrite='def home: sub("^/home/[^/]+/"; env.GUARD_T + "/home/");
  .input.cwd |= (if . then home else . end)
  | .input.tool_input.file_path |= (if . then home else . end)
  | .input.tool_input.notebook_path |= (if . then home else . end)'

for f in "$fixtures"/*.json; do
  p=$(jq -r "$rewrite | .input.tool_input.file_path // .input.tool_input.notebook_path // empty" "$f")
  if [[ "$p" =~ ^$T/home/code/flywheel\.worktrees/([^/]+)/ ]]; then
    wt="$T/home/code/flywheel.worktrees/${BASH_REMATCH[1]}"
    [[ -d "$wt" ]] || git -C "$main" worktree add -q -b "wt-${BASH_REMATCH[1]}" "$wt"
  fi
done

fail=0 n=0
check() {
  local name=$1 expect=$2 out=${3:-"{}"} got reason
  got=$(jq -r '.hookSpecificOutput.permissionDecision // "allow"' <<<"$out")
  reason=$(jq -r '.hookSpecificOutput.permissionDecisionReason // ""' <<<"$out")
  n=$((n + 1))
  if [[ "$got" != "$expect" ]]; then
    echo "FAIL $name: expected $expect, got $got ${reason:+($reason)}"
    fail=1
  elif [[ "$expect" != allow && -z "$reason" ]]; then
    echo "FAIL $name: $expect without a reason"
    fail=1
  else
    echo "ok   $name: $got${reason:+ - ${reason:0:90}}"
  fi
}

for f in "$fixtures"/*.json; do
  name=$(basename "$f" .json)
  expect=$(jq -r .expect "$f")
  if [[ "$(jq -r '.exists // false' "$f")" == true ]]; then
    p=$(jq -r "$rewrite | .input.tool_input.file_path" "$f")
    mkdir -p "$(dirname -- "$p")"
    : >"$p"
  fi
  out=$(jq -c "$rewrite | .input" "$f" | (cd "$T" && "$guard"))
  check "$name" "$expect" "$out"
  if [[ "$(jq -r '.exists // false' "$f")" == true ]]; then rm -f -- "$p"; fi
done

empty="$T/empty-path"
mkdir -p "$empty"
out=$(printf '{}' | PATH="$empty" "$BASH" "$guard")
check no-jq deny "$out"
grep -q 'install jq' <<<"$out" || { echo "FAIL no-jq: reason does not say install jq"; fail=1; }

rules_table=$(awk '/^## Rules$/ { on = 1; next } on && /^## / { exit } on && /^\|/' "$REPO_ROOT/AGENTS.md" | tail -n +3)
pointers=0 broken=0
while IFS= read -r row; do
  cell=$(awk -F'|' '{ print $3 }' <<<"$row")
  while IFS= read -r ptr; do
    [[ -n "$ptr" ]] || continue
    pointers=$((pointers + 1))
    path=${ptr%%:*}
    sym=""
    [[ "$ptr" == *:* ]] && sym=${ptr#*:}
    if [[ ! -f "$REPO_ROOT/$path" ]]; then
      echo "FAIL rule table: AGENTS.md points at $ptr but $path does not exist; fix the Rules table row or restore the file"
      broken=1
    elif [[ -n "$sym" ]] && ! grep -qF -- "$sym" "$REPO_ROOT/$path"; then
      echo "FAIL rule table: AGENTS.md points at $ptr but $path has no '$sym'; fix the Rules table row"
      broken=1
    fi
  done < <(grep -o '`[^`]*`' <<<"$cell" | tr -d '`')
done <<<"$rules_table"
n=$((n + 1))
if [[ "$pointers" == 0 ]]; then
  echo "FAIL rule table: no pointers found under '## Rules' in AGENTS.md"
  fail=1
elif [[ "$broken" == 1 ]]; then
  fail=1
else
  echo "ok   rule table: $pointers pointers in AGENTS.md exist"
fi

echo "$n cases, $([[ $fail == 0 ]] && echo all passed || echo FAILURES)"
exit "$fail"
