#!/bin/sh
set -eu
input=$(cat)
case "$FW_HUB_PLUGIN_TRIGGER" in
  event:*)
    printf '%s\n' "$input" >> "$FW_HUB_PLUGIN_DIR/events.jsonl"
    ;;
  action:hello)
    printf '{"toast":{"message":"hello from the %s plugin","tone":"ok"}}\n' "$FW_HUB_PLUGIN"
    ;;
  action:git-status)
    printf '{"paste":{"text":"git status --short","run":true}}\n'
    ;;
  *)
    echo "unexpected trigger $FW_HUB_PLUGIN_TRIGGER" >&2
    exit 1
    ;;
esac
