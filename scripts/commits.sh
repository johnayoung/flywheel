#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: scripts/commits.sh [--range <rev-range>]   (default: HEAD commits not on origin/main or main)" >&2
  exit 2
}

source "$(dirname "${BASH_SOURCE[0]}")/hooks/commit-rules.sh"

range=""
revs=()
while (($#)); do
  case "$1" in
    --range) [[ $# -ge 2 ]] || usage; range=$2; shift 2 ;;
    *) usage ;;
  esac
done
if [[ -n "$range" ]]; then
  revs=("$range")
else
  head=$(git rev-parse HEAD)
  if git rev-parse -q --verify origin/main >/dev/null; then
    revs+=(^origin/main)
  fi
  if sha=$(git rev-parse -q --verify 'main^{commit}') && [[ "$sha" != "$head" || ${#revs[@]} == 0 ]]; then
    revs+=(^main)
  fi
  if ((${#revs[@]} == 0)); then
    echo "commits.sh: no origin/main or main to compare against; pass --range" >&2
    exit 2
  fi
  range="HEAD ${revs[*]}"
  revs=(HEAD "${revs[@]}")
fi

checked=0 merges=0 bad=0 merge=0
while IFS= read -r -d '' record; do
  header=${record%%$'\n'*}
  body=${record#*$'\n'}
  read -r sha parents <<<"$header"
  merge=0
  if [[ "$parents" == *" "* ]]; then
    merge=1 merges=$((merges + 1))
  fi
  checked=$((checked + 1))
  if ! problems=$(commit_rules_lint "$body" "$merge"); then
    bad=$((bad + 1))
    while IFS= read -r line; do
      echo "${sha:0:8} $line"
    done <<<"$problems"
  fi
done < <(git log -z --format='%H %P%n%B' "${revs[@]}" --)

echo "commits.sh: $range: $checked commits checked ($merges merges, subject rule skipped), $bad refused"
if ((bad)); then
  echo "reword each refused commit (git commit --amend for HEAD, git rebase for older ones), then rerun scripts/commits.sh" >&2
  exit 1
fi
