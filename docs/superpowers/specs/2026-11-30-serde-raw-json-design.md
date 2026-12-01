# Serde Raw JSON Design

## Goal

Use `Arc<serde_json::value::RawValue>` as the canonical representation for open-ended JSON across core messages, sessions, plugins, providers, RPC, MCP, and Codemode.

## Representation

Open-ended JSON fields use `Arc<RawValue>` directly. Parsing uses a manually constructed `serde_json::Deserializer`, calls `disable_recursion_limit`, deserializes `Arc<RawValue>`, and calls `end` to reject trailing input. `serde_json` enables `raw_value` and `unbounded_depth`; Serde retains its existing `rc` feature.

`RawValue` preserves the root value's member order, duplicate members, number lexemes, string escapes, and internal whitespace. Root-leading and root-trailing whitespace are not retained. Clone and final drop operate on an `Arc` and flat string allocation.

## Wire codecs

Known protocol heads use shallow typed Serde structs. Open fields such as tool arguments, schemas, extension metadata, provider payloads, MCP params/results/error data, and custom session data remain `Arc<RawValue>`.

Writers use typed `Serialize` implementations or `SerializeMap`. Raw fields are embedded through `RawValue::serialize` without materializing `serde_json::Value`.

## Resource handling

The raw JSON layer performs validation and ownership only. It defines no JSON-specific input, output, work, depth, or deadline limits. Existing transport, storage, process, and VM constraints continue to be owned by their respective modules without a shared JSON policy abstraction.

## Sessions

Pi v4 JSONL schema, mutation order, torn-tail classification, unknown extensions, and lazy materialization remain unchanged. Unmodified records may retain their complete raw root value. Rebuilt envelopes preserve raw open fields while allowing canonical formatting of the shallow containing object.

Semantic comparisons follow the behavior required by their typed owner. Open raw fields use exact root-value equality unless an owning protocol defines a typed semantic comparison.

## MCP

MCP decodes the JSON-RPC routing head through shallow typed structures and retains params, result, error data, schemas, and vendor extensions as raw values. Known duplicate routing fields remain protocol errors. Batches retain order and valid-prefix behavior. No source-allocation identity is part of the protocol contract.

## Public contracts and native plugins

Rust and native-plugin contracts expose `Arc<RawValue>` for open JSON. This changes the exact-build native fingerprint and requires rebuilding native plugins. The ABI remains version locked and gains no compatibility bridge for the removed `JsonDocument` type.

## Validation

Focused tests cover 100,000-level raw parsing and drop on a 64 KiB stack, malformed deep input, raw-field serialization, MCP routing and batches, session replay and unknown extensions, native plugin boundaries, providers, RPC, and Codemode. Completion uses the full workspace gates because foundational public contracts and the native ABI change.
