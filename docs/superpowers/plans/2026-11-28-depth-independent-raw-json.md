# Depth-Independent Raw JSON Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace recursive arbitrary-JSON ownership with shared validated raw documents across session, tool, plugin, provider, RPC, MCP, and codemode paths while preserving Pi v4 wire behavior, lifecycle ordering, unknown-field fidelity, and bounded resource use.

**Architecture:** Through the compatibility migration and cleanup, `pi-core` owns a private-Struson `JsonDocument` foundation over shared flat bytes, iterative cursors/writers/editors, semantic equality, JSONL framing, and named byte/work/deadline policies. Private vertical codecs land and gain differential coverage before one workspace-compiling ABI-37 atom changes public raw contracts, migrates all callers, switches MCP to pi-owned lifecycle/transports, and enables codemode’s atomic chunked store. Cleanup removes fixed-depth compatibility and obsolete third-party ownership; a final evidence gate then retains that deep module or extracts it into `pi-json` only if the package boundary is measurably deeper and cycle-free.

**Tech Stack:** Rust 2024, exact `struson = 0.8.0` without default/Serde/simple features, Tokio, QuickJS/rquickjs, NAPI byte buffers, reqwest/SSE/OAuth, Pi v4 JSONL, deterministic loopback fixtures.

**Spec:** `docs/superpowers/specs/2026-11-28-depth-independent-raw-json-design.md`

## Global Constraints

- Keep `SharedSessionEntry = Arc<SessionEntry>`, `SharedSessionRecord = Arc<SessionRecord>`, and shared lane-record aliases; live paths clone only handles, while fork/export allocates new envelopes and shares unchanged payloads.
- `JsonDocument` is `Arc<[u8]>` plus validated ranges. Clone and final drop never traverse JSON structure.
- Do not implement `Deref`, `Index`, Serde `Serialize`/`Deserialize`, structural `PartialEq`, content-printing `Debug`, generic `to_value()`, or unrestricted `DeserializeOwned` for `JsonDocument`.
- Pin `struson = 0.8.0` exactly with `default-features = false`; do not enable `serde` or `simple-api`, and do not expose Struson types outside the canonical foundation owner (`pi-core` through Task 12, or `pi-json` only after a Task 13 GO decision).
- Validation uses one budget-aware Struson stream with explicit `ReaderSettings`: no empty document, comments, trailing comma, multiple top-level values, or path tracking; no nesting limit or number restriction; duplicate detection remains disabled at transport validation.
- Validation must not call `RawValue::from_string`, perform a separate full UTF-8 scan, use `serde_json::from_*`, or invoke another proportional parser.
- Preserve untouched bytes exactly, including member order, duplicate names, escapes, whitespace, and number lexemes.
- `serde_json::Value` and typed Serde remain only for trusted, explicitly shallow schemas listed by the final audit.
- Preserve tool ordering exactly: prepare arbitrary valid JSON, validate the prepared value, run ordered `tool_call` hooks, execute a hook replacement without revalidation, run result hooks, persist, then publish.
- Preserve Pi v4 schema, mutation sequence, lane/tree behavior, lazy materialization, unknown extensions, torn-tail `syntax || eof` final-record predicate, synchronous observer acknowledgement, and persistence/state-before-event ordering.
- Preserve semantic equality: object order ignored, array order significant, last duplicate wins, existing `serde_json::Number` classes unchanged, and newly accepted huge numbers compared through budgeted decimal normalization.
- Keep standard tool policies at 64 MiB argument/value and 128 MiB result envelope. Codemode uses 512 MiB values, 528 MiB single-input frames, and 1,040 MiB result-hook frames.
- Keep session header at 1 MiB, physical JSONL record at 128 MiB, and streamed replay/export at 4 GiB.
- Keep MCP config/OAuth credential files at 1 MiB, MCP JSON-RPC/SSE messages at 16 MiB, RPC input at 64 MiB, RPC output at 512 MiB, provider raw item at 128 MiB, and provider aggregate body at 512 MiB.
- Keep codemode’s existing 786,432-byte/262,144-UTF-16-character per-value limit, 1,048,576 UTF-16 key+JSON retained-state limit, 256 MiB QuickJS heap, native-stack, timeout, output, delete-before-set, and last-write-wins behavior. Pending writes remain 512 MiB logical, 704 MiB physical v2 batch, and 128 MiB per record.
- Resource failures occur before persistence, publication, dispatch, queue insertion, destination rename, or partial JSON output.
- Public raw-contract changes and `NATIVE_PLUGIN_ABI_VERSION` 36 → 37 occur in one workspace-compiling compatibility atom. ABI-36 libraries reject before constructor resolution.
- No canonical migration path may round-trip arbitrary JSON through `serde_json::Value`, `rmcp::Value`, or a recursive compatibility adapter.
- Do not restore `stash@{0}` (`superseded-task5-before-raw-json-redesign`). Preserve unrelated worktree and T3-managed files.

## Risk Warning

GitNexus currently marks `Tool` and provider `HttpTransport` as **CRITICAL** upstream risk and `Rpc::handle_line` as **HIGH**. The exact `semantically_equal_with_max_depth` graph result may be LOW despite its reducer/run-boundary role, so treat it as a product-critical semantic seam without misreporting the graph verdict. Graph resolution is incomplete for dynamic trait dispatch; each owning task repeats impact and confirms UNKNOWN/empty results with source search. Stop if a new HIGH/CRITICAL path falls outside this plan. The approved design-only commit is `d022eed`; executable code remains at `2ccd71d` semantics.

## Review Focus

- A valid 100,000-level document must validate, traverse, copy, edit shallowly, clone handles, and drop its final owner on a small native stack; Task 1 and Task 2 own these tests.
- No-op transport and wire paths must preserve whitespace, duplicate members, escapes, ordering, and number lexemes exactly; Tasks 2, 4, 6, and 7 own byte-golden fixtures.
- Torn-tail repair must accept only final-record syntax/EOF parser categories, including newline-terminated final records, while resource/shape/header/non-final failures remain fatal; Task 4 owns the differential predicate test.
- Composite budgets must include framing: codemode 528/1,040 MiB invocation frames and 512-logical/704-physical store transactions must reject before publication without production-sized test allocation; Tasks 5 and 10 own reduced-policy arithmetic tests.
- MCP exactly-once correlation/subscription cancellation and RPC publication barriers must survive the ownership change; Tasks 8, 9, and 11 own lifecycle and ordering tests.
- A final crate extraction must make the dependency/parser boundary measurably deeper without changing JSON semantics, wire/ABI behavior, or resource policy; Task 13 owns the GO/NO-GO evidence and, on GO, full migration tests.

---

### Task 1: Add Shared Raw Documents and Admission Budgets

**Files:**
- Modify: `Cargo.toml`
- Modify: `Cargo.lock`
- Modify: `crates/pi-core/Cargo.toml`
- Replace: `crates/pi-core/src/json.rs` with `crates/pi-core/src/json/mod.rs`
- Create: `crates/pi-core/src/json/error.rs`
- Create: `crates/pi-core/src/json/budget.rs`
- Create: `crates/pi-core/src/json/document.rs`
- Create: `crates/pi-core/src/json/backend/mod.rs`
- Create: `crates/pi-core/src/json/backend/struson.rs`
- Create: `crates/pi-core/src/json/compat.rs`
- Create: `crates/pi-core/tests/json_document.rs`
- Create: `crates/pi-core/tests/json_budget.rs`
- Create: `crates/pi-core/tests/json_lifecycle.rs`
- Create: `crates/pi-core/tests/json_dependency_contract.rs`

**Interfaces:**
- Consumes: flat input bytes and a named `JsonPolicy`.
- Produces: `JsonError`, `JsonSyntaxCode`, `JsonPolicy`, `JsonBudget`, `JsonBuffer`, `JsonDocument`, and the unchanged temporary `*_with_max_depth` compatibility functions in `json::compat`.

- [ ] **Step 1: Reconfirm graph identity and current dependency features**

Run:

```bash
node .gitnexus/run.cjs impact semantically_equal_with_max_depth --direction upstream --repo .
cargo tree -p pi-core -e features
```

Expected: record the actual equality risk/caller set without asserting a fixed severity, and confirm no current Struson dependency exists. Record the repository/worktree/index identity in the task report.

- [ ] **Step 2: Write failing admission and lifecycle tests**

Add tests named:

```rust
parse_accepts_one_hundred_thousand_nested_arrays_objects_and_alternating_values_on_small_stack
rejects_one_hundred_thousand_level_truncated_arrays_objects_and_alternating_values_on_small_stack
final_owner_drop_is_depth_independent
input_limit_fails_before_copy_or_parse
work_limit_and_deadline_fail_deterministically
deadline_uses_the_earlier_inherited_operation_limit
untrusted_boundaries_have_no_default_policy
validation_uses_exact_reader_settings
syntax_and_utf8_error_codes_are_backend_independent
clone_only_shares_flat_storage
struson_features_and_public_api_remain_private
```

The syntax matrix covers invalid UTF-8/control characters, Unicode escapes, leading-zero/incomplete fraction/incomplete exponent numbers, comments, trailing commas, multiple roots, trailing non-whitespace, huge valid integer/exponent lexemes, escaped names/values, and duplicate members. Use an injected test clock for deadline cases.

Use a 64 KiB thread stack for the 100,000-level parse/drop cases. `json_dependency_contract` must inspect `cargo tree`/metadata or checked source constants rather than instantiate optional Struson adapters.

- [ ] **Step 3: Run the new tests and verify RED**

```bash
cargo test -p pi-core --test json_document --test json_budget --test json_lifecycle --test json_dependency_contract
```

Expected: compile failures only for missing raw JSON types/APIs.

- [ ] **Step 4: Pin the parser dependency and define the public foundation types**

Add to workspace dependencies and `pi-core`:

```toml
struson = { version = "=0.8.0", default-features = false }
```

Define the spec’s exact storage and construction surface:

