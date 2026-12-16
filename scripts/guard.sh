#!/usr/bin/env bash
set -uo pipefail

if ! command -v jq >/dev/null 2>&1; then
  printf '%s\n' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"scripts/guard.sh needs jq: install jq (apt install jq) and retry."}}'
  exit 0
fi

input=$(cat)
tool=$(jq -r '.tool_name // empty' <<<"$input" 2>/dev/null) || exit 0
cwd=$(jq -r '.cwd // empty' <<<"$input" 2>/dev/null) || exit 0

decide() {
  jq -nc --arg d "$1" --arg r "$2" \
    '{hookSpecificOutput: {hookEventName: "PreToolUse", permissionDecision: $d, permissionDecisionReason: $r}}'
  exit 0
}

split_commands() {
  awk '
    function flush(sep) {
      if (word != "") { line = line (line == "" ? "" : " ") word; word = "" }
      if (line != "") print line "\t" sep
      line = ""
    }
    function endword() {
      if (word != "") { line = line (line == "" ? "" : " ") word; word = "" }
    }
    BEGIN { RS = "\001"; line = ""; word = ""; nhd = 0 }
    {
      s = $0; n = length(s); i = 1
      while (i <= n) {
        c = substr(s, i, 1)
        if (c == "\n") {
          flush("NL"); i++
          for (h = 1; h <= nhd; h++) {
            while (i <= n) {
              e = index(substr(s, i), "\n")
              ln = (e == 0) ? substr(s, i) : substr(s, i, e - 1)
              i = (e == 0) ? n + 1 : i + e
              t = ln
              if (hdstrip[h]) sub(/^\t+/, "", t)
              if (t == hd[h]) break
            }
          }
          nhd = 0
          continue
        }
        if (c == "\\") {
          if (substr(s, i + 1, 1) == "\n") { endword(); i += 2; continue }
          word = word substr(s, i + 1, 1); i += 2; continue
        }
        if (c == "\047") {
          e = index(substr(s, i + 1), "\047")
          word = word "Q"
          i = (e == 0) ? n + 1 : i + e + 1
          continue
        }
        if (c == "\"") {
          j = i + 1
          while (j <= n) {
            d = substr(s, j, 1)
            if (d == "\\") { j += 2; continue }
            if (d == "\"") break
            j++
          }
          word = word "Q"; i = j + 1
          continue
        }
        if (c == "#" && word == "") {
          while (i <= n && substr(s, i, 1) != "\n") i++
          continue
        }
        if (c == " " || c == "\t") { endword(); i++; continue }
        if (c == "<" && substr(s, i, 2) == "<<" && substr(s, i, 3) != "<<<") {
          endword(); i += 2
          strip = 0
          if (substr(s, i, 1) == "-") { strip = 1; i++ }
          while (substr(s, i, 1) == " " || substr(s, i, 1) == "\t") i++
          delim = ""
          while (i <= n) {
            d = substr(s, i, 1)
            if (d == "\047" || d == "\"" || d == "\\") { i++; continue }
            if (d ~ /[ \t\n;&|<>()]/) break
            delim = delim d; i++
          }
          if (delim != "") { nhd++; hd[nhd] = delim; hdstrip[nhd] = strip }
          continue
        }
        if (c == "&") {
          p = substr(s, i - 1, 1)
          if (p == ">" || p == "<" || substr(s, i + 1, 1) == ">") { word = word c; i++; continue }
          if (substr(s, i + 1, 1) == "&") { flush("&&"); i += 2; continue }
          flush("&"); i++; continue
        }
        if (c == "|") {
          if (substr(s, i + 1, 1) == "|") { flush("||"); i += 2; continue }
          if (substr(s, i + 1, 1) == "&") { flush("|"); i += 2; continue }
          flush("|"); i++; continue
        }
        if (c == ";") {
          flush(";"); i++
          while (substr(s, i, 1) == ";") i++
          continue
        }
        if (c == "`") { flush("("); i++; continue }
        if (c == "$" && substr(s, i + 1, 1) == "(") { flush("("); i += 2; continue }
        if (c == "(") { flush("("); i++; continue }
        if (c == ")") { flush(")"); i++; continue }
        word = word c; i++
      }
      flush("EOF")
    }
  '
}

