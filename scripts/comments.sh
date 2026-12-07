#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SRC_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
SRC="$SRC_ROOT/crates/flywheel/tools/comments/main.rs"
FIXTURES="$SRC_ROOT/crates/flywheel/tools/comments/fixtures"

hash=$(sha1sum "$SRC" | cut -c1-12)
cache="${COMMENTS_TOOL_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/flywheel-comments}"
bin="$cache/comments-$hash"
if [[ ! -x "$bin" ]]; then
  mkdir -p "$cache"
  tmp="$bin.$$"
  RUSTC_WRAPPER= rustc --edition 2024 -O -o "$tmp" "$SRC" >&2
  mv "$tmp" "$bin"
fi

args=("$@")
for a in "$@"; do
  if [[ "$a" == --self-test || "$a" == --print-fixtures ]]; then
    exec "$bin" "$@" --fixtures "$FIXTURES"
  fi
done

root=$(git rev-parse --show-toplevel)
cd "$root"
exec "$bin" "${args[@]}"