```rust
pub struct JsonBuffer(Arc<[u8]>);
pub struct JsonDocument {
    source: JsonBuffer,
    document_range: Range<usize>,
    value_range: Range<usize>,
    root_kind: JsonKind,
}

impl JsonBuffer {
    pub fn from_vec(bytes: Vec<u8>) -> Self;
    pub(crate) fn as_bytes(&self) -> &[u8];
}

impl JsonDocument {
    pub fn parse_owned(
        bytes: Vec<u8>,
        budget: &mut JsonBudget,
    ) -> Result<Self, JsonError>;
    pub fn parse_shared_range(
        source: JsonBuffer,
        range: Range<usize>,
        budget: &mut JsonBudget,
    ) -> Result<Self, JsonError>;
    pub fn as_document_bytes(&self) -> &[u8];
    pub fn as_value_bytes(&self) -> &[u8];
    pub fn byte_len(&self) -> usize;
    pub fn root_kind(&self) -> JsonKind;
    pub fn shares_source_with(&self, other: &Self) -> bool;
    pub fn wire_eq(&self, other: &Self) -> bool;
}

impl JsonBudget {
    pub fn start(
        policy: &'static JsonPolicy,
        inherited_deadline: Option<Instant>,
    ) -> Result<Self, JsonError>;
}
```

`JsonPolicy` contains input/output/work/deadline limits only—never semantic nesting and never `Default` for untrusted input. Implement the stable `JsonErrorKind` variants from the design verbatim; parser-specific errors remain private. Compute the default work ceiling with checked arithmetic as `16 × (max_input_bytes + max_output_bytes) + 1 MiB` unless an owning policy overrides it.

- [ ] **Step 5: Implement one-pass Struson validation**

Configure every `ReaderSettings` field explicitly as required by the spec. Charge input bytes before retention, charge parser events/scalars/work cooperatively, and let the same stream perform UTF-8 validation. Check deadline/work at least every 4 KiB and every parser event/scalar/output operation. Classify syntax versus EOF/resource errors structurally in `JsonSyntaxCode`.

- [ ] **Step 6: Retain the fixed-depth compatibility helpers privately**

Move existing `from_*_with_max_depth`, `to_*_with_max_depth`, `clone_with_max_depth`, and `semantically_equal_with_max_depth` into `json::compat` and re-export them unchanged until Task 12. Do not use them from new raw code.

- [ ] **Step 7: Verify GREEN and dependency isolation**

```bash
cargo test -p pi-core --test json_document --test json_budget --test json_lifecycle --test json_dependency_contract
cargo tree -p pi-core -e features -i struson
cargo check -p pi-core --all-targets
cargo clippy -p pi-core --all-targets -- -D warnings
```

Expected: all tests pass; only exact Struson 0.8.0 without `serde`/`simple-api` is enabled.

- [ ] **Step 8: Run the mandatory graph-change gate and commit the foundation**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add Cargo.toml Cargo.lock crates/pi-core
git commit -m "feat(pi-core): add depth-independent raw JSON documents"
```

Do not commit if GitNexus reports `partial: true`, `truncated: true`, UNKNOWN changed symbols without source confirmation, or an unreviewed HIGH/CRITICAL path.

---

### Task 2: Add Iterative Cursors, Writers, Editors, and JSONL Framing

**Files:**
- Create: `crates/pi-core/src/json/fragment.rs`
- Create: `crates/pi-core/src/json/cursor.rs`
- Create: `crates/pi-core/src/json/writer.rs`
- Create: `crates/pi-core/src/json/editor.rs`
- Create: `crates/pi-core/src/json/jsonl.rs`
- Modify: `crates/pi-core/src/json/mod.rs`
- Create: `crates/pi-core/tests/json_cursor.rs`
- Create: `crates/pi-core/tests/json_writer.rs`
- Create: `crates/pi-core/tests/json_editor.rs`
- Create: `crates/pi-core/tests/json_jsonl.rs`

**Interfaces:**
- Consumes: `JsonDocument`, `JsonBudget`, and flat byte ranges from Task 1.
- Produces: iterative inspection, exact raw transfer, occurrence-addressed edits, completed-output writers, and bounded physical JSONL lines.

- [ ] **Step 0: Recheck the foundational graph before replacing `json.rs`**

```bash
node .gitnexus/run.cjs context JsonDocument --repo .
rg -n 'pi_core::json|pi_core::\{[^}]*json' crates plugins domains apps
```

Treat absent/UNKNOWN graph context as unresolved and use the text inventory before moving the module.

- [ ] **Step 1: Write failing traversal/fidelity/framing tests**

Add:

```rust
validation_preserves_document_and_value_ranges
cursor_skips_one_hundred_thousand_nested_values_on_small_stack
raw_copy_preserves_whitespace_duplicates_escapes_and_number_lexemes
writer_never_publishes_partial_output
editor_rewrites_one_shallow_member_and_raw_copies_deep_siblings
editor_addresses_duplicate_member_occurrences_explicitly
no_op_edit_shares_the_original_source_without_reparse
policy_owned_detachment_releases_a_disproportionate_source
validation_traversal_and_edit_work_exhaustion_are_deterministic
validation_traversal_and_edit_deadlines_use_the_injected_clock
jsonl_reader_rejects_limit_plus_one_before_full_line_allocation
```

- [ ] **Step 2: Run and verify RED**

```bash
cargo test -p pi-core --test json_cursor --test json_writer --test json_editor --test json_jsonl
```

- [ ] **Step 3: Freeze cursor and fragment APIs**

Define backend-neutral events and the design’s required convenience views:

```rust
pub enum JsonKind { Null, Bool, Number, String, Array, Object }

pub enum JsonCursorEvent<'doc> {
    StartArray,
    EndArray,
    StartObject,
    ObjectName(JsonStringRef<'doc>),
    EndObject,
    Scalar(JsonFragment<'doc>),
}

impl JsonDocument {
    pub fn root(&self) -> JsonFragment<'_>;
    pub fn cursor<'a>(&'a self, budget: &'a mut JsonBudget)
        -> Result<JsonCursor<'a>, JsonError>;
    pub fn object<'a>(&'a self, budget: &'a mut JsonBudget)
        -> Result<JsonObjectCursor<'a>, JsonError>;
    pub fn array<'a>(&'a self, budget: &'a mut JsonBudget)
        -> Result<JsonArrayCursor<'a>, JsonError>;
}

impl JsonCursor<'_> {
    pub fn next_event(&mut self) -> Result<Option<JsonCursorEvent<'_>>, JsonError>;
    pub fn skip_value(&mut self) -> Result<(), JsonError>;
}

impl JsonObjectCursor<'_> {
    pub fn next_member(&mut self) -> Result<Option<JsonMember<'_>>, JsonError>;
}

impl JsonArrayCursor<'_> {
    pub fn next_element(&mut self) -> Result<Option<JsonFragment<'_>>, JsonError>;
}
```

`JsonMember` retains raw name, value, and complete-member ranges. `JsonFragment` provides `kind`, `as_bytes`, `share`, budgeted `as_str`, boolean access, number lexeme, and checked `u64`/`i64` conversion exactly as specified. `JsonStringRef` exposes budgeted decoded comparison/copy operations, not an unbounded implicit `String` conversion. Add `JsonDocument::detached_copy(&mut JsonBudget)` as the explicit policy-owned flat-copy operation; callers decide retention ratio before invoking it.

- [ ] **Step 4: Implement completed-output writers and raw insertion**

Expose `JsonWriter::new(JsonBudget)`, `begin_object`, `member_name`, `begin_array`, typed scalar methods, `number_lexeme`, `raw_value(JsonFragment)`, `raw_member(JsonMember)`, matching end methods, and `finish() -> Result<JsonDocument, JsonError>`. Enforce grammar and output/work budgets before returning bytes; poison the writer after the first error and never publish a partial document.

- [ ] **Step 5: Implement explicit editor addresses**

Freeze the occurrence-aware edit surface:

```rust
pub struct JsonAddress(Vec<JsonAddressSegment>);
pub enum JsonAddressSegment {
    ArrayIndex(usize),
    ObjectMember { name: String, occurrence: MemberOccurrence },
}
pub enum MemberOccurrence { First, Last, Nth(usize) }

