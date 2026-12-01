# Serde Raw JSON Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the custom `JsonDocument` foundation with `Arc<serde_json::value::RawValue>` throughout the product.

**Architecture:** `pi-core` supplies small raw JSON parsing, kind, limit, and error helpers around Serde. Product codecs use shallow typed Serde structures and retain open fields as shared RawValue values. The custom document, cursor, fragment, writer, editor, and structural-sharing implementation is removed.

**Tech Stack:** Rust, Serde, serde_json `raw_value` and `unbounded_depth`

**Spec:** `docs/superpowers/specs/2026-11-30-serde-raw-json-design.md`

## Global Constraints

- Preserve Pi v4 session schema and torn-tail behavior.
- Preserve MCP routing, batch, request-ID, and raw extension behavior.
- Preserve existing worktree changes without reset or checkout.
- Update native plugin fingerprints and documentation.

## Task 1: RawValue foundation

- [x] Enable serde_json `raw_value` and `unbounded_depth` features.
- [x] Add focused RawValue tests for 100,000-level parse, malformed input, Arc clone/drop, raw embedding, and trailing input.
- [x] Implement the minimal `pi-core::json` helpers and stable error mapping.
- [ ] Remove implementation-specific JsonDocument foundation tests and modules when unused.

## Task 2: Core messages and session wire

- [x] Change open core fields to `Arc<RawValue>`.
- [x] Replace message and session codecs with shallow typed Serde plus raw fields.
- [x] Preserve unknown extensions and v4 JSONL behavior.
- [x] Run focused pi-core tests.

## Task 3: Plugin and provider contracts

- [x] Change tool, provider, prompt, session, UI, and hook contracts to `Arc<RawValue>`.
- [x] Replace raw plugin codecs with typed Serde or SerializeMap.
- [x] Update native ABI fingerprints and documentation.
- [x] Run focused pi-plugin and pi-provider tests.

## Task 4: MCP, RPC, and Codemode

- [x] Replace MCP JSON-RPC cursor codec with shallow typed Serde and raw open fields.
- [x] Replace RPC frame and Codemode raw writer paths with RawValue serialization.
- [x] Preserve deep payload and batch behavior while removing source-allocation assertions.
- [x] Run focused package tests.

## Task 5: Remaining integrations and cleanup

- [ ] Migrate providers, JS/NAPI bridges, runtime, agent, and test-support callers.
- [ ] Remove custom JSON modules, dependencies, audits, and stale documentation.
- [ ] Run source audits for `JsonDocument`, custom cursor/writer types, and forbidden recursive `Value` use on open boundaries.

## Task 6: Remove transitional JSON compatibility and budget APIs

- [ ] Replace every production use of `clone_with_max_depth`, `from_*_with_max_depth`, `to_*_with_max_depth`, and `semantically_equal_with_max_depth` with direct typed Serde, RawValue parsing, typed equality, or owning-module logic.
- [ ] Delete `crates/pi-core/src/json/compat.rs` and its implementation-specific tests.
- [ ] Remove JSON-specific input, output, aggregate, work, depth, and deadline checks from Session, MCP, Provider, Plugin, RPC, and Codemode raw paths.
- [ ] Delete `JsonBudget`, `JsonPolicy`, and `crates/pi-core/src/json/budget.rs` without replacement byte-limit constants or local JSON policy types.
- [ ] Remove limit exports, error variants, tests, documentation, and dependency remnants.
- [ ] Run source audits proving the removed compatibility and budget names have no production references.

## Task 7: Verification

- [ ] Run affected-package tests and Clippy.
- [ ] Run `cargo fmt --all -- --check`.
- [ ] Run `cargo test --workspace`.
- [ ] Run `cargo clippy --workspace --all-targets -- -D warnings`.
- [ ] Run `git diff --check`.
- [ ] Run GitNexus `detect-changes --scope all` and resolve partial or truncated output.
