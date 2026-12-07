#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "usage: scripts/run_silent.sh <description> <command> [args...]" >&2
    exit 2
fi

description="$1"
shift

if [ "${RUN_SILENT_VERBOSE:-}" = "1" ]; then
    exec "$@"
fi

tmpfile=$(mktemp)
trap 'rm -f "$tmpfile"' EXIT

if "$@" >"$tmpfile" 2>&1; then
    echo "  ok   $description"
else
    exit_code=$?
    echo "  FAIL $description"
    cat "$tmpfile"
    exit "$exit_code"
fi