impl JsonEditor<'_> {
    pub fn replace(&mut self, address: &JsonAddress, value: JsonFragment<'_>)
        -> Result<(), JsonError>;
    pub fn remove(&mut self, address: &JsonAddress) -> Result<(), JsonError>;
    pub fn upsert_object_member(
        &mut self,
        object: &JsonAddress,
        name: &str,
        value: JsonFragment<'_>,
    ) -> Result<(), JsonError>;
    pub fn overlay_top_level_object(&mut self, overlay: JsonFragment<'_>)
        -> Result<(), JsonError>;
    pub fn finish(self) -> Result<JsonDocument, JsonError>;
}
```

Reject overlapping edits, root removal, wildcard mutation, and unsupported transforms with stable errors. Unchanged subtrees use `raw_value`; a no-op `finish` returns a source-sharing shallow clone without reparsing.

- [ ] **Step 6: Implement bounded JSONL collection**

```rust
pub struct JsonLine {
    pub bytes: Vec<u8>,
    pub source_range: Range<u64>,
    pub terminated_by_newline: bool,
}

pub fn read_json_line<R: BufRead>(
    reader: &mut R,
    source_offset: u64,
    budget: &mut JsonBudget,
) -> Result<Option<JsonLine>, JsonError>;
```

Charge bytes during accumulation, preserve LF/CRLF framing information, and never allocate past the physical-line policy.

- [ ] **Step 7: Verify deep lifecycle and exact bytes**

```bash
cargo test -p pi-core --test json_cursor --test json_writer --test json_editor --test json_jsonl
cargo test -p pi-core --test json_lifecycle
cargo clippy -p pi-core --all-targets -- -D warnings
```

- [ ] **Step 8: Run the mandatory graph-change gate and commit iterative operations**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add crates/pi-core/src/json crates/pi-core/tests/json_*.rs
git commit -m "feat(pi-core): add iterative raw JSON operations"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit.

---

### Task 3: Add Budgeted Semantic Equality

**Files:**
- Create: `crates/pi-core/src/json/semantic.rs`
- Modify: `crates/pi-core/src/json/mod.rs`
- Create: `crates/pi-core/tests/json_semantic.rs`
- Modify: `crates/pi-core/src/json/compat.rs`

**Interfaces:**
- Consumes: iterative cursors/writers from Tasks 1–2.
- Produces: `semantic_eq(left, right, JsonSemanticPolicy, &mut JsonBudget)` and arbitrary-precision decimal normalization without recursive numeric types.

- [ ] **Step 1: Reconfirm CRITICAL equality impact**

```bash
node .gitnexus/run.cjs impact semantically_equal_with_max_depth --direction upstream --repo .
rg -n 'semantically_equal_with_max_depth|provisioned_entries_match' crates plugins domains apps
```

Expected: reducer, boundary, and provider comparison paths remain in scope for Task 11.

- [ ] **Step 2: Write failing semantic tests**

Cover:

```rust
semantic_equality_ignores_object_order_but_not_array_order
semantic_equality_uses_last_duplicate_member
semantic_equality_matches_serde_number_classes
semantic_equality_normalizes_huge_decimal_lexemes
semantic_equality_charges_duplicate_index_and_numeric_work
semantic_equality_never_uses_native_recursion
```

Differentially compare shallow fixtures with the current compatibility helper.

- [ ] **Step 3: Run and verify RED**

```bash
cargo test -p pi-core --test json_semantic
```

- [ ] **Step 4: Implement modes and number normalization**

Define `JsonSemanticPolicy::LegacySerdeValue`. Index object members iteratively with last-occurrence replacement; keep arrays ordered. Preserve current positive-int/negative-int/finite-float class equality. For out-of-domain numbers, compare sign, significant digit strings, and signed decimal exponent digit strings under byte/work budgets—never `f64` or an unbounded numeric object.

- [ ] **Step 5: Verify GREEN and the foundational Stage 1 workspace gates**

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
git diff --check
```

The raw foundation is public and transitive; package-only evidence is insufficient at this stage.

- [ ] **Step 6: Run the mandatory graph-change gate and commit semantic equality**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add crates/pi-core/src/json crates/pi-core/tests/json_semantic.rs
git commit -m "feat(pi-core): add budgeted raw JSON equality"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit.

---

### Task 4: Build Private Message and Session Codecs

**Files:**
- Restructure: `crates/pi-core/src/message.rs` → `crates/pi-core/src/message/mod.rs`
- Create: `crates/pi-core/src/message/codec.rs`
- Restructure: `crates/pi-core/src/session/wire.rs` → `crates/pi-core/src/session/wire/mod.rs`
- Create: `crates/pi-core/src/session/wire/codec.rs`
- Create: `crates/pi-session/src/history/codec/mod.rs`
- Create: `crates/pi-session/src/history/codec/decode.rs`
- Create: `crates/pi-session/src/history/codec/encode.rs`
- Create: `crates/pi-session/src/history/codec/tests.rs`
- Modify: `crates/pi-session/src/history/mod.rs`
- Verify: `crates/pi-core/tests/session_replay_source.rs`
- Verify: `crates/pi-core/tests/session_shared_ownership.rs`
- Verify: `crates/pi-session/tests/shared_journal_ownership.rs`

**Interfaces:**
- Consumes: raw foundation and current public message/session types.
- Produces: private raw codecs and fixture views only; public types remain unchanged in Stage 2.

- [ ] **Step 0: Reconfirm session decode/reducer impact**

```bash
node .gitnexus/run.cjs impact load_file_for --direction upstream --repo .
node .gitnexus/run.cjs impact provisioned_entries_match --direction upstream --repo .
rg -n 'load_file_for|decode_mutation|encode_json_line|provisioned_entries_match' crates/pi-session crates/pi-core plugins/features/pi-plugin-session-transfer
```

- [ ] **Step 0a: Re-read the Pi session/message oracle**

Inspect `legacy/pi/packages/coding-agent/src/core/{agent-session-runtime,agent-session,session-manager,messages,session-export}.ts` and relevant regression tests. Record which bytes/order/lifecycle rules are conformance and any deliberate Rust-only resource policy in the task report.

- [ ] **Step 1: Write byte-golden and differential tests**

Capture current Pi v4 header, mutation, message, custom message, context edit, compaction, lane record, unknown extension, duplicate-name, unusual-number, and 100,000-depth fixtures. Assert private raw decode→no-op encode preserves exact bytes; assert typed shallow fields match the current Serde decoder. Add private-codec regressions named `header_limit_is_checked_before_parse_or_file_creation`, `record_limit_is_checked_before_replay_or_tail_repair`, `stream_limit_rejects_without_partial_state`, and `append_batch_checks_every_record_and_the_complete_stream_before_write`.

- [ ] **Step 2: Add torn-tail characterization before replacing production parsing**

Add `torn_tail_categories_match_legacy_serde_classification`, including newline-terminated final syntax/EOF, non-final syntax, resource, header, shape, and semantic failures.

- [ ] **Step 3: Run and verify RED**

```bash
cargo test -p pi-session history::codec
cargo test -p pi-core --test session_replay_source --test session_shared_ownership
```

- [ ] **Step 4: Implement private shallow-head/raw-leaf codecs**

Add private `MessageWireCodec`, `AgentMessageWireCodec`, and `SessionLineCodec`. Decode only stable typed heads; retain arbitrary fields as `JsonDocument`/fragments. Add explicit writer functions instead of Serde derives. Do not connect these codecs to production journal/runtime paths yet.

- [ ] **Step 5: Add private streamed session encoder/decoder prototypes**

Prototype bounded header/record/file policies, `write_main_branch_jsonl`, fork/export framing, and torn-tail classification against fixtures. Keep current `SessionStore` production methods unchanged until Task 11.

- [ ] **Step 6: Verify Stage 2 parity**

```bash
cargo test -p pi-core --test session_replay_source --test session_shared_ownership
cargo test -p pi-session history::codec
cargo test -p pi-session --test shared_journal_ownership
cargo clippy -p pi-core -p pi-session --all-targets -- -D warnings
```

- [ ] **Step 7: Run the mandatory graph-change gate and commit private session codecs**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add -A crates/pi-core/src/message.rs crates/pi-core/src/message crates/pi-core/src/session/wire.rs crates/pi-core/src/session/wire crates/pi-session/src/history crates/pi-core/tests crates/pi-session/tests
git commit -m "feat(pi-session): prepare raw session wire codecs"
```

`git add -A` must stage both sides of each file→module move. Reject partial/truncated graph output and review every reported HIGH/CRITICAL path.

---

### Task 5: Build Private Tool, Plugin, and JavaScript Frame Codecs

**Files:**
- Create: `crates/pi-plugin/src/raw_codec.rs`
- Modify: `crates/pi-plugin/src/lib.rs`
- Create: `crates/pi-plugin/tests/raw_tool_codec.rs`
- Create: `crates/pi-js-plugin/src/raw_protocol.rs`
- Create: `crates/pi-js-plugin/tests/raw_protocol.rs`
- Create: `bindings/pi-napi/src/raw_protocol.rs`
- Modify: `bindings/pi-napi/src/lib.rs`
- Create: `packages/pi/test/raw-protocol.test.ts`

**Interfaces:**
- Consumes: current public `Value` tool/plugin values and new raw foundation.
- Produces: private raw frame builders/parsers and reduced-size policy injection; public Tool/Plugin/NAPI contracts remain unchanged.

- [ ] **Step 0: Reconfirm the CRITICAL Tool blast radius**

```bash
node .gitnexus/run.cjs impact Tool --direction upstream --repo .
rg -l 'impl([^\n]*)Tool for' --glob '*.rs'
```

Warn explicitly on the CRITICAL result; Stage 2 may add private codecs but must not alter any listed implementation contract.

- [ ] **Step 0a: Re-read the Pi tool/extension oracle**

Inspect `legacy/pi/packages/coding-agent/src/core/nested-tool-calls.ts`, `legacy/pi/packages/coding-agent/src/core/tools/tool-definition-wrapper.ts`, and `legacy/pi/packages/coding-agent/src/core/extensions/{runner,types,wrapper}.ts`. Freeze prepare/validate/hook/result ordering and JS absence/null behavior in task notes.

- [ ] **Step 1: Write raw frame golden tests**

Cover prepare, execute, `tool_call`, `tool_result`, update, snapshot, provider hook, `undefined`, and JSON `null`. Assert standard frames fit 512 MiB policy arithmetic; codemode single-input and result frames use injected 528/1,040-equivalent reduced limits.

- [ ] **Step 2: Run and verify RED**

```bash
cargo test -p pi-plugin --test raw_tool_codec
cargo test -p pi-js-plugin --test raw_protocol
cargo test -p pi-napi raw_protocol
cd packages/pi && npx tsx --test ./test/raw-protocol.test.ts
```

- [ ] **Step 3: Implement private frame codecs**

Build JSON frames with `JsonWriter` and raw insertion. Parse callback replacement bytes directly to `JsonDocument`. Use `{}` for JavaScript `undefined` and `{"value":null}` for present null. Preserve one hook snapshot per dispatch and existing add/remove timing.

- [ ] **Step 4: Prototype NAPI byte transfer without switching production**

Add private Buffer/`Uint8Array` conversion helpers and fixture-only dispatch adapters. Do not change the public extension host protocol until Task 11.

- [ ] **Step 5: Verify parity**

```bash
cargo test -p pi-plugin --test raw_tool_codec --test tool_result_patch
cargo test -p pi-js-plugin --test raw_protocol --test agent_adapter --test lifecycle_adapters
cargo test -p pi-napi
cd packages/pi && npm run check && npm test
```

- [ ] **Step 6: Run the mandatory graph-change gate and commit private plugin codecs**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add crates/pi-plugin/src/raw_codec.rs crates/pi-plugin/src/lib.rs crates/pi-plugin/tests/raw_tool_codec.rs crates/pi-js-plugin bindings/pi-napi packages/pi/test/raw-protocol.test.ts
git commit -m "feat(pi-plugin): prepare raw plugin frame codecs"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit.

---

### Task 6: Build Private Provider Payload and RPC Frame Codecs

**Files:**
- Create: `crates/pi-provider/src/raw_payload.rs`
- Modify: `crates/pi-provider/src/lib.rs`
- Create: `crates/pi-provider/tests/raw_payload.rs`
- Create: `crates/pi-rpc/src/raw_frame.rs`
- Create: `crates/pi-rpc/tests/raw_frames.rs`
- Modify: `crates/pi-rpc/src/lib.rs`
- Extend fixtures: `crates/pi-rpc/tests/fixtures/rpc-tool-events.json`
- Extend fixtures: `crates/pi-rpc/tests/fixtures/rpc-last-text.json`
- Add private codec modules beside request/stream builders in:
  - `plugins/providers/pi-plugin-openai/src/request.rs`
  - `plugins/providers/pi-plugin-openai/src/responses.rs`
  - `plugins/providers/pi-plugin-openai/src/codex.rs`
  - `plugins/providers/pi-plugin-openai/src/stream.rs`
  - `plugins/providers/pi-plugin-anthropic/src/messages.rs`
  - `plugins/providers/pi-plugin-google/src/lib.rs`
  - `plugins/providers/pi-plugin-bedrock/src/wire.rs`
  - `plugins/providers/pi-plugin-mistral/src/lib.rs`
  - `plugins/providers/pi-plugin-xai/src/lib.rs`
  - `plugins/providers/pi-plugin-models/src/operations.rs`

**Interfaces:**
- Consumes: current provider/RPC DOM builders plus raw foundation.
- Produces: private `ProviderPayload` and `RpcFrame` codecs; production traits remain unchanged.

- [ ] **Step 0: Reconfirm provider and RPC blast radius**

```bash
node .gitnexus/run.cjs impact HttpTransport --direction upstream --repo .
node .gitnexus/run.cjs impact handle_line --direction upstream --repo .
rg -l 'impl([^\n]*)HttpTransport for|handle_line' --glob '*.rs'
```

Warn on CRITICAL/HIGH results and keep the public production traits untouched in this task.

- [ ] **Step 0a: Re-read the Pi provider/RPC oracle**

Inspect `legacy/pi/packages/coding-agent/src/modes/rpc/{jsonl,rpc-mode,rpc-types}.ts`, `legacy/pi/packages/coding-agent/src/core/provider-composer.ts`, and `legacy/pi/packages/coding-agent/src/core/pi-ai-schemas.ts`. Record conformance for frame ordering, publication, provider hooks, and unknown payloads.

- [ ] **Step 1: Snapshot current provider/RPC bytes and order**

Capture provider bytes before hooks, after each hook, and at transport. Add RPC command/event/response fixtures with exact order and LF framing. Include deep raw leaves, duplicates, escapes, whitespace, and number lexemes.

- [ ] **Step 2: Write bounded-frame tests and verify RED**

```bash
cargo test -p pi-provider --test raw_payload
cargo test -p pi-rpc --test raw_frames
```

Test 64 MiB RPC input and 512 MiB output arithmetic with injected small policies. Verify CRLF acceptance and no queue insertion on encode/budget failure.

- [ ] **Step 3: Implement private provider payload writers**

Build typed shallow envelopes with raw schemas, arguments, reasoning/encrypted replay, routing extensions, sampling values, and unknown items. Differentially compare shallow semantics with current builders while preserving no-op bytes.

- [ ] **Step 4: Implement private RPC input/output codecs**

Add bounded line accumulation, shallow `type`/`id` extraction, selected command decoding, completed output framing, and newline append after completion. Keep current `handle_line`, `dispatch`, `RpcOutput`, and UI bridge on the old path until Task 11.

- [ ] **Step 5: Verify focused provider and RPC parity**

```bash
cargo test -p pi-provider
cargo test -p pi-plugin-openai --test responses_requests --test responses_history
cargo test -p pi-plugin-anthropic
cargo test -p pi-plugin-google
cargo test -p pi-plugin-bedrock
cargo test -p pi-plugin-mistral
cargo test -p pi-plugin-models
cargo test -p pi-rpc --test raw_frames --test commands --test oracle --test compaction_entries --test compaction_provenance
```

- [ ] **Step 6: Run the mandatory graph-change gate and commit private adapter codecs**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add crates/pi-provider crates/pi-rpc plugins/providers
git commit -m "feat: prepare raw provider and RPC codecs"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit.

---

### Task 7: Build the Pi-Owned MCP Protocol Codec

**Files:**
- Create: `plugins/features/pi-plugin-mcp/src/protocol/mod.rs`
- Create: `plugins/features/pi-plugin-mcp/src/protocol/model.rs`
- Create: `plugins/features/pi-plugin-mcp/src/protocol/codec.rs`
- Create: `plugins/features/pi-plugin-mcp/src/protocol/tests.rs`
- Modify: `plugins/features/pi-plugin-mcp/src/lib.rs`
- Add fixtures under: `plugins/features/pi-plugin-mcp/tests/fixtures/protocol/`

**Interfaces:**
- Consumes: `JsonDocument` and 16 MiB MCP policy.
- Produces: private `McpRequestId`, `McpEnvelope`, `McpErrorData`, and `McpIncoming` without `rmcp` ownership.

- [ ] **Step 0: Reconfirm MCP connection/protocol impact**

```bash
node .gitnexus/run.cjs impact McpConnection --direction upstream --repo .
node .gitnexus/run.cjs query 'MCP JSON-RPC decode dispatch correlation' --repo .
rg -n 'rmcp::model|ClientJsonRpcMessage|ServerJsonRpcMessage|McpConnection' plugins/features/pi-plugin-mcp
```

- [ ] **Step 0a: Re-read the Pi MCP oracle**

Inspect `legacy/pi/packages/coding-agent/src/extensions/mcp/{runtime,tools,resources,oauth,config}.ts` and current Rust MCP behavior tests. Treat the Rust Slice-1 completion fences and subscription behavior as additional frozen product contracts where the TypeScript oracle lacks them.

- [ ] **Step 1: Capture differential rmcp fixtures**

Record initialize/discover/initialized/ping/roots/tools/resources/prompts/completion/cancellation/progress/logging/list-changed/subscription/errors/batches from current deterministic servers. Fixtures—not production code—may use rmcp.

- [ ] **Step 2: Write failing codec/fidelity tests**

Assert shallow routing fields decode while `params`, `result`, `error.data`, `_meta`, schemas, arguments, structured content, resources, prompts, roots, and unknown extensions remain exact raw fragments.

- [ ] **Step 3: Implement the private protocol model and codec**

Reject over-16-MiB messages before dispatch. Preserve request ID number/string forms and exact no-op bytes. Treat known heads as typed shallow schemas; never materialize arbitrary leaves.

- [ ] **Step 4: Verify differential parity**

```bash
cargo test -p pi-plugin-mcp protocol::
cargo test -p pi-plugin-mcp --test resources
```

- [ ] **Step 5: Run the mandatory graph-change gate and commit the protocol codec**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add plugins/features/pi-plugin-mcp/src/protocol plugins/features/pi-plugin-mcp/src/lib.rs plugins/features/pi-plugin-mcp/tests/fixtures/protocol
git commit -m "feat(pi-plugin-mcp): add pi-owned protocol codec"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit.

---

### Task 8: Build Pi-Owned MCP Peer, Service, and Subscriptions

**Files:**
- Create: `plugins/features/pi-plugin-mcp/src/peer.rs`
- Create: `plugins/features/pi-plugin-mcp/src/service.rs`
- Create: `plugins/features/pi-plugin-mcp/src/subscription.rs`
- Modify: `plugins/features/pi-plugin-mcp/src/lib.rs`
- Create tests alongside those modules.
- Characterize against:
  - `plugins/features/pi-plugin-mcp/src/client/request.rs`
  - `plugins/features/pi-plugin-mcp/src/client/discovery.rs`
  - `plugins/features/pi-plugin-mcp/src/client_handler.rs`
  - `plugins/features/pi-plugin-mcp/src/client/lifetime.rs`

**Interfaces:**
- Consumes: private MCP protocol from Task 7.
- Produces: private pi-owned request correlation, exactly-once completion, initialization/shutdown, cancellation, server dispatch, and subscription lifecycle.

- [ ] **Step 0: Reconfirm request/listen lifecycle impact**

```bash
node .gitnexus/run.cjs query 'MCP request correlation Peer listen subscription cancellation' --repo .
node .gitnexus/run.cjs impact McpConnection --direction upstream --repo .
rg -n 'Peer::listen|send_request|PendingMcpSubscription|DiscoveryControl' plugins/features/pi-plugin-mcp
```

- [ ] **Step 1: Write peer correlation and completion tests**

Cover concurrent IDs, response/error completion, progress routing, ordinary notifications, server requests, explicit cancellation, request-handle drop, timeout, transport failure, and exactly-once terminal settlement.

- [ ] **Step 2: Write subscription characterization tests**

Cover acknowledged subset, exclusive routing, exact URI filtering, invalid acknowledged filters, ID mismatch, lag terminal state, post-completion notification rejection, establishment drop/timeout cancellation, remote cancellation, and abrupt transport closure.

- [ ] **Step 3: Implement private `McpPeer` and `McpRequestHandle`**

Use separate pending and subscription maps, weak handle ownership, dedicated control/data channels, and one cancellation token. Drop/timeout must remove correlation and send protocol cancellation when admitted.

- [ ] **Step 4: Implement private `McpService`**

Own initialization/discovery, graceful close, transport join, terminal error precedence, and settlement of all pending operations. Do not connect `McpConnection` yet.

- [ ] **Step 5: Verify lifecycle parity**

```bash
cargo test -p pi-plugin-mcp peer::
cargo test -p pi-plugin-mcp subscription::
cargo test -p pi-plugin-mcp service::
cargo test -p pi-plugin-mcp client::request::tests
cargo test -p pi-plugin-mcp client::recovery_tests
cargo test -p pi-plugin-mcp supervisor::tests::refresh
```

- [ ] **Step 6: Run the mandatory graph-change gate and commit pi-owned lifecycle**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add plugins/features/pi-plugin-mcp/src/lib.rs plugins/features/pi-plugin-mcp/src/peer.rs plugins/features/pi-plugin-mcp/src/service.rs plugins/features/pi-plugin-mcp/src/subscription.rs
git commit -m "feat(pi-plugin-mcp): add pi-owned peer lifecycle"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit.

---

### Task 9: Build Pi-Owned MCP HTTP and Stdio Transports

**Files:**
- Create: `plugins/features/pi-plugin-mcp/src/transport/mod.rs`
- Create: `plugins/features/pi-plugin-mcp/src/transport/http.rs`
- Create: `plugins/features/pi-plugin-mcp/src/transport/stdio.rs`
- Create: `plugins/features/pi-plugin-mcp/src/transport/tests.rs`
- Create: `plugins/features/pi-plugin-mcp/src/http_client/backend.rs`
- Create: `plugins/features/pi-plugin-mcp/src/http_client/raw.rs`
- Modify: `plugins/features/pi-plugin-mcp/src/http_client.rs`
- Modify: `plugins/features/pi-plugin-mcp/src/http_client/post.rs`
- Modify: `plugins/features/pi-plugin-mcp/src/http_client/stream.rs`
- Modify: `plugins/features/pi-plugin-mcp/src/lib.rs`
- Characterize future replacements without switching them:
  - `plugins/features/pi-plugin-mcp/src/http_transport.rs`
  - `plugins/features/pi-plugin-mcp/src/auth.rs`
  - `plugins/features/pi-plugin-mcp/src/auth/refresh.rs`
  - `plugins/features/pi-plugin-mcp/src/client.rs`
- Add shared raw loopback fixtures under `plugins/features/pi-plugin-mcp/tests/support/`.

**Interfaces:**
- Consumes: `McpPeer`/`McpService`, protocol envelopes, canonical private HTTP request paths, OAuth leaf library.
- Produces: private `McpTransport` implementations tested side-by-side with current rmcp transports.

- [ ] **Step 0: Reconfirm transport/auth impact**

```bash
node .gitnexus/run.cjs impact HttpClient --direction upstream --repo .
node .gitnexus/run.cjs query 'MCP HTTP SSE stdio OAuth transport lifecycle' --repo .
rg -n 'StreamableHttp|TokioChildProcess|RunningService|HttpClient' plugins/features/pi-plugin-mcp
```

- [ ] **Step 1: Write HTTP ownership and ordering tests**

Freeze separate control/data admission, protocol/session headers, setup acknowledgement, response-tail ownership, common-stream replacement, auth refresh/replay, completion-error precedence, SSE limits, observer behavior, and cached-token-only DELETE cleanup.

- [ ] **Step 2: Write bounded stdio tests**

Cover 16 MiB line admission, exact framed writes, stderr capture, child termination, cancellation, join settlement, malformed JSON, EOF, and no detached child/process task.

- [ ] **Step 3: Extract a parallel byte-level HTTP backend, then implement the private HTTP transport**

Place a byte-only seam below both clients:

```rust
struct BytePostRequest {
    uri: Arc<str>,
    body: Arc<[u8]>,
    session: Option<Arc<str>>,
    token: Option<String>,
    headers: HashMap<HeaderName, HeaderValue>,
    max_event_bytes: usize,
}

enum BytePostResponse {
    Accepted(HttpMetadata),
    Json(BoundedHttpBody, HttpMetadata),
    Sse(HttpStream, HttpMetadata),
}

impl HttpBackend {
    async fn post_bytes(&self, request: &BytePostRequest)
        -> Result<BytePostResponse, HttpError>;
    async fn open_sse(&self, request: &ByteStreamRequest)
        -> Result<StreamResponse, HttpError>;
}
```

`BoundedHttpBody` is capped flat bytes, not a parsed JSON model. This preserves the old SDK adapter’s BOM/lossy-UTF-8 behavior until cutover while letting the new path perform strict `JsonDocument` validation itself. The byte backend owns status/content-type/header/body limits only and contains no rmcp model, correlation, `RequestControl`, or JSON parser. The existing SDK adapter may serialize its old `ClientJsonRpcMessage` once before calling the backend and decode bounded response bytes only after return; that compatibility projection stays exclusively on the old path until Task 11. The new pi-owned path passes `McpEnvelope` value bytes directly, validates returned bytes through the raw codec, and never converts through rmcp or `serde_json::Value`. Port current worker semantics on top of this seam; keep DELETE separate and bounded.

- [ ] **Step 4: Implement private stdio transport**

Own child stdin/stdout/stderr explicitly. Use bounded raw line reader and completed writes. Settle all channels and child wait exactly once on terminal state.

- [ ] **Step 5: Implement pi-owned OAuth/control models privately**

Retain `oauth2`, reqwest, SSE, and rustls leaf libraries. Replace rmcp error/state/model types in private modules while preserving credential files and refresh/replay budgets.

- [ ] **Step 6: Verify side-by-side parity and seam isolation**

```bash
cargo test -p pi-plugin-mcp transport::
cargo test -p pi-plugin-mcp http_client::raw::tests
cargo test -p pi-plugin-mcp http_transport::tests
cargo test -p pi-plugin-mcp auth::refresh
cargo test -p pi-plugin-mcp --test http_auth_handoff --test lifecycle_retry --test cleanup_trace --test resources
rg -n 'rmcp|serde_json::Value' plugins/features/pi-plugin-mcp/src/http_client/backend.rs plugins/features/pi-plugin-mcp/src/http_client/raw.rs plugins/features/pi-plugin-mcp/src/transport
```

Expected: the final `rg` prints no matches. Old adapter modules may still reference rmcp during Stage 2.

- [ ] **Step 7: Run the mandatory graph-change gate and commit private transports**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add plugins/features/pi-plugin-mcp/src/lib.rs plugins/features/pi-plugin-mcp/src/transport plugins/features/pi-plugin-mcp/src/http_client plugins/features/pi-plugin-mcp/src/http_client.rs plugins/features/pi-plugin-mcp/tests/support
git commit -m "feat(pi-plugin-mcp): add pi-owned transports"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit.

---

### Task 10: Build Private Codemode Raw Bridge and Store Transactions

**Files:**
- Create: `plugins/features/pi-plugin-codemode/src/raw_bridge.rs`
- Create: `plugins/features/pi-plugin-codemode/src/store/codec.rs`
- Create: `plugins/features/pi-plugin-codemode/src/store/transaction.rs`
- Restructure: `plugins/features/pi-plugin-codemode/src/store.rs` → `plugins/features/pi-plugin-codemode/src/store/mod.rs`
- Modify: `plugins/features/pi-plugin-codemode/src/lib.rs`
- Modify: `plugins/features/pi-plugin-codemode/src/vm.rs`
- Extend: `plugins/features/pi-plugin-codemode/src/tests.rs`
- Create: `scripts/check-raw-json-boundaries.sh`
- Create: `scripts/raw-json-value-allowlist.txt`

**Interfaces:**
- Consumes: QuickJS JSON strings, raw frame policies, and fixture session entries.
- Produces: private `CodemodeStore`, `StoreWrites`, legacy single-entry encoder, v2 base64 chunks/commit marker, and two-pass selected-branch replay. Production persistence remains on the old path until Task 11.

- [ ] **Step 0: Reconfirm codemode bridge/store impact**

```bash
node .gitnexus/run.cjs impact persist --direction upstream --repo .
node .gitnexus/run.cjs impact CodemodeTool --direction upstream --repo .
rg -n 'persist\(|load_store|StoreWrites|CodemodeTool' plugins/features/pi-plugin-codemode domains/coding/tests/integration/codemode.rs
```

Treat an UNKNOWN `persist` result as unresolved because the symbol name is generic; use the text inventory before editing.

- [ ] **Step 0a: Re-read the Pi codemode oracle**

Inspect `legacy/pi/packages/coding-agent/src/extensions/codemode/{tool,execute,worker}.ts` and existing Rust conformance tests. Record the UTF-16 limits, VM/output/deadline behavior, delete-before-set, last-write-wins, and selected-branch behavior before adding v2 persistence.

- [ ] **Step 1: Write reduced-policy transaction tests**

Add:

```rust
legacy_writes_keep_one_record_shape
v2_chunks_respect_logical_record_and_batch_limits
v2_supports_one_tombstone_key_larger_than_a_record
v2_replay_requires_one_commit_and_every_index
v2_replay_rejects_malformed_base64_and_length_mismatch
v2_replay_rejects_duplicates_conflicts_and_post_commit_chunks
branch_ending_before_commit_observes_no_transaction_writes
legacy_reader_treats_v2_records_as_no_ops
```

- [ ] **Step 2: Run and verify RED**

```bash
cargo test -p pi-plugin-codemode store::transaction
```

- [ ] **Step 3: Implement raw bridge request/reply capture**

Keep call/declaration heads typed and shallow. Capture arguments/replies as `JsonDocument`; remove no depth constants yet. Use injected reduced policies to verify 512/528/1,040 frame arithmetic.

- [ ] **Step 4: Implement legacy/v2 store codecs privately**

Preserve ordinary one-record `{set,delete}` bytes. For oversized logical writes, stream quartet-aligned base64 into ≤127 MiB chunk data, ≤128 MiB complete records, ≤704 MiB physical batch. Freeze the v2 records as `{version:2,transactionId,index,count,encoding:"base64",payload,set:{},delete:[]}` and the final marker as `{version:2,transactionId,count,logicalBytes,encodedBytes,commit:true,set:{},delete:[]}`. Replay validates the entire selected branch in pass one and applies valid commits in pass two, all deletes before all sets.

- [ ] **Step 5: Adapt the original regression fixture privately**

Prepare `raw_store_values_within_byte_budget_survive_selected_branch_reload_and_disk_resume`, retaining the same branch/reload/reopen sequence and using >513 levels without a host depth limit.

- [ ] **Step 6: Verify private codecs**

```bash
cargo test -p pi-plugin-codemode store::
cargo test -p pi-plugin-codemode raw_bridge::
cargo test -p pi-plugin-codemode --test legacy_conformance
```

- [ ] **Step 6a: Install the pre-cutover arbitrary-JSON boundary audit**

Create a source audit with three modes:

```text
--report   inventory every Value/raw/rmcp contract without gating the Stage 2 baseline
--abi37    reject arbitrary-JSON Value fields, generic raw→Value bridges, and rmcp model/peer/service/transport ownership in production MCP source
--final    additionally reject fixed-depth compatibility symbols, global JSON depth constants, production rmcp dependency, and unallowlisted Value uses
```

The reviewed allowlist contains only trusted finite shallow schemas/tests; migration targets are never allowlisted. `--abi37` explicitly covers `ToolCall.arguments`, `ToolResult` open fields, sampling/compatibility metadata, model-operation metadata, custom-event payloads, session/custom/unknown fields, provider payloads/hooks, RPC/MCP frames, and codemode bridge/store values. Run the baseline inventory now:

```bash
scripts/check-raw-json-boundaries.sh --report
```

Expected: it reports every Task 11 migration target, including `crates/pi-core/src/{model,model_operations}.rs` and `crates/pi-plugin/src/plugin/capabilities/surface.rs`. Mark the script executable (`chmod +x scripts/check-raw-json-boundaries.sh`) before staging it.

- [ ] **Step 7: Run the Stage 2 aggregate gate, mandatory graph-change gate, and commit codemode preparation**

```bash
cargo check --workspace --all-targets
cargo clippy -p pi-core -p pi-plugin -p pi-js-plugin -p pi-session -p pi-provider -p pi-rpc -p pi-plugin-mcp -p pi-plugin-codemode --all-targets -- -D warnings
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add plugins/features/pi-plugin-codemode scripts/check-raw-json-boundaries.sh scripts/raw-json-value-allowlist.txt
git commit -m "feat(pi-plugin-codemode): prepare raw bridge and store codecs"
```

Reject partial/truncated output and review every reported HIGH/CRITICAL path before commit. This is the Stage 2 aggregate compile gate; public contracts must still match the baseline.

---

### Task 11: Perform the Atomic ABI-37 Workspace Cutover

> This task is intentionally one compatibility atom. Do not commit, publish a review checkpoint, or hand off a partially migrated ABI. All substeps remain uncommitted until the whole workspace compiles and the listed gates pass.

**Files:**
- Modify public raw layouts in:
  - `crates/pi-core/src/message/mod.rs`
  - `crates/pi-core/src/tool.rs`
  - `crates/pi-core/src/events.rs`
  - `crates/pi-core/src/stream.rs`
  - `crates/pi-core/src/model.rs`
  - `crates/pi-core/src/model_operations.rs`
  - `crates/pi-core/src/session/wire/mod.rs`
  - `crates/pi-core/src/lib.rs`
  - `crates/pi-plugin/src/tool.rs`
  - `crates/pi-plugin/src/provider.rs`
  - `crates/pi-plugin/src/plugin/agent.rs`
  - `crates/pi-plugin/src/plugin/provider.rs`
  - `crates/pi-plugin/src/plugin/session.rs`
  - `crates/pi-plugin/src/plugin/boundary.rs`
  - `crates/pi-plugin/src/plugin/capabilities/session.rs`
  - `crates/pi-plugin/src/plugin/capabilities/models.rs`
  - `crates/pi-plugin/src/plugin/capabilities/surface.rs`
  - `crates/pi-plugin/src/prompt.rs`
  - `crates/pi-plugin/src/native.rs`
  - `crates/pi-plugin/src/lib.rs`
- Modify scheduler/runtime/session ownership in:
  - `crates/pi-agent/src/stream_assembler.rs`
  - `crates/pi-agent/src/tool_scheduler.rs`
  - `crates/pi-agent/src/tool_scheduler/nested.rs`
  - `crates/pi-agent/src/event_dispatcher.rs`
  - `crates/pi-session/src/history/journal/{jsonl,writer,repo,state,reducer,transcript}.rs`
  - `crates/pi-session/src/history/{types,projection,system_snapshot}.rs`
  - `crates/pi-session/src/runtime/{context,recovery,views}.rs`
  - `crates/pi-session/src/plugin/session.rs`
  - `plugins/features/pi-plugin-session-transfer/src/{export,import}.rs`
- Switch byte bridges/adapters in:
  - `crates/pi-js-plugin/src/{lib,context,raw_protocol}.rs`
  - `bindings/pi-napi/src/{lib,raw_protocol}.rs`
  - `packages/pi/src/{extension-protocol,extension-host}.ts`
  - `crates/pi-provider/src/{transport,raw_payload}.rs`
  - `crates/pi-rpc/src/{rpc,ui,output,json_wire,events,raw_frame}.rs`
  - `plugins/features/pi-plugin-mcp/src/**`
  - `plugins/features/pi-plugin-codemode/src/**`
- Migrate every current first-party Tool implementation in:
  - `plugins/tools/pi-plugin-{bash,edit,find,grep,hashline-edit,ls,powershell,read,write}/src/lib.rs`
  - `plugins/features/pi-plugin-{codemode,mcp,memory-hermes,subagents,tool-search}/src/*.rs`
  - `plugins/features/pi-plugin-schedule/src/interface.rs`
  - `crates/pi-test-support/src/lib.rs`
  - `crates/pi-eval/src/submission.rs`
  - `apps/pi-eval/src/catalog.rs`
  - `examples/order-agent/src/main.rs`
- Migrate every current provider transport implementation in:
  - `crates/pi-provider/src/transport.rs`
  - `domains/coding/src/builtin_providers.rs`
  - `plugins/providers/pi-plugin-{gateways,mistral,models,bedrock,google,openrouter,openai,azure-openai,anthropic,copilot}/src/**/*.rs`
- Update in-tree Tool/transport implementations and visible projections in:
  - `crates/pi-runtime/src/{lib,prompt}.rs`
  - `crates/pi-sdk/tests/domain_sessions.rs`
  - `crates/pi-acp/src/lib.rs`
  - `crates/pi-eval/src/{model,submission}.rs`
  - `apps/pi-cli/src/{lib,auth,output,mcp_commands,tui}.rs`
  - `apps/pi-cli/src/tui/{view,extensions/transcript}.rs`
  - `domains/coding/src/{config,generation,prompt,credentials}.rs`
  - test/bench/example fixtures surfaced by `rg -l 'impl .*Tool for|impl .*HttpTransport for'`.
- Modify the audit and architecture/native ABI docs within the atom:
  - `scripts/check-raw-json-boundaries.sh`
  - `scripts/raw-json-value-allowlist.txt`
  - `docs/architecture.md`
  - `crates/pi-plugin/docs/native.md`
- Update native loader/tests:
  - `crates/pi-plugin-manager/src/loader/mod.rs`
  - `crates/pi-plugin-manager/tests/**`
  - `crates/pi-plugin/tests/native_fingerprint_source.rs`

**Interfaces:**
- Consumes: every private codec/runtime from Tasks 1–10.
- Produces: canonical public raw contracts, ABI 37, production raw session/provider/RPC/MCP/codemode paths, and a compiling workspace with no arbitrary-JSON DOM bridge.

- [ ] **Step 0: Freeze the complete ABI-37 migration inventory before changing layouts**

```bash
scripts/check-raw-json-boundaries.sh --report
```

Reconcile every reported arbitrary-JSON contract with a Task 11 file/step. The allowlist may contain only reviewed shallow finite DTO/config/test uses; do not allowlist a migration target to make this inventory smaller.

- [ ] **Step 1: Reconfirm all CRITICAL/HIGH impact gates**

```bash
node .gitnexus/run.cjs impact Tool --direction upstream --repo .
node .gitnexus/run.cjs impact semantically_equal_with_max_depth --direction upstream --repo .
node .gitnexus/run.cjs impact HttpTransport --direction upstream --repo .
node .gitnexus/run.cjs impact handle_line --direction upstream --repo .
rg -l 'impl([^\n]*)Tool for|impl([^\n]*)HttpTransport for' --glob '*.rs'
```

Stop if an affected production subsystem is not listed above. For every Step 2–11 subsystem below, first adapt/add the named focused regression and observe its expected compile/test failure, then implement until the local checkpoint passes. Do not commit between checkpoints.

- [ ] **Step 2: Change core raw fields and explicit wire/equality APIs**

Replace arbitrary `Value` fields listed by the spec with `JsonDocument`, including tool schemas/arguments/results/updates, sampling/compatibility/model-operation metadata, custom messages/details, diagnostics, deferred data, session custom/summary/compaction fields, unknown extensions, provider metadata, and custom event payloads. Remove invalid derives and route wire encoding/comparison through Tasks 2–4.

No-commit checkpoint:

```bash
cargo check -p pi-core --all-targets
cargo test -p pi-core
```

- [ ] **Step 3: Change Tool/Plugin contracts and bump ABI 36 → 37 immediately**

Add `ToolJsonBudgetClass`, `ToolInvocationJsonPolicy`, raw Tool/NestedToolExecutor/event/patch signatures, and freeze the host-error contracts:

```rust
impl ToolUpdateSink {
    pub fn send(&self, update: ToolUpdate) -> Result<(), ToolError>;
}

impl PluginDriver {
    pub async fn tool_result(/* existing context arguments */)
        -> Result<ToolResult, PluginError>;
}
```

Individual plugin hook failures remain recorded/fail-open as today; only host-side raw patch/frame budget or construction failures escape the driver. Add structured `Json`/closed-channel variants rather than matching formatted strings. Bump `NATIVE_PLUGIN_ABI_VERSION` in the same uncommitted changeset. Keep constructor symbol names; descriptor/ABI/fingerprint rejection must occur before symbol lookup. Update `crates/pi-plugin/docs/native.md` in this step so the public ABI documentation never describes ABI 36 alongside the new layouts.

No-commit checkpoint:

```bash
cargo check -p pi-plugin --all-targets
cargo test -p pi-plugin --test tool_result_patch --test session_shared_values --test native_fingerprint_source
cargo test -p pi-plugin-manager rejects_older_abis_before_loading_a_constructor
```

- [ ] **Step 4: Preserve scheduler ordering while propagating invocation policy**

Standard provider/model calls use 64/128 MiB policy. `Tool::nested_tool_json_budget_class()` defaults to Standard; codemode returns CodemodeNested. Carry the host policy through preparation, validation, hook events, execution, updates, result hooks, nested projection, and bridge settlement without lower-policy re-admission. Keep original args on start/update observers, prepared args at `tool_call`, replacement args at execution/result hooks, and no second semantic validation. Add `deep_tool_arguments_cross_provider_prepare_hooks_execute_persist_resume_and_replay` plus a hook-replacement case that proves there is no hidden DOM conversion or second validation.

No-commit checkpoint:

```bash
cargo check -p pi-agent --all-targets
cargo test -p pi-agent tool_scheduler
cargo test -p pi-agent --test tool_declarations
```

- [ ] **Step 5: Switch JavaScript/NAPI/Node bridge to bytes**

Use Buffer/`Uint8Array` in both directions. Construct raw frames once, parse returned bytes directly, preserve undefined versus null, and retain hook snapshot timing.

No-commit checkpoint:

```bash
cargo check -p pi-js-plugin --all-targets
cargo test -p pi-js-plugin
cd packages/pi && npm run check && npm test
cd ../..
```

- [ ] **Step 6: Switch session JSONL and shared identity paths**

Use streamed 1 MiB header, 128 MiB record, and 4 GiB file policies. Pre-encode/budget a new header before opening its destination; include the header plus staged mutations in materialization accounting; bound repository/transfer first-line inspection; validate v4 import while copying instead of copying first; stream-copy the accepted prefix during tail repair; and preflight every recovery/batch record plus its complete aggregate before the first append. Retain raw outer records and unknown fields. Add deterministic `unknown_extensions_survive_resume_fork_context_edit_compaction_export_import_and_provider_projection` coverage. Preserve `syntax || eof` final-tail repair exactly. Stream fork/import/export. Replace reducer equality with one shared budget per reduction. Ensure snapshots consume `SharedSessionRecord` rather than rebuilding detached values.

No-commit checkpoint:

```bash
cargo check -p pi-session --all-targets
cargo test -p pi-session --lib history::journal::jsonl::tests
cargo test -p pi-session --test shared_journal_ownership --test transcript
cargo test -p pi-plugin-session-transfer export::tests
```

- [ ] **Step 7: Expose and use atomic custom-entry batches**

Add the approved interface verbatim through `SessionContextAccess`, `PiPluginContext`, `AgentSession::append_custom_records_from_plugin`, and `SessionStore::append_batch_records`:

```rust
pub struct CustomEntryInput {
    pub custom_type: String,
    pub data: Option<JsonDocument>,
}

