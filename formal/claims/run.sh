#!/usr/bin/env bash
set -euo pipefail

TLA_VERSION=1.7.4
TLA_SHA256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
TLA_URL="https://github.com/tlaplus/tlaplus/releases/download/v${TLA_VERSION}/tla2tools.jar"
IMAGE=docker.io/library/eclipse-temurin@sha256:29a28010cbba870b62ada5c495c258393aef8476c9ba886059de4901024bbd6b
TLC_WORKERS=4
TLC_TIMEOUT="${TLC_TIMEOUT:-900}"

SPEC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CACHE_DIR="${FLYWHEEL_HOME:-$HOME/.flywheel}/cache/tla/${TLA_VERSION}"
JAR="$CACHE_DIR/tla2tools.jar"

CHECKS=(
  "real/full-model|MC.cfg|pass"
  "real/assume-no-lapse|MC_nolapse.cfg|pass"
  "real/assume-crash-only|MC_crash.cfg|pass"
  "real/lock-wait-release|MC_lockwait.cfg|pass"
  "finding/F5-lapse-recovery-lands-overlapping-work|MC_F5.cfg|fail:ConflictKeysExclusive"
  "broken/no-confirms-no-fence|broken_no_confirm.cfg|fail:AtMostOneLandingPerTask"
  "broken/no-post-claim-recheck|broken_no_recheck.cfg|fail:NoRunAfterDone"
  "broken/acquire-ignores-lease-no-fence|broken_steal_live.cfg|fail:LostClaimNeverLands"
  "broken/no-conflict-check|broken_no_conflict.cfg|fail:ConflictKeysExclusive"
  "broken/drain-ignores-owner|broken_no_drain_check.cfg|fail:ConflictKeysExclusive"
  "broken/F1-start-without-confirm|broken_no_start_confirm.cfg|fail:NoRunAfterDone"
  "broken/F2-no-merge-fence|broken_no_fence.cfg|fail:LostClaimNeverLands"
  "broken/F2-no-merge-fence-lock-wait|broken_no_fence_lockwait.cfg|fail:LostClaimNeverLands"
  "broken/F3-renew-lapsed|broken_renew_lapsed.cfg|fail:LiveKeysExclusive"
  "broken/F4-owner-ignores-acquisition|broken_stale_entry.cfg|fail:StaleEntryNeverLands"
  "broken/F4-owner-ignores-acquisition-crash|broken_stale_entry_crash.cfg|fail:StaleEntryNeverLands"
)

sha_of() { sha256sum "$1" | cut -d' ' -f1; }

ensure_jar() {
  if [[ -f "$JAR" && "$(sha_of "$JAR")" == "$TLA_SHA256" ]]; then
    return
  fi
  mkdir -p "$CACHE_DIR"
  local dl
  dl="$(mktemp -d)"
  echo "fetching tla2tools.jar v${TLA_VERSION}" >&2
  curl -fsSL -o "$dl/tla2tools.jar" "$TLA_URL"
  local got
  got="$(sha_of "$dl/tla2tools.jar")"
  if [[ "$got" != "$TLA_SHA256" ]]; then
    echo "tla2tools.jar checksum mismatch: got $got want $TLA_SHA256" >&2
    rm -rf "$dl"
    exit 2
  fi
  mv -f "$dl/tla2tools.jar" "$JAR"
  rm -rf "$dl"
}

ensure_jar

OUT_DIR="${TLC_OUT:-$(mktemp -d)}"
mkdir -p "$OUT_DIR"
WORK_ROOT="$(mktemp -d)"
trap 'rm -rf "$WORK_ROOT"' EXIT

select=("$@")
failures=0
start_all=$(date +%s)

for check in "${CHECKS[@]}"; do
  IFS='|' read -r name cfg expect <<<"$check"
  if [[ ${#select[@]} -gt 0 ]]; then
    hit=0
    for s in "${select[@]}"; do [[ "$name" == *"$s"* ]] && hit=1; done
    [[ $hit -eq 1 ]] || continue
  fi
  log="$OUT_DIR/$(echo "$name" | tr '/' '_').txt"
  work="$WORK_ROOT/$(echo "$name" | tr '/' '_')"
  mkdir -p "$work"
  t0=$(date +%s)
  set +e
  timeout "$TLC_TIMEOUT" podman run --rm --network none \
    -v "$SPEC_DIR":/spec:ro -v "$CACHE_DIR":/tla:ro -v "$work":/work -w /work \
    "$IMAGE" java -XX:+UseParallelGC -cp /tla/tla2tools.jar tlc2.TLC \
    -workers "$TLC_WORKERS" -metadir /work/meta \
    -config "/spec/$cfg" /spec/Claims.tla 2>&1 | grep -v -E '^time="[^"]*" level=warning ' >"$log"
  set -e
  secs=$(( $(date +%s) - t0 ))
  got="error"
  if grep -q '^Model checking completed. No error has been found.' "$log"; then
    got="pass"
  elif inv=$(grep -o '^Error: Invariant [A-Za-z]* is violated' "$log" | head -1 | awk '{print $3}') && [[ -n "$inv" ]]; then
    got="fail:$inv"
  fi
  states=$(grep -o '[0-9,]* states generated, [0-9,]* distinct states found' "$log" | tail -1 || true)
  depth=$(grep -o 'depth of the complete state graph search is [0-9]*' "$log" | tail -1 | awk '{print $NF}' || true)
  tracelen=$(grep -c '^State [0-9]*:' "$log" || true)
  if [[ "$got" == "$expect" ]]; then
    printf 'ok    %-40s %-34s %4ss  %s depth=%s trace=%s\n' "$name" "$got" "$secs" "$states" "${depth:--}" "$tracelen"
  else
    failures=$((failures + 1))
    printf 'FAIL  %-40s expected %s, got %s (%ss)\n' "$name" "$expect" "$got" "$secs"
    sed -n '/^Error:/,$p' "$log" | head -400 || true
    [[ "$got" == "error" ]] && tail -40 "$log"
  fi
done

echo "total $(( $(date +%s) - start_all ))s, logs in $OUT_DIR"
[[ $failures -eq 0 ]]
