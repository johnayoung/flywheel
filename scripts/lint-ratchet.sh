#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

baseline=scripts/lint-baseline.txt
update=0
case "${1:-}" in
  --update) update=1 ;;
  "") ;;
  *) echo "usage: scripts/lint-ratchet.sh [--update]" >&2; exit 2 ;;
esac
if ! command -v jq >/dev/null 2>&1; then
  echo "  FAIL clippy: jq not found on PATH; install jq" >&2
  exit 1
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mapfile -t lints < <(awk 'NF { print $1 }' "$baseline")
flags=()
for l in "${lints[@]}"; do flags+=(-W "$l"); done
ratchet_json=$(printf '%s\n' "${lints[@]}" | jq -R . | jq -sc .)

err="$tmp/stderr"
if [[ "${RUN_SILENT_VERBOSE:-}" == 1 ]]; then err=/dev/stderr; fi
rc=0
cargo clippy --workspace --all-targets --locked --message-format=json -- "${flags[@]}" \
  >"$tmp/out.json" 2>"$err" || rc=$?

jq -r --argjson r "$ratchet_json" '
  select(.reason == "compiler-message") | .message
  | select(.level == "warning" or (.level | startswith("error")))
  | select((.message | test("^[0-9]+ warnings? emitted$|^aborting due to")) | not)
  | select(.level != "warning" or ((.code.code // "") as $c | $r | index($c) | not))
  | .rendered // .message
  | @json' "$tmp/out.json" | awk '!seen[$0]++' >"$tmp/other"

if [[ -s "$tmp/other" ]]; then
  n=$(wc -l <"$tmp/other")
  echo "  FAIL clippy: $n diagnostics outside the lint ratchet (fix them; -D warnings semantics)"
  head -n 20 "$tmp/other" | jq -r .
  if ((n > 20)); then echo "  ... and $((n - 20)) more"; fi
  exit 1
fi
if ((rc != 0)); then
  echo "  FAIL clippy: cargo clippy exited $rc"
  if [[ -f "$tmp/stderr" ]]; then tail -n 30 "$tmp/stderr"; fi
  exit "$rc"
fi

jq -r --argjson r "$ratchet_json" '
  select(.reason == "compiler-message") | .message
  | select(.level == "warning" and ((.code.code // "") as $c | $r | index($c)))
  | (.spans[] | select(.is_primary)) as $s
  | "\(.code.code)\t\($s.file_name):\($s.line_start):\($s.column_start)"' "$tmp/out.json" \
  | sort -u >"$tmp/hits"

for l in "${lints[@]}"; do
  printf '%s %s\n' "$l" "$(awk -F'\t' -v l="$l" '$1 == l' "$tmp/hits" | wc -l)"
done | sort >"$tmp/counts"

if ((update)); then
  cp "$tmp/counts" "$baseline"
  echo "  ok   clippy: wrote $baseline"
  sed 's/^/         /' "$baseline"
  exit 0
fi

changed_lines() {
  local base
  base=$(git merge-base HEAD origin/main 2>/dev/null || git rev-parse HEAD)
  git diff -U0 --no-color "$base" -- '*.rs' | awk '
    /^\+\+\+ b\// { f = substr($0, 7) }
    /^@@/ { split($3, a, ","); s = substr(a[1], 2); n = (a[2] == "" ? 1 : a[2]);
            for (i = 0; i < n; i++) print f ":" s + i }'
  git ls-files --others --exclude-standard -- '*.rs' | sed 's/$/:*/'
}

fail=0 notices=()
while read -r lint old; do
  new=$(awk -v l="$lint" '$1 == l { print $2 }' "$tmp/counts")
  if ((new > old)); then
    if ((fail == 0)); then
      echo "  FAIL clippy: lint ratchet exceeded (fix the new sites; do not raise $baseline)"
      changed_lines >"$tmp/changed"
    fi
    fail=1
    echo "    $lint: baseline $old, now $new (+$((new - old)))"
    awk -F'\t' -v l="$lint" '$1 == l { print $2 }' "$tmp/hits" | awk '
      NR == FNR { if ($0 ~ /:\*$/) files[substr($0, 1, length($0) - 2)] = 1; else lines[$0] = 1; next }
      { split($0, p, ":"); if ((p[1] ":" p[2]) in lines || p[1] in files) print "      new: " $0 }
    ' "$tmp/changed" - >"$tmp/new"
    if [[ -s "$tmp/new" ]]; then
      cat "$tmp/new"
    else
      echo "      (none on lines changed since origin/main; first sites:)"
      awk -F'\t' -v l="$lint" '$1 == l { print "      " $2 }' "$tmp/hits" | head -n 10
    fi
  elif ((new < old)); then
    notices+=("$lint: baseline $old, now $new")
  fi
done <"$baseline"

if ((fail)); then exit 1; fi
echo "  ok   clippy (lint ratchet)"
if ((${#notices[@]})); then
  echo "  ..   lint ratchet dropped; lower the baseline with scripts/lint-ratchet.sh --update and commit $baseline:"
  printf '         %s\n' "${notices[@]}"
fi