impl SessionContext {
    pub fn append_entries(
        &self,
        entries: Vec<CustomEntryInput>,
    ) -> PluginContextResult<Vec<String>>;
}
```

Validate/encode/persist the whole batch, update state, then publish all events synchronously in record order. Preserve OPEN/SHUTTING_DOWN allowance and lazy materialization. Empty input is a no-op. Add `append_entries_returns_ids_in_record_order`, `append_entries_persists_the_complete_batch_before_the_first_event`, `failed_batch_sync_publishes_no_events_and_keeps_live_state_unchanged`, `empty_append_entries_is_a_no_op`, and `session_snapshot_preserves_the_canonical_record_handle` before connecting codemode.

No-commit checkpoint:

```bash
cargo test -p pi-session --test plugin_context
cargo test -p pi-plugin --test session_shared_values
```

- [ ] **Step 8: Switch provider and RPC production paths**

Change `HttpTransport::post_json` to `&ProviderPayload`, send bytes exactly once, and migrate every implementation/hook. Preserve provider header precedence, retry/authentication, SSE/WebSocket limits, request hooks, cancellation, reasoning/encrypted replay, and completion fences. Switch RPC to bounded input frames and completed output frames; preserve command execution → frame construction → publication barrier → enqueue ordering, provenance/filtering, and synchronous observer acknowledgement.

No-commit checkpoint:

```bash
cargo check -p pi-provider -p pi-rpc --all-targets
cargo test -p pi-provider
cargo test -p pi-rpc
cargo test -p pi-plugin-openai --test responses_requests --test responses_history
```

- [ ] **Step 9: Switch MCP ownership to pi-owned runtime**

Connect `McpConnection`/supervisor/discovery to Tasks 7–9. Replace rmcp models/errors/auth state/service/peer/transports/subscriptions with pi-owned equivalents. Preserve HTTP/auth/recovery/cleanup behavior and stdio lifecycle. Keep rmcp only in differential fixtures until Task 12.

No-commit checkpoint:

```bash
cargo check -p pi-plugin-mcp --all-targets
cargo test -p pi-plugin-mcp
if rg -n 'rmcp::|RunningService|ServiceExt|StreamableHttpClientTransport' plugins/features/pi-plugin-mcp/src --glob '!**/tests.rs' --glob '!**/tests/**'; then exit 1; fi
```

- [ ] **Step 10: Switch codemode bridge and durable store**

Use raw arguments/results/store values. Keep outer codemode result under the standard durable 128 MiB result policy. Use the legacy one-entry fast path when it fits; otherwise append all v2 base64 chunks plus commit marker in one atomic batch. Enable two-pass selected-branch replay and the renamed deep reload/reopen regression.

No-commit checkpoint:

```bash
cargo check -p pi-plugin-codemode --all-targets
cargo test -p pi-plugin-codemode
cargo test -p pi-coding --test integration codemode::raw_store_values_within_byte_budget_survive_selected_branch_reload_and_disk_resume -- --exact
```

- [ ] **Step 11: Migrate all first-party callers and test implementations**

Use explicit shallow decoders for known tool schemas and arguments; use raw insertion for open-ended fields. Provide an ergonomic validated raw-literal helper for static first-party schemas. Do not add generic raw→Value conversion. Re-run the `rg -l` manifests until every implementation compiles. Update `docs/architecture.md` now with the canonical raw ownership, policies, shared journal identity, ABI 37, pi-owned MCP lifecycle, and preserved product ordering; Task 12 only documents final dependency/compatibility cleanup.

No-commit checkpoint:

```bash
cargo check --workspace --all-targets
cargo check -p pi-napi --all-targets
cd packages/pi && npm run check && npm test
cd ../..
scripts/check-raw-json-boundaries.sh --abi37
```

- [ ] **Step 12: Run the blocking ABI-37 audit, atomic compile, and focused regression matrix**

```bash
scripts/check-raw-json-boundaries.sh --abi37
cargo check --workspace --all-targets
cargo test -p pi-core
cargo test -p pi-plugin --test tool_result_patch --test session_shared_values --test native_fingerprint_source
cargo test -p pi-agent
cargo test -p pi-session --test shared_journal_ownership --test plugin_context --test transcript
cargo test -p pi-provider
cargo test -p pi-rpc
cargo test -p pi-plugin-mcp
cargo test -p pi-plugin-codemode
cargo test -p pi-coding --test integration codemode::raw_store_values_within_byte_budget_survive_selected_branch_reload_and_disk_resume
cargo test -p pi-coding --test integration mcp_
cargo test -p pi-plugin-manager rejects_older_abis_before_loading_a_constructor
cd packages/pi && npm run check && npm test
```

Expected: the audit proves no arbitrary public/durable/external contract uses `serde_json::Value`, no generic raw→Value bridge exists, and no production MCP source retains rmcp model/peer/service/transport/correlation/cancellation/subscription/framing ownership. All tests pass, and no ABI-36 fixture reaches a constructor.

- [ ] **Step 13: Run full compatibility-atom gates**

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
git diff --check
node .gitnexus/run.cjs detect-changes --scope all --repo .
```

