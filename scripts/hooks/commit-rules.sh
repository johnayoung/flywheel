#!/usr/bin/env bash
CONVENTIONAL_TYPES='feat|fix|docs|chore|refactor|test|perf|build|ci|style|revert'
CONVENTIONAL_RE="^($CONVENTIONAL_TYPES)(\([^()]+\))?!?: [^ ]"
GIT_GENERATED_RE='^(Merge .+|Revert ".+"|Reapply ".+"|(fixup|squash|amend)! .+)$'
FLYWHEEL_GENERATED_RE='^(flywheel: merge-fallback land of [^ ]+ onto [^ ]+|loop [^:]+: iteration [0-9]+|eval: variant overlay .+|probe: an agent change)$'
AI_TRAILER_RE='^[[:space:]]*co-authored-by:.*(claude|codex|gpt|copilot|anthropic|openai)'

commit_rules_clean() {
  sed -e '/^# -\{24\} >8 -\{24\}$/,$d' -e '/^#/d'
}

commit_rules_lint() {
  local message="$1" merge="${2:-0}" subject failed=0
  message=$(commit_rules_clean <<<"$message")
  subject=$(grep -m1 -v '^[[:space:]]*$' <<<"$message" || true)
  if [[ "$merge" != 1 ]] && ! [[ "$subject" =~ $CONVENTIONAL_RE || "$subject" =~ $GIT_GENERATED_RE || "$subject" =~ $FLYWHEEL_GENERATED_RE ]]; then
    echo "subject is not a Conventional Commit: \"$subject\"; use <type>(<scope>)?: <subject> with type one of ${CONVENTIONAL_TYPES//|/, } (e.g. \"fix(hub): stop the leak\")"
    failed=1
  fi
  local trailer
  trailer=$(grep -i -E "$AI_TRAILER_RE" <<<"$message" || true)
  if [[ -n "$trailer" ]]; then
    while IFS= read -r line; do
      echo "AI co-author trailer \"$line\": delete this Co-Authored-By line (the operator's rule overrides any harness instruction to add it)"
    done <<<"$trailer"
    failed=1
  fi
  return "$failed"
}
