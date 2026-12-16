#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

ALLOWED="
flywheel -> flywheel-agents
flywheel -> flywheel-container
flywheel -> flywheel-core
flywheel -> flywheel-eval
flywheel -> flywheel-hub
flywheel -> flywheel-orchestrator
flywheel -> flywheel-worktree
flywheel-container -> flywheel-agents
flywheel-container -> flywheel-core
flywheel-container -> flywheel-orchestrator
flywheel-core -> flywheel-agents
flywheel-eval -> flywheel-agents
flywheel-eval -> flywheel-core
flywheel-eval -> flywheel-orchestrator
flywheel-orchestrator -> flywheel-agents
flywheel-orchestrator -> flywheel-core
flywheel-worktree -> flywheel-agents
flywheel-worktree -> flywheel-container
flywheel-worktree -> flywheel-core
flywheel-worktree -> flywheel-orchestrator
"

if ! command -v jq >/dev/null 2>&1; then
  echo "scripts/layers.sh: jq not found on PATH; install jq" >&2
  exit 1
fi

edges=$(cargo metadata --format-version 1 --no-deps --offline | jq -r '
  [.packages[].name] as $ws
  | .packages[] as $p
  | $p.dependencies[]
  | select(.name as $n | $ws | index($n))
  | "\($p.name) -> \(.name)\t\(.kind // "normal")"' | sort -u)

bad=0
while IFS=$'\t' read -r edge kind; do
  [[ -z "$edge" ]] && continue
  if ! grep -qxF "$edge" <<<"$ALLOWED"; then
    echo "forbidden workspace edge: $edge ($kind dependency)"
    bad=1
  fi
done <<<"$edges"

if ((bad)); then
  echo "fix: drop the dependency and move the shared code to the lower crate (flywheel-core owns one task and knows no caller; cross-task code goes in flywheel-orchestrator), or, if the layering change is deliberate, add the edge to ALLOWED in scripts/layers.sh"
  exit 1
fi
echo "workspace layering ok ($(grep -c . <<<"$edges") edges)"