Any partial/truncated graph result or HIGH/CRITICAL impact outside the reviewed atom blocks commit.

- [ ] **Step 14: Commit the entire atom once**

```bash
git add Cargo.toml Cargo.lock crates apps domains plugins bindings packages examples scripts docs/architecture.md crates/pi-plugin/docs/native.md
git commit -m "refactor: adopt depth-independent raw JSON contracts"
```

---

### Task 12: Remove Fixed-Depth and Third-Party Compatibility Paths

**Files:**
- Remove compatibility code from: `crates/pi-core/src/json/compat.rs`
- Modify: `Cargo.toml`, `Cargo.lock`, `crates/pi-core/Cargo.toml`
- Modify: `plugins/features/pi-plugin-mcp/Cargo.toml`
- Modify: `crates/pi-provider/Cargo.toml`
- Modify: `scripts/check-raw-json-boundaries.sh`
- Modify: `scripts/raw-json-value-allowlist.txt`
- Add: `fuzz/Cargo.toml`
- Add: `fuzz/fuzz_targets/raw_json.rs`
- Modify: `crates/pi-bench/Cargo.toml`
- Add: `crates/pi-bench/benches/raw_json.rs`
- Modify: `docs/architecture.md`
- Modify: `docs/mcp-module-simplification.md`
- Modify: `crates/pi-plugin/docs/native.md`
- Audit all Rust files reported by the static script.

