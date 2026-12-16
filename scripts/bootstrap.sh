#!/usr/bin/env bash
set -euo pipefail

cargo_tools=(
  "cargo-nextest 0.9.151 cargo nextest --version"
  "cargo-deny 0.20.2 cargo deny --version"
  "sccache 0.19.0 sccache --version"
)

installed_version() {
  "$@" 2>/dev/null | head -n 1 | awk '{print $2}'
}

missing=0
for entry in "${cargo_tools[@]}"; do
  read -r tool want probe <<<"$entry"
  read -r -a probe_cmd <<<"$probe"
  have=$(installed_version "${probe_cmd[@]}" || true)
  if [[ "$have" == "$want" ]]; then
    echo "ok   $tool $want"
    continue
  fi
  echo "install $tool $want (found: ${have:-none})"
  cargo install --locked "$tool" --version "$want"
done

if command -v jq >/dev/null 2>&1; then
  echo "ok   jq ($(jq --version))"
else
  echo "MISSING jq: install it with your package manager (apt install jq, brew install jq)"
  missing=1
fi

exit "$missing"
