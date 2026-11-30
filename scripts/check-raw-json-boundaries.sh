#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"

mode=${1:---report}
allowlist=scripts/raw-json-value-allowlist.txt

case "$mode" in
  --report|--abi37|--final) ;;
  *)
    echo "usage: $0 --report|--abi37|--final" >&2
    exit 2
    ;;
esac

production_globs=(
  --glob '*.rs'
  --glob '*.ts'
  --glob '*.js'
  --glob '*.mjs'
  --glob '!**/tests/**'
  --glob '!**/*_test.rs'
  --glob '!**/*_tests.rs'
  --glob '!**/tests.rs'
  --glob '!legacy/**'
  --glob '!target/**'
  --glob '!.git/**'
)
production_roots=(crates plugins domains apps bindings packages examples)

print_matches() {
  local title=$1
  local pattern=$2
  shift 2
  echo
  echo "## $title"
  rg -n --no-heading "$pattern" "$@" || true
}

report_inventory() {
  echo "Raw JSON boundary inventory"
  print_matches \
    'Value contracts and conversions' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)|from_(str|slice)::<Value>|to_value(_with_max_depth)?' \
    "${production_globs[@]}" "${production_roots[@]}"
  print_matches \
    'Raw JSON contracts and codecs' \
    'Json(Document|Fragment|Member|Writer|Policy|Budget|Buffer|Line)|Raw[A-Z][[:alnum:]_]*|raw_(json|payload|frame|protocol|codec)' \
    "${production_globs[@]}" "${production_roots[@]}"
  print_matches \
    'rmcp ownership and dependency references' \
    '(^|[^[:alnum:]_])rmcp([^[:alnum:]_]|$)|rmcp::' \
    "${production_globs[@]}" --glob 'Cargo.toml' crates plugins domains apps bindings packages examples Cargo.toml
}

append_matches() {
  local destination=$1
  local label=$2
  local pattern=$3
  shift 3
  local temporary
  temporary=$(mktemp)
  rg -n --no-heading "$pattern" "$@" >"$temporary" || true
  if [[ -s "$temporary" ]]; then
    printf '## %s\n' "$label" >>"$destination"
    cat "$temporary" >>"$destination"
  fi
  rm -f "$temporary"
}

append_multiline_matches() {
  local destination=$1
  local label=$2
  local pattern=$3
  shift 3
  local temporary
  temporary=$(mktemp)
  rg -n -U --pcre2 --no-heading "$pattern" "$@" >"$temporary" || true
  if [[ -s "$temporary" ]]; then
    printf '## %s\n' "$label" >>"$destination"
    cat "$temporary" >>"$destination"
  fi
  rm -f "$temporary"
}

abi37_findings() {
  local destination=$1
  : >"$destination"

  append_matches "$destination" 'ToolCall arguments and ToolResult open fields' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    crates/pi-core/src/tool.rs crates/pi-core/src/message crates/pi-plugin/src/tool.rs
  append_matches "$destination" 'sampling and compatibility metadata' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    crates/pi-core/src/model.rs crates/pi-core/src/stream.rs crates/pi-plugin/src/provider.rs
  append_matches "$destination" 'model-operation metadata' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    crates/pi-core/src/model_operations.rs crates/pi-plugin/src/plugin/capabilities/models.rs
  append_matches "$destination" 'custom-event payloads' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    crates/pi-core/src/events.rs crates/pi-plugin/src/plugin/agent.rs
  append_matches "$destination" 'session custom and unknown fields' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    crates/pi-core/src/session crates/pi-session/src crates/pi-plugin/src/plugin/session.rs crates/pi-plugin/src/plugin/capabilities/session.rs
  append_matches "$destination" 'provider payloads and hooks' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    crates/pi-provider/src crates/pi-plugin/src/plugin/provider.rs crates/pi-plugin/src/plugin/capabilities/surface.rs plugins/providers
  append_matches "$destination" 'RPC and MCP frames' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    crates/pi-rpc/src plugins/features/pi-plugin-mcp/src
  append_matches "$destination" 'Codemode bridge and store values' \
    'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
    plugins/features/pi-plugin-codemode/src
  append_multiline_matches "$destination" 'generic raw-to-Value bridges' \
    'from_(?:str|slice)::<Value>|serde_json::from_(?:str|slice)(?:::[^;{}]{0,128})?\([^;{}]{0,1024}(?:JsonDocument|as_value_bytes|raw_[[:alnum:]_]*)|JsonDocument[^;{}]{0,1024}(?:serde_json::Value|Value)|to_value_with_max_depth' \
    "${production_globs[@]}" "${production_roots[@]}"
  append_matches "$destination" 'rmcp model peer service or transport ownership' \
    'rmcp::(model|service|transport)|use rmcp[^;]*(model|service|transport)|(^|[^[:alnum:]_])(Peer|RunningService|ServiceExt)([^[:alnum:]_]|$)' \
    --glob '*.rs' --glob '!**/tests/**' plugins/features/pi-plugin-mcp/src
}

filter_allowlisted_value_uses() {
  local source=$1
  local destination=$2
  : >"$destination"
  while IFS= read -r finding; do
    [[ -z "$finding" ]] && continue
    local path=${finding%%:*}
    if grep -Fqx "$path" "$allowlist"; then
      continue
    fi
    printf '%s\n' "$finding" >>"$destination"
  done <"$source"
}

if [[ "$mode" == '--report' ]]; then
  report_inventory
  exit 0
fi

findings=$(mktemp)
abi37_findings "$findings"
if [[ -s "$findings" ]]; then
  echo "ABI-37 raw boundary violations" >&2
  cat "$findings" >&2
  rm -f "$findings"
  exit 1
fi
rm -f "$findings"

if [[ "$mode" == '--abi37' ]]; then
  echo "ABI-37 raw boundary audit passed"
  exit 0
fi

final_findings=$(mktemp)
: >"$final_findings"
append_matches "$final_findings" 'fixed-depth compatibility symbols and global JSON depth constants' \
  'MAX_[[:alnum:]_]*JSON[[:alnum:]_]*DEPTH|JSON_[[:alnum:]_]*MAX_DEPTH|MAX_BRIDGE_(VALUE|DOCUMENT)_DEPTH|with_max_depth|from_(str|slice)_with_max_depth|to_(vec|string|value)_with_max_depth' \
  "${production_globs[@]}" "${production_roots[@]}"
append_matches "$final_findings" 'production rmcp dependency' \
  '(^|[[:space:]])rmcp([[:space:].={]|$)|rmcp::' \
  "${production_globs[@]}" --glob 'Cargo.toml' crates plugins domains apps bindings packages examples Cargo.toml

value_candidates=$(mktemp)
rg -n --no-heading \
  'serde_json::Value|(^|[^[:alnum:]_])Value([^[:alnum:]_]|$)' \
  "${production_globs[@]}" "${production_roots[@]}" >"$value_candidates" || true
value_findings=$(mktemp)
filter_allowlisted_value_uses "$value_candidates" "$value_findings"
if [[ -s "$value_findings" ]]; then
  printf '## unallowlisted production Value uses\n' >>"$final_findings"
  cat "$value_findings" >>"$final_findings"
fi
rm -f "$value_candidates" "$value_findings"

if [[ -s "$final_findings" ]]; then
  echo "Final raw boundary violations" >&2
  cat "$final_findings" >&2
  rm -f "$final_findings"
  exit 1
fi
rm -f "$final_findings"
echo "Final raw boundary audit passed"