**Interfaces:**
- Consumes: green ABI-37 workspace from Task 11.
- Produces: no fixed-depth arbitrary JSON helpers, no production rmcp ownership, no Struson adapter features, and an explicit allowlist of trusted shallow `serde_json::Value` uses.

- [ ] **Step 0: Reconfirm callers before deleting compatibility symbols**

```bash
node .gitnexus/run.cjs impact clone_with_max_depth --direction upstream --repo .
node .gitnexus/run.cjs impact semantically_equal_with_max_depth --direction upstream --repo .
rg -n 'clone_with_max_depth|to_value_with_max_depth|from_.*_with_max_depth|semantically_equal_with_max_depth|_JSON_MAX_DEPTH' crates plugins apps domains
```

Deletion is blocked until the graph and text inventories both show only the compatibility implementation/tests targeted by this task.

- [ ] **Step 1: Extend the existing audit to its failing final mode**

The `--final` mode must reject production uses of:

```text
clone_with_max_depth
to_value_with_max_depth
from_*_with_max_depth
semantically_equal_with_max_depth
*_JSON_MAX_DEPTH
rmcp (under pi-plugin-mcp production src/Cargo dependencies)
serde_json::Value at declared arbitrary-JSON contract fields
```

Maintain a reviewed path/symbol allowlist only for trusted shallow config/control schemas and tests.