words_of() {
  local -n out=$1
  local w skip=0 all=()
  read -ra all <<<"$2"
  out=()
  for w in "${all[@]}"; do
    if ((skip)); then skip=0; continue; fi
    if [[ "$w" =~ ^[0-9]*[\<\>]+\&?$ ]]; then skip=1; continue; fi
    if [[ "$w" =~ ^[0-9]*[\<\>] ]]; then continue; fi
    out+=("$w")
  done
}

ctd_msg="Do not set CARGO_TARGET_DIR: drop the assignment/export and run the command bare. Each worktree already has a warm build dir, and a shared or custom target dir serializes builds across agents."
jobs_msg="Do not pass -j/--jobs to cargo: drop the flag. Many agents share this machine's CPU and cargo's default job count is the agreed setting."
pipe_msg="Do not pipe scripts/check.sh into another command: the pipe masks its exit status. Run it bare (e.g. 'scripts/check.sh') and read its exit status; it is quiet on success and prints only the failure."
echo_msg="Do not chain '; echo' after scripts/check.sh: the line then exits 0 even when the gate fails. Run it bare (e.g. 'scripts/check.sh') and read its exit status; it is quiet on success and prints only the failure."

check_bash() {
  local cmd=$1 lines=() seps=() firsts=() i n
  local raw sep w name sub found_ask=""
  while IFS=$'\t' read -r raw sep; do
    lines+=("$raw")
    seps+=("$sep")
  done < <(split_commands <<<"$cmd")
  n=${#lines[@]}
  local -a ws
  for ((i = 0; i < n; i++)); do
    words_of ws "${lines[i]}"
    local k=0
    while ((k < ${#ws[@]})) && [[ "${ws[k]}" =~ ^(\{|\}|!|if|then|do|else|elif|while|until|time|fi|done)$ ]]; do k=$((k + 1)); done
    while ((k < ${#ws[@]})) && [[ "${ws[k]}" =~ ^[A-Za-z_][A-Za-z0-9_]*= ]]; do
      [[ "${ws[k]}" == CARGO_TARGET_DIR=* ]] && decide deny "$ctd_msg"
      k=$((k + 1))
    done
    while ((k < ${#ws[@]})); do
      w=${ws[k]}
      case "$w" in
        env | nice | nohup | exec | command | time | timeout | stdbuf | ionice | sudo | builtin)
          k=$((k + 1))
          while ((k < ${#ws[@]})); do
            w=${ws[k]}
            if [[ "$w" == CARGO_TARGET_DIR=* ]]; then decide deny "$ctd_msg"; fi
            if [[ "$w" =~ ^[A-Za-z_][A-Za-z0-9_]*= || "$w" == -* || "$w" =~ ^[0-9.]+[smhd]?$ ]]; then
              k=$((k + 1))
            else
              break
            fi
          done
          ;;
        *) break ;;
      esac
    done
    firsts+=("${ws[k]:-}")
    ((k < ${#ws[@]})) || continue
    name=${ws[k]}
    case "$name" in
      export | declare | typeset | local | readonly)
        for w in "${ws[@]:k+1}"; do
          [[ "$w" =~ ^CARGO_TARGET_DIR(=|$) ]] && decide deny "$ctd_msg"
        done
        ;;
      cargo)
        sub=""
        for w in "${ws[@]:k+1}"; do
          [[ "$w" == -- ]] && break
          [[ "$w" =~ ^(-j[0-9]*|--jobs(=.*)?)$ ]] && decide deny "$jobs_msg"
          if [[ -z "$sub" && "$w" != -* && "$w" != +* ]]; then sub=$w; fi
        done
        case "$sub" in
          clean | update | add | remove)
            found_ask="'cargo $sub' needs the operator's OK first (AGENTS.md: never add/remove/upgrade dependencies, touch Cargo.lock, or cargo clean without asking). Ask the operator; run it only after they approve."
            ;;
          build | b)
            for w in "${ws[@]:k+1}"; do
              [[ "$w" == -- ]] && break
              if [[ "$w" == --release || "$w" == -r ]]; then
                found_ask="'cargo build --release' needs the operator's OK first (AGENTS.md: never --release unless asked). Use a debug build or cargo check, or ask the operator."
              fi
            done
            ;;
        esac
        ;;
    esac
  done
  for ((i = 0; i < n; i++)); do
    words_of ws "${lines[i]}"
    local is_check=0
    for w in "${ws[@]}"; do
      [[ "$w" =~ ^[A-Za-z_][A-Za-z0-9_]*= || "$w" =~ ^(\{|\(|!|time|env|nice|nohup|timeout|bash|sh|-.*|[0-9.]+[smhd]?)$ ]] && continue
      [[ "$w" == check.sh || "$w" == */check.sh ]] && is_check=1
      break
    done
    ((is_check)) || continue
    sep=${seps[i]}
    [[ "$sep" == "|" ]] && decide deny "$pipe_msg"
    if [[ "$sep" == ";" || "$sep" == NL ]] && ((i + 1 < n)); then
      [[ "${firsts[i + 1]}" =~ ^(echo|printf)$ ]] && decide deny "$echo_msg"
    fi
  done
  [[ -n "$found_ask" ]] && decide ask "$found_ask"
  return 0
}

check_edit() {
  local p=$1 d gd cd root repo
  [[ -z "$p" ]] && return 0
  [[ "$p" == /* ]] || p="${cwd:-$PWD}/$p"
  p=$(realpath -m -- "$p")
  d=$(dirname -- "$p")
  while [[ ! -d "$d" ]]; do d=$(dirname -- "$d"); done
  [[ "$(git -C "$d" rev-parse --is-inside-work-tree 2>/dev/null)" == true ]] || return 0
  gd=$(git -C "$d" rev-parse --path-format=absolute --git-dir 2>/dev/null) || return 0
  cd=$(git -C "$d" rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || return 0
  [[ "$gd" == "$cd" ]] || return 0
  git -C "$d" check-ignore -q -- "$p" 2>/dev/null && return 0
  root=$(git -C "$d" rev-parse --show-toplevel 2>/dev/null) || return 0
  repo=$(basename -- "$root")
  decide deny "$p is in the control checkout $root (the main worktree); never edit it. Create a worktree and edit there: git -C $root worktree add -b <branch> ../$repo.worktrees/<task> (git-ignored paths such as tmp/ stay writable)."
}

memory_msg="A new feedback memory needs a repeated correction or an explicit operator instruction, not one correction. Add a line '**Seen:** <YYYY-MM-DD> <pointer>; <YYYY-MM-DD> <pointer>' naming two distinct dated occurrences, each with a pointer, or '**Instructed:** <YYYY-MM-DD> <the operator's words>'. With only one occurrence, write no memory: note it in your report instead."

check_memory() {
  local p=$1 content seen
  [[ "$p" == */.claude/projects/*/memory/*.md ]] || return 0
  [[ -e "$p" ]] && return 0
  content=$(jq -r '.tool_input.content // empty' <<<"$input")
  awk 'NR == 1 && $0 != "---" { exit } NR > 1 && $0 == "---" { exit } NR > 1' <<<"$content" |
    grep -qE "^[[:space:]]*type:[[:space:]]*[\"']?feedback[\"']?[[:space:]]*$" || return 0
  grep -qE '^\*\*Instructed:\*\*[[:space:]]*[0-9]{4}-[0-9]{2}-[0-9]{2}' <<<"$content" && return 0
  seen=$(grep -E '^\*\*Seen:\*\*' <<<"$content" | sed 's/^\*\*Seen:\*\*//' | tr ';' '\n' |
    sed 's/^[[:space:]]*//; s/[[:space:]]*$//' | grep -E '[0-9]{4}-[0-9]{2}-[0-9]{2}.*[^[:space:]]' |
    grep -vE '^[0-9]{4}-[0-9]{2}-[0-9]{2}$' | sort -u | wc -l)
  ((seen >= 2)) && return 0
  decide deny "$memory_msg"
}

case "$tool" in
  Bash)
    check_bash "$(jq -r '.tool_input.command // empty' <<<"$input")"
    ;;
  Write)
    check_memory "$(jq -r '.tool_input.file_path // empty' <<<"$input")"
    check_edit "$(jq -r '.tool_input.file_path // empty' <<<"$input")"
    ;;
  Edit | MultiEdit | NotebookEdit)
    check_edit "$(jq -r '.tool_input.file_path // .tool_input.notebook_path // empty' <<<"$input")"
    ;;
esac
exit 0
