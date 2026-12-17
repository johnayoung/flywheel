#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

baseline=scripts/lint-baseline.txt
usage="usage: scripts/lint-ratchet.sh [--update] [-p <crate>]..."
update=0 scoped=()
while (($#)); do
  case "$1" in
    --update) update=1 ;;
    -p) (($# >= 2)) || { echo "$usage" >&2; exit 2; }; scoped+=("$2"); shift ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
  shift
done
if ! command -v jq >/dev/null 2>&1; then
  echo "  FAIL clippy: jq not found on PATH; install jq" >&2
  exit 1
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mapfile -t lints < <(awk 'NF { print $2 }' "$baseline" | sort -u)
flags=()
for l in "${lints[@]}"; do flags+=(-W "$l"); done
ratchet_json=$(printf '%s\n' "${lints[@]}" | jq -R . | jq -sc .)

cargo metadata --no-deps --format-version 1 --locked >"$tmp/meta.json"
ids_json=$(jq -c '[.packages[] | {key: .id, value: .name}] | from_entries' "$tmp/meta.json")
mapfile -t members < <(jq -r '.packages[].name' "$tmp/meta.json" | sort)
crates=("${members[@]}")
if ((${#scoped[@]})); then
  for c in "${scoped[@]}"; do
    if ! printf '%s\n' "${members[@]}" | grep -qxF -- "$c"; then
      echo "  FAIL clippy: $c is not a workspace crate (one of: ${members[*]})" >&2
      exit 2
    fi
  done
  mapfile -t crates < <(printf '%s\n' "${scoped[@]}" | sort -u)
fi

err="$tmp/stderr"
if [[ "${RUN_SILENT_VERBOSE:-}" == 1 ]]; then err=/dev/stderr; fi
rc=0
cargo clippy --workspace --all-targets --locked --message-format=json -- "${flags[@]}" \
  >"$tmp/out.json" 2>"$err" || rc=$?

jq -r --argjson r "$ratchet_json" --argjson ids "$ids_json" '
  select(.reason == "compiler-message") | (($ids[.package_id] // .package_id) as $crate | .message
  | select(.level == "warning" or (.level | startswith("error")))
  | select((.message | test("^[0-9]+ warnings? emitted$|^aborting due to")) | not)
  | select(.level != "warning" or ((.code.code // "") as $c | $r | index($c) | not))
  | "[\($crate)] " + (.rendered // .message))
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

jq -r --argjson r "$ratchet_json" --argjson ids "$ids_json" '
  select(.reason == "compiler-message") | ($ids[.package_id] // .package_id) as $crate | .message
  | select(.level == "warning" and ((.code.code // "") as $c | $r | index($c)))
  | (.spans[] | select(.is_primary)) as $s
  | "\($crate)\t\(.code.code)\t\($s.file_name):\($s.line_start):\($s.column_start)"' "$tmp/out.json" \
  | sort -u >"$tmp/hits"

for c in "${members[@]}"; do
  for l in "${lints[@]}"; do
    printf '%s %s %s\n' "$c" "$l" "$(awk -F'\t' -v c="$c" -v l="$l" '$1 == c && $2 == l' "$tmp/hits" | wc -l)"
  done
done | sort >"$tmp/counts"

if ((update)); then
  printf '%s\n' "${crates[@]}" >"$tmp/ran"
  if ((${#scoped[@]})); then
    awk 'NR == FNR { ran[$1] = 1; next } !($1 in ran)' "$tmp/ran" "$baseline" >"$tmp/kept"
  else
    : >"$tmp/kept"
  fi
  awk 'NR == FNR { ran[$1] = 1; next } $1 in ran' "$tmp/ran" "$tmp/counts" >"$tmp/wrote"
  sort "$tmp/kept" "$tmp/wrote" >"$tmp/next"
  cp "$tmp/next" "$baseline"
  echo "  ok   clippy: wrote $baseline"
  sed 's/^/         /' "$tmp/wrote"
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
while read -r crate lint new; do
  old=$(awk -v c="$crate" -v l="$lint" '$1 == c && $2 == l { print $3 }' "$baseline")
  old=${old:-0}
  if ((new > old)); then
    if ((fail == 0)); then
      echo "  FAIL clippy: lint ratchet exceeded (fix the new sites; do not raise $baseline)"
      changed_lines >"$tmp/changed"
    fi
    fail=1
    echo "    $crate $lint: baseline $old, now $new (+$((new - old)))"
    awk -F'\t' -v c="$crate" -v l="$lint" '$1 == c && $2 == l { print $3 }' "$tmp/hits" | awk '
      NR == FNR { if ($0 ~ /:\*$/) files[substr($0, 1, length($0) - 2)] = 1; else lines[$0] = 1; next }
      { split($0, p, ":"); if ((p[1] ":" p[2]) in lines || p[1] in files) print "      new: " $0 }
    ' "$tmp/changed" - >"$tmp/new"
    if [[ -s "$tmp/new" ]]; then
      cat "$tmp/new"
    else
      echo "      (none on lines changed since origin/main; first sites:)"
      awk -F'\t' -v c="$crate" -v l="$lint" '$1 == c && $2 == l { print "      " $3 }' "$tmp/hits" | head -n 10
    fi
  elif ((new < old)) && printf '%s\n' "${crates[@]}" | grep -qxF -- "$crate"; then
    notices+=("$crate $lint: baseline $old, now $new")
  fi
done <"$tmp/counts"

if ((fail)); then exit 1; fi
echo "  ok   clippy (lint ratchet${scoped:+: ${crates[*]}})"
if ((${#notices[@]})); then
  update_cmd="scripts/lint-ratchet.sh --update"
  for c in "${scoped[@]}"; do update_cmd+=" -p $c"; done
  echo "  ..   lint ratchet dropped; lower the baseline with $update_cmd and commit $baseline:"
  printf '         %s\n' "${notices[@]}"
fi