- [ ] **Step 2: Remove compatibility helpers and dependencies**

Remove `serde_stacker` when no shallow typed route needs it. Remove obsolete `serde_json` depth features. Remove rmcp production/dev dependencies after converting fixtures to the shared raw loopback server. Remove now-unreachable lock packages. Remove reqwest `json` features where byte bodies replaced `.json()`.

- [ ] **Step 3: Run dependency and source audits**

```bash
scripts/check-raw-json-boundaries.sh --final
cargo tree -p pi-core -e features -i struson
if cargo tree --prefix none | grep -q '^rmcp '; then echo 'rmcp remains' >&2; exit 1; fi
rg -n 'serde_json::Value|\bValue\b' crates plugins apps domains bindings examples --glob '*.rs'
```

Expected: Struson has no adapter features; rmcp is absent; every remaining Value use is allowlisted and shallow.

- [ ] **Step 4: Add adversarial fuzz and benchmark coverage**

Add a `cargo-fuzz` target for validation, iterative traversal, occurrence-aware edits, duplicate names, malformed deep input, and round-trip raw insertion. Seed it from the golden fixtures and keep the fuzz crate outside normal workspace membership. Add `pi-bench` cases for bytes copied, peak retained source bytes, validation/traversal, replay/fork, scheduler handoffs, provider construction, MCP dispatch, and codemode load.

