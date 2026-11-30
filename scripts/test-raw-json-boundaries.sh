#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"

fixture=plugins/features/pi-plugin-codemode/src/__raw_json_boundary_multiline_fixture.rs
output=$(mktemp)
cleanup() {
  rm -f "$fixture" "$output"
}
trap cleanup EXIT

cat >"$fixture" <<'RUST'
use pi_core::json::JsonDocument;
use serde_json::Value;

fn rustfmt_split_from_str(document: &JsonDocument) -> Value {
    serde_json::from_str(
        std::str::from_utf8(document.as_value_bytes()).unwrap(),
    )
    .unwrap()
}

fn rustfmt_split_from_slice(document: &JsonDocument) -> Value {
    serde_json::from_slice(
        document.as_value_bytes(),
    )
    .unwrap()
}
RUST

if scripts/check-raw-json-boundaries.sh --abi37 >"$output" 2>&1; then
  echo "expected the ABI-37 audit to reject multiline raw-to-Value fixtures" >&2
  exit 1
fi

generic_findings=$(awk '
  /^## generic raw-to-Value bridges$/ { capture=1; next }
  /^## / && capture { exit }
  capture { print }
' "$output")

from_str_hits=$(printf '%s\n' "$generic_findings" | grep -c '__raw_json_boundary_multiline_fixture.rs:.*serde_json::from_str' || true)
from_slice_hits=$(printf '%s\n' "$generic_findings" | grep -c '__raw_json_boundary_multiline_fixture.rs:.*serde_json::from_slice' || true)
if [[ "$from_str_hits" -ne 1 || "$from_slice_hits" -ne 1 ]]; then
  echo "ABI-37 generic bridge findings missed Rustfmt-split from_str/from_slice" >&2
  printf '%s\n' "$generic_findings" >&2
  exit 1
fi

echo "ABI-37 multiline raw-to-Value regression passed"