`cargo-fuzz` is a documented CI/toolchain prerequisite for this gate; do not install it ad hoc inside an implementation turn. Run bounded smoke evidence in the prepared toolchain:

```bash
cargo fuzz run raw_json -- -runs=10000
PI_BENCH_ITERATIONS=5 cargo bench -p pi-bench --bench raw_json
```

Record benchmark output as evidence, not as a hard timing gate; correctness and allocation/byte-count assertions remain tests.

- [ ] **Step 5: Update architecture and migration documentation**

Refine the architecture/native/MCP documents only for final dependency removal, the audited shallow-Value allowlist, fuzz/benchmark evidence, and deliberate older-reader v2 no-op behavior. The canonical raw ownership, resource policies, ordering, ABI 37, and pi-owned MCP lifecycle were already documented inside Task 11’s atom. Mark superseded fixed-depth and rmcp-retention claims historical rather than deleting them.

- [ ] **Step 6: Run final workspace verification**

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cd packages/pi && npm run check && npm test
cd ../..
git diff --check
node .gitnexus/run.cjs detect-changes --scope all --repo .
```

Expected: all commands pass; graph output is complete/non-truncated.

- [ ] **Step 7: Commit cleanup**

```bash
git add Cargo.toml Cargo.lock crates plugins apps domains bindings packages examples scripts docs
git commit -m "chore: remove recursive JSON compatibility paths"
```

---

### Task 13: Evaluate and, If Justified, Extract a `pi-json` Crate

This is an autonomous architecture gate. Do not ask for an additional product decision: apply the scorecard below after Task 12, record the evidence, and implement the extraction only when every hard criterion passes. A no-go decision is a valid result, but it must be evidence-based and committed as an architecture evaluation.

**Files (always):**
- Create: `docs/research/pi-json-crate-evaluation.md`
- Modify: `docs/architecture.md`

**Files (only after a GO decision):**
- Create: `crates/pi-json/Cargo.toml`
- Move the canonical raw implementation from: `crates/pi-core/src/json/**`
- Create or modify: `crates/pi-json/src/**`
- Move foundational raw-JSON tests from: `crates/pi-core/tests/json_*.rs`
- Create or modify: `crates/pi-json/tests/**`
- Modify: `Cargo.toml`, `Cargo.lock`, `crates/pi-core/Cargo.toml`, `crates/pi-core/src/lib.rs`
- Modify only the direct consumers whose dependency edge becomes narrower: their `Cargo.toml` files and `pi_core::json` imports
- Modify: `fuzz/Cargo.toml`, `fuzz/fuzz_targets/raw_json.rs`
- Modify: `crates/pi-bench/Cargo.toml`, `crates/pi-bench/benches/raw_json.rs`
- Modify: `scripts/check-raw-json-boundaries.sh`

**Interfaces:**
- Consumes: the green, compatibility-clean raw JSON implementation from Task 12.
- Produces on GO: a domain-neutral `pi-json` deep module that exclusively owns `JsonDocument`, fragments/cursors, budgets/errors, writer/editor/JSONL/equality, and the private Struson backend. `pi-core` may retain a deliberate source-compatibility re-export, but must not retain implementation or parser-policy ownership.
- Produces on NO-GO: a committed evaluation explaining why `pi-core::json` remains the deeper and more stable boundary; no crate scaffolding or speculative dependency churn.

- [ ] **Step 0: Measure the current boundary before choosing**

Run graph analysis before any Rust move and preserve HIGH/CRITICAL/UNKNOWN warnings:

```bash
node .gitnexus/run.cjs context JsonDocument --repo .
node .gitnexus/run.cjs impact JsonDocument --direction upstream --repo .
node .gitnexus/run.cjs impact JsonWriter --direction upstream --repo .
node .gitnexus/run.cjs query 'raw JSON validation traversal persistence provider plugin RPC MCP codemode ownership' --repo .
rg -n 'pi_core::json|crate::json|JsonDocument|JsonBudget|JsonWriter|JsonEditor' crates plugins apps domains bindings examples --glob '*.rs'
cargo tree -p pi-core -e normal
cargo tree -i pi-core -e normal
cargo tree -i struson -e features
```

Also inspect imports inside the entire JSON implementation. Classify each dependency as standard-library, parser/serialization backend, or product/domain coupling. Record consumer crates, dependency cycles that an extraction would create, parser-feature ownership, test/fuzz/benchmark ownership, and whether any candidate consumer can depend on `pi-json` without otherwise requiring `pi-core`.

- [ ] **Step 1: Write the decision scorecard and select GO or NO-GO**

Write `docs/research/pi-json-crate-evaluation.md` with all evidence and both considered designs: retain a deep `pi-core::json` module, or extract a deep foundational `pi-json` crate. Select **GO** only if every hard criterion is true:

1. the implementation is domain-neutral and does not depend on `pi-core` product/session/message/model types;
2. `pi-json` can sit below `pi-core` and every consumer without a dependency cycle or an upward dependency;
3. one cohesive public surface owns validation, traversal, editing, equality, writing, JSONL framing, stable errors, and resource budgets—no parser-specific type or generic raw→`Value` bridge escapes;
4. Struson and arbitrary-JSON policy become more isolated, with exactly one implementation owner rather than duplicated wrappers;
5. at least three independently reusable workspace boundaries consume the abstraction, and at least one direct dependency edge or feature set becomes materially narrower;
6. migration preserves exact bytes, resource/deadline accounting, 64 KiB-stack deep behavior, Pi v4 wire/lifecycle ordering, ABI 37, and all Task 12 audits without a semantic depth cap;
7. the extraction does not require a second authoritative representation, a permanent compatibility implementation, or public API growth unrelated to raw JSON.

Choose **NO-GO** if any criterion fails. State the failed criterion, why a crate would be shallower or merely organizational, and what measurable future change would justify reevaluation. Do not create `crates/pi-json` on NO-GO.

- [ ] **Step 2: Commit a NO-GO decision, or verify RED for the GO extraction**

For **NO-GO**, update `docs/architecture.md` with the retained ownership boundary, run the documentation gates in Step 6, and proceed directly to Step 7.

For **GO**, first add dependency-contract tests that fail until:

- `pi-json` owns the only Struson dependency and enables no `serde` or `simple-api` feature;
- foundational raw-JSON lifecycle tests compile against `pi_json`, not `pi_core`;
- `pi-json` has no dependency on `pi-core` or any product/domain/plugin crate;
- the 100,000-level validation/traversal/edit/equality/write/final-drop suite still passes on a 64 KiB stack;
- the final boundary audit accepts the new canonical crate and rejects duplicate implementation under `pi-core`.

Capture genuine RED before moving implementation.

- [ ] **Step 3: On GO, move the deep module without redesigning it**

Use `git mv` for implementation and foundational tests so history remains traceable. Make `pi-json` the sole implementation owner. Preserve existing symbol names and semantics; this task is a package-boundary extraction, not a parser, policy, wire, ABI, or lifecycle redesign.

If source compatibility is required, keep only a documented `pi-core::json` re-export of `pi_json`; no implementation files, backend dependencies, duplicate tests, policy constants, or compatibility conversions may remain in `pi-core`. Migrate consumers directly only when doing so removes an otherwise-unneeded `pi-core` dependency or materially narrows enabled features. Do not churn imports solely to advertise the new crate.

- [ ] **Step 4: On GO, re-home tooling and prove dependency isolation**

Point fuzzing and raw-JSON benchmarks at `pi-json`. Update the boundary script so the canonical implementation location, parser dependency, and re-export policy are machine-checked.

```bash
cargo test -p pi-json
cargo check -p pi-json --all-targets
cargo clippy -p pi-json --all-targets -- -D warnings
cargo tree -p pi-json -e features
cargo tree -i struson -e features
scripts/check-raw-json-boundaries.sh --final
```

Expected: no `pi-core` edge from `pi-json`; Struson is reachable only through `pi-json` with exactly `default-features = false`; no second implementation or generic raw→`Value` path exists.

- [ ] **Step 5: On GO, rerun behavioral and compatibility evidence**

```bash
cargo test -p pi-core
cargo test -p pi-session
cargo test -p pi-plugin
cargo test -p pi-provider
cargo test -p pi-rpc
cargo test -p pi-plugin-mcp
cargo test -p pi-plugin-codemode
cargo test -p pi-coding --test integration raw_store_values_within_byte_budget_survive_selected_branch_reload_and_disk_resume
cargo fuzz run raw_json -- -runs=10000
PI_BENCH_ITERATIONS=5 cargo bench -p pi-bench --bench raw_json
```

All correctness and allocation/byte-count assertions must pass. Benchmark timing is evidence rather than a hard threshold, but regressions in bytes copied or peak retained source bytes block the extraction.

- [ ] **Step 6: Run final gates for either decision**

For a documentation-only NO-GO, run `cargo fmt --all -- --check`, documentation link/path checks, `git diff --check`, and the complete graph gate. For GO, run the full workspace gates:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cd packages/pi && npm run check && npm test
cd ../..
git diff --check
node .gitnexus/run.cjs detect-changes --scope all --repo .
```

A partial/truncated graph result, new dependency cycle, unreviewed HIGH/CRITICAL path, wire/ABI change, or regression in a Task 12 audit blocks a GO commit.

- [ ] **Step 7: Commit the evaluated decision**

For **GO**:

```bash
git add Cargo.toml Cargo.lock crates/pi-json crates/pi-core crates/pi-bench fuzz scripts docs
# Add only direct-consumer manifests/imports justified by the evaluation.
git commit -m "refactor: extract depth-independent JSON foundation"
```

For **NO-GO**:

```bash
git add docs/research/pi-json-crate-evaluation.md docs/architecture.md
git commit -m "docs: evaluate pi-json crate boundary"
```
