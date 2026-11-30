# Depth-independent raw JSON architecture

**Date:** 2026-11-28
**Status:** Approved for implementation
**Selected approach:** One raw document module with iterative borrowed views and writers, surfaced to product code through capability-specific wrappers.

## Intent

Replace fixed JSON nesting-depth policy and recursively owned `serde_json::Value` at generic Pi wire seams with a raw-first representation whose resource policy is expressed in bytes, output bytes, deterministic work, and cooperative deadlines.

Any syntactically valid JSON document that fits the owning boundary's explicit resource budget must be accepted without consuming one native call frame per JSON nesting level during validation, retention, traversal, rewriting, serialization, cloning, or final-owner destruction.

The change is immediate and supersedes the unfinished external-adapter phase of the shared-journal plan. It does not discard the useful ownership work already completed: immutable shared session entries, records, messages, snapshots, mutations, queries, forks, and events remain shared. The representation carried by those shared handles changes from recursive JSON trees to validated raw documents.

This is a deliberate Rust architecture change governed by current contracts only. `legacy/pi` is a local oracle for current behavior and capability. The implementation targets the current Pi v4 JSONL schema, MCP protocol `2026-07-28` with `server/discover`, private OAuth credential document version 1, Codemode transaction format 1, native ABI 37, and the current plugin, RPC, provider, and tool behavior. Previous formats and protocols do not impose migration, dual-read/write, downgrade, fallback-lifecycle, or byte-compatibility requirements.

## Why the current approach is insufficient

The current branch fixes the reproduced depth-512 stack overflow by:

- sharing immutable session payload and record allocations;
- routing required owned copies through `serde_stacker`;
- imposing finite `*_JSON_MAX_DEPTH` admission checks;
- implementing iterative equality over already-materialized `Value` trees.

That design solves the accepted depth-512 failure, but it does not make JSON lifecycle depth-independent:

- `serde_json::Value` still recursively owns arrays and objects;
- a final unique owner can recursively drop a deep tree;
- generic clone, serialization, debug, display, and adapter conversions remain hazards;
- every new `Value` seam needs another bounded compatibility adapter;
- independent fixed depth constants reject valid documents even when their byte and memory footprint is acceptable;
- third-party adapters such as MCP can silently reintroduce recursive ownership.

The product should instead make arbitrary JSON opaque by default and materialize only known, explicitly shallow schemas.

## Goals

- Remove independent semantic nesting limits from generic JSON transport and persistence seams.
- Store arbitrary JSON as shared validated raw bytes or shared validated ranges.
- Keep validation, inspection, transformation, serialization, clone, and final drop native-stack independent with respect to JSON nesting.
- Preserve exact bytes for untouched raw fragments, including unknown fields, member order, duplicate members, escapes, whitespace, and number lexemes.
- Keep known scalar fields and deliberately shallow typed envelopes ergonomic.
- Preserve Tasks 1–4 shared ownership, mutation ordering, fork rules, lazy persistence, recovery behavior, observer ordering, cancellation, and replay-source detachment.
- Give tools, providers, plugins, RPC, MCP, codemode, and session storage one auditable raw JSON seam.
- Hide pre-1.0 parser/writer dependencies behind a small foundational interface.
- Make input bytes, output bytes, work, and deadline policy explicit at every untrusted ingress.
- Keep tool- or protocol-specific semantic validation distinct from transport syntax acceptance.
- Remove obsolete format, protocol, credential, lifecycle, and native-ABI implementation paths once the current contracts are live.

## Non-goals

- Accepting unlimited bytes, memory, time, array length, object members, or output.
- Providing a hard allocator quota inside the current process. Strict resident-memory isolation remains a worker/process concern.
- Replacing ordinary typed Serde for trusted, intrinsically shallow configuration documents.
- Giving arbitrary JSON a convenient mutable DOM interface.
- Preserving Rust source compatibility for interfaces whose current `Value` signatures force recursive ownership.
- Guaranteeing byte-for-byte preservation for a container that is semantically rewritten. Unchanged transferred fragments remain byte-identical.
- Making QuickJS, provider SDKs, external MCP servers, or tool-specific typed decoders accept arbitrary nesting. Their failures are separate semantic/runtime boundaries.
- Exposing Struson or `serde_json::RawValue` as product interfaces.
- Reading, writing, migrating, or downgrading formats that are outside the current contracts named above.

## Anti-goals

The migration is considered a failure if it:

- keeps a generic `RawJson -> Value` escape hatch;
- wraps `Value` in `Arc` while retaining recursive final drop;
- moves fixed depth constants into differently named global policy;
- uses Struson's Serde adapter for arbitrary subtrees;
- stores raw JSON and a recursive DOM as two authoritative persistent representations;
- preserves MCP, tool, provider, plugin, RPC, or codemode `Value` seams by silently materializing raw documents at adapters;
- changes session/event ordering or Pi wire behavior as an incidental side effect;
- introduces parser-specific types throughout the workspace.

## Constraints

- `pi-core` owns foundational raw JSON values and stable error vocabulary.
- Dependencies point inward; Struson is a private `pi-core` implementation dependency.
- `pi-session` owns JSONL record policy, torn-tail recovery, mutation semantics, and persistence/event ordering.
- `pi-plugin` owns tool/provider/plugin contracts, not JSON parser policy.
- Terminal presentation remains in `apps/pi-cli`.
- Native plugins are exact-build/version-locked; the contract change must bump native compatibility rather than add a recursive compatibility shim.
- Native ABI 37 and descriptor v1 are the only current native contracts. Constructor type aliases and exported symbols use V37 names, and a mismatch is rejected before constructor resolution.
- Unknown agent-message wire extensions must survive replay, fork, export, import, context edit, provider projection, and disk reopen.
- The MCP migration is incomplete while arbitrary schemas, arguments, results, or `error.data` are retained as `rmcp`/`serde_json::Value`.
- MCP accepts only protocol `2026-07-28` and uses `server/discover` as its setup/discovery lifecycle. It has no `initialize`/`notifications/initialized` fallback or older accepted protocol version.
- MCP OAuth reads and writes only the private versioned document in `plugins/features/pi-plugin-mcp/src/auth/store.rs`: `{version: 1, servers: ...}` with current `ServerAuthState` records. It keeps the 1 MiB cap, sibling lock, atomic replacement, credential revisions, secret redaction, and shared refresh semantics.
- Codemode persists every write as a format-1 transaction. The final payload record commits the transaction, including a one-record transaction for small writes.
- Existing explicit byte caps remain unchanged unless a narrower protocol rule already applies.
- Previously uncapped generic JSON seams gain named byte/work policies; they do not gain a fixed nesting policy.
- Resource exhaustion must be reported before persistence, publication, transport dispatch, or partial JSON output.

## Approaches considered

### A. Minimal three-operation `RawJson`

Expose only capture, shallow typed decode, and rewrite.

This gives a small interface and prevents casual DOM access, but it concentrates cursor traversal, JSONL ranges, equality, rewriting, and output construction behind one broad rewrite operation. The implementation would be deep, but the interface would hide materially different error and ordering models under one method. It also makes extensible MCP/provider transformations awkward.

### B. One document with fragments, cursors, and writer

Expose one owning document representation plus iterative borrowed views and an output writer.

This gives the strongest reusable seam and localizes parser replacement. Its cost is a larger foundational vocabulary and more explicit caller code than `Value["field"]`.

### C. Capability-specific wrappers only

Expose `ToolArguments`, `ProviderPayload`, `RpcFrame`, `McpEnvelope`, and similar wrappers directly, with no generic document interface.

This makes common callers concise, but risks each adapter inventing its own parser, budgets, cursor behavior, and raw-copy rules. The repeated implementation would defeat locality.

### Selected hybrid: B internally, C at product seams

Use one foundational `JsonDocument` implementation with fragments, cursors, a writer, budgets, and stable errors. Product contracts use transparent capability wrappers only when they enforce a meaningful invariant such as “root object,” “complete provider body,” or “JSON-RPC envelope.”

Adopt the strongest constraint from A: there is no general conversion to `serde_json::Value`, no `Deref<Value>`, and no unbudgeted generic typed decode.

## Domain vocabulary

- **`JsonDocument`** — one complete, validated JSON document backed by shared flat bytes and validated ranges.
- **`JsonFragment<'doc>`** — a validated borrowed range within a document.
- **`JsonMember<'doc>`** — one object member occurrence, retaining raw name/value/member ranges.
- **`JsonCursor<'doc>`** — iterative event traversal over a document or fragment.
- **`JsonObjectCursor<'doc>` / `JsonArrayCursor<'doc>`** — convenience iterative views built on the cursor.
- **`JsonWriter`** — iterative, state-checked, output-budgeted construction with raw-fragment insertion.
- **`JsonBudget`** — operation-local input/output/work/deadline accounting. It contains no depth field.
- **`JsonPolicy`** — an owning boundary's named resource limits; no anonymous default policy exists.
- **Capability wrapper** — a newtype over `JsonDocument` that validates a stable semantic invariant, such as root object or protocol envelope.

## Foundational module

The module lives under `crates/pi-core/src/json/`:

```text
json/
  mod.rs
  document.rs
  fragment.rs
  cursor.rs
  writer.rs
  budget.rs
  jsonl.rs
  semantic.rs
  error.rs
  backend/
    struson.rs
```

Only `backend` imports Struson. The canonical representation is a shared validated byte range; the implementation does not depend on `serde_json::value::RawValue` for validation, storage, serialization, or ownership.

### Storage

```rust
#[derive(Clone)]
pub struct JsonBuffer(Arc<[u8]>);

#[derive(Clone)]
pub struct JsonDocument {
    source: JsonBuffer,
    document_range: Range<usize>,
    value_range: Range<usize>,
    root_kind: JsonKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonKind {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}
```

`document_range` may include leading/trailing JSON whitespace when the caller needs exact physical-document retention. `value_range` identifies the one root value used for embedding into another JSON document.

Cloning `JsonBuffer` or `JsonDocument` clones an `Arc` and scalar ranges. Final drop releases flat byte storage. Neither operation walks JSON structure.

`JsonDocument` deliberately implements neither Serde `Serialize` nor `Deserialize`. It also does not implement `Deref`, `Index`, structural `PartialEq`, or content-printing `Debug`. Wire codecs use `JsonWriter`; debugging reports kind, byte length, and a digest. This prevents a derive or non-JSON serializer from silently treating raw JSON as a string or rematerializing a DOM.

Shared ranges are permitted to retain a replay/file buffer. A policy-owned detachment operation copies a surviving fragment when retaining the source would pin disproportionate bytes. The decision is based on bytes retained, never on nesting.

### Construction

```rust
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
```

Construction ordering is fixed:

1. validate range arithmetic;
2. inspect the slice length and reject the input-byte limit before any proportional copy or parse;
3. validate exactly one complete JSON value, UTF-8, and trailing whitespace through a budget-aware low-level Struson reader;
4. locate root value range and kind;
5. finish all work/deadline accounting;
6. publish the immutable document.

Validation retains the original byte buffer. It never calls `RawValue::from_string`, `std::str::from_utf8` as a separate opaque document scan, `serde_json::from_*`, or another opaque full-document parser. Struson reports invalid UTF-8 while consuming the same budgeted stream. A private `BudgetedRead`/scanner charges bytes and work and checks a cooperative deadline at least every 4 KiB and every parser event. Known in-memory length is charged before parsing; parser events, decoded member names, and explicit-stack operations are charged while parsing. A parser call may not hide an uncharged proportional scan.

No unchecked constructor is exported. Private writer completion may create a document without reparsing only because the writer's state machine and inserted fragments already prove the invariant.

### Budget and policy

```rust
pub struct JsonPolicy {
    pub name: &'static str,
    pub max_input_bytes: u64,
    pub max_output_bytes: u64,
    pub max_work_units: u64,
    pub max_elapsed: Duration,
}

pub struct JsonBudget {
    policy: &'static JsonPolicy,
    deadline: Instant,
    input_used: u64,
    output_used: u64,
    work_used: u64,
}
```

There is no `Default` for untrusted boundaries. Every ingress names its policy. `JsonBudget::start` uses the earlier of `now + max_elapsed` and an inherited operation deadline. A work unit is deterministic: one unit per byte consumed/emitted and per parser event, decoded scalar/member comparison, explicit-stack transition, or edit. Unless a row below overrides it, `max_work_units` is `16 × (max_input_bytes + max_output_bytes) + 1 Mi`, using checked arithmetic. Equality uses the sum of both inputs. Tests inject a clock; production uses `Instant`.

Deadlines are cooperative and checked at least every 4 KiB, scalar, parser event, and output operation. Byte/work limits bound the longest non-preemptible scan. Hard wall-clock or allocator isolation requires a worker process.

The current resource policies are frozen here. Lowering them is a later product change.

| Boundary | Input | Output / aggregate | Max elapsed | Current contract note |
| --- | ---: | ---: | ---: | --- |
| MCP config and OAuth credential document version 1 | 1 MiB | 1 MiB | 2 s | Existing cap, sibling lock, atomic replacement, revisions, redaction, and shared refresh semantics |
| MCP JSON-RPC request, response, or SSE event | 16 MiB | 16 MiB | earlier of 30 s or existing operation timeout | Existing HTTP response cap; request/event cap becomes symmetric |
| Standard provider/model-issued tool argument | 64 MiB | 64 MiB | earlier of 10 s or tool deadline | Standard ingress policy; scheduler does not re-admit an already accepted document |
| Standard tool result `details` or `structured_content` | 64 MiB each | 128 MiB combined tool-result envelope | earlier of 10 s or tool deadline | Text/image limits remain separate |
| Session header | 1 MiB | 1 MiB | 2 s | Typed shallow schema |
| One session/transfer JSONL record | 128 MiB | 128 MiB | 30 s | New explicit record cap |
| One session/transfer file replay or export | 4 GiB | 4 GiB | 5 min | Streamed; no full-file allocation required |
| Provider raw item | 128 MiB | 128 MiB | earlier of 30 s or request deadline | Open-ended item/extensions |
| Provider aggregate request/response body | 512 MiB | 512 MiB | earlier of 60 s or request deadline | Supports long histories and multimodal payloads |
| Native/JS plugin raw value | 128 MiB standard; 512 MiB for a codemode-nested tool argument or result envelope | 512 MiB standard aggregate frame; 528 MiB codemode single-input prepare/execute/`tool_call` frame; 1,040 MiB codemode `tool_result` frame | earlier of 30 s or hook deadline | Codemode frames reserve 16 MiB for bounded context/framing; snapshot entries remain individually shared |
| RPC input line | 64 MiB | 512 MiB output frame | 30 s | Large `get_state` output remains bounded |
| Codemode stored value | 786,432 UTF-8 bytes **and** existing 262,144 UTF-16 JSON characters | 512 MiB logical pending-write envelope | VM deadline, at most 10 s for host JSON work | Per-value character contract is unchanged; pending deletes are not charged to stored characters |
| Codemode persisted store total | existing 1,048,576 UTF-16 key+JSON characters | 512 MiB logical pending-write envelope | VM deadline, at most 10 s for host JSON work | Character accounting remains authoritative for retained state, not the pending-write map |
| Codemode store format-1 transaction | 512 MiB logical pending writes | 704 MiB physical base64 mutation batch, 128 MiB per record | VM deadline, at most 10 s for host JSON work | Every write is a transaction. `ceil(input / 3) × 4` base64 expansion plus bounded transaction/session framing |
| Codemode-nested tool arguments, hook values, replies, and generic bridge JSON | 512 MiB | 512 MiB | VM deadline, at most 10 s for host JSON work | Host-owned invocation override spans ingress through reply; ceiling is derived from `2 ×` the 256 MiB VM memory limit, not from output limits |

Codemode deletion tombstones accumulate as unique keys in the pending `writes` map without increasing `storedChars`; therefore no small envelope bound is inferred from the 1 Mi-character retained-store limit. The 512 MiB bridge ceiling is a host-transfer safety bound: QuickJS must first materialize the bridge string inside its 256 MiB runtime, and conversion of any successful one-byte/two-byte QuickJS string to UTF-8 is bounded by twice that memory ceiling. Adversarial tests cover unique deletion keys, escaped keys, maximum-width Unicode, large call arguments, and large replies. If the runtime accounting proof or tests show a successfully materialized QuickJS string can exceed 512 MiB in UTF-8, the ceiling is raised rather than narrowing existing script semantics.

A codemode result envelope includes `content`, `structuredContent`, `details`, usage, added-tool names, flags, and their framing; those fields are not independently allowed to sum beyond 512 MiB. Single-input JS/native prepare, execute, and `tool_call` frames have a 528 MiB aggregate policy: at most 512 MiB input plus 16 MiB bounded context/framing. The `tool_result` frame additionally contains the whole result envelope and therefore has a separate 1,040 MiB aggregate policy: at most 512 MiB input + 512 MiB result envelope + the same 16 MiB reserve. Tool-call IDs, tool names, cwd/workspace data, and plugin-context metadata receive explicit sub-limits within that reserve. These are serialization-frame limits, not promises that a 256 MiB JS VM can materialize every accepted native frame; a JS allocation failure retains the existing prepare/tool/hook failure behavior.

No policy infers a nesting cap from its byte cap. Aggregate limits are charged before publishing an envelope, and per-value limits are charged before retaining a value. Resource failures are contract-visible errors rather than partial state.

### Iterative inspection

```rust
impl JsonDocument {
    pub fn root(&self) -> JsonFragment<'_>;
    pub fn cursor<'a>(
        &'a self,
        budget: &'a mut JsonBudget,
    ) -> Result<JsonCursor<'a>, JsonError>;
    pub fn object<'a>(
        &'a self,
        budget: &'a mut JsonBudget,
    ) -> Result<JsonObjectCursor<'a>, JsonError>;
    pub fn array<'a>(
        &'a self,
        budget: &'a mut JsonBudget,
    ) -> Result<JsonArrayCursor<'a>, JsonError>;
}

impl JsonObjectCursor<'_> {
    pub fn next_member(&mut self) -> Result<Option<JsonMember<'_>>, JsonError>;
}

impl JsonArrayCursor<'_> {
    pub fn next_element(&mut self) -> Result<Option<JsonFragment<'_>>, JsonError>;
}
```

Scalar access is explicit and fallible. Numbers retain their original lexeme until a caller asks for conversion.

```rust
impl JsonFragment<'_> {
    pub fn kind(&self) -> JsonKind;
    pub fn as_bytes(&self) -> &[u8];
    pub fn share(&self) -> JsonDocument;
    pub fn as_str(&self, budget: &mut JsonBudget) -> Result<Cow<'_, str>, JsonError>;
    pub fn as_bool(&self) -> Result<bool, JsonError>;
    pub fn number_lexeme(&self) -> Result<&str, JsonError>;
    pub fn as_u64(&self) -> Result<u64, JsonError>;
    pub fn as_i64(&self) -> Result<i64, JsonError>;
}
```

Struson configuration is private and fixed:

```rust
ReaderSettings {
    allow_empty_document: false,
    allow_comments: false,
    allow_trailing_comma: false,
    allow_multi_top_level_values: false,
    track_path: false,
    max_nesting_depth: None,
    restrict_number_values: false,
    duplicate_name_detection: DuplicateNameDetection::Disabled,
}
```

All fields are named explicitly so a future Struson default change cannot alter transport acceptance or add path-memory overhead. Duplicate names are preserved at transport validation and handled by the owning typed/semantic policy. Struson's Serde adapter and simple recursive convenience interface are forbidden.

### Output writer

```rust
pub struct JsonWriter { /* private Vec state and counting sink */ }

impl JsonWriter {
    pub fn new(budget: JsonBudget) -> Self;
    pub fn begin_object(&mut self) -> Result<(), JsonError>;
    pub fn end_object(&mut self) -> Result<(), JsonError>;
    pub fn begin_array(&mut self) -> Result<(), JsonError>;
    pub fn end_array(&mut self) -> Result<(), JsonError>;
    pub fn member_name(&mut self, name: &str) -> Result<(), JsonError>;
    pub fn null(&mut self) -> Result<(), JsonError>;
    pub fn bool(&mut self, value: bool) -> Result<(), JsonError>;
    pub fn string(&mut self, value: &str) -> Result<(), JsonError>;
    pub fn number_lexeme(&mut self, value: &str) -> Result<(), JsonError>;
    pub fn raw_value(&mut self, value: JsonFragment<'_>) -> Result<(), JsonError>;
    pub fn raw_member(&mut self, member: JsonMember<'_>) -> Result<(), JsonError>;
    pub fn finish(self) -> Result<JsonDocument, JsonError>;
}
```

The writer is poisoned after any error. Output limits are checked before appending. A partial document is never publishable, persisted, enqueued, or dispatched.

Raw insertion copies a previously validated range exactly. A rewritten containing object may normalize its own delimiters and changed fields; unchanged raw children retain exact bytes.

### Editing

The foundational interface does not expose a generalized mutable DOM. An iterative `JsonEditor` may support only operations proven necessary by first-party adapters:

- replace value at occurrence-aware address;
- upsert object member;
- remove member/value;
- overlay top-level object members.

Duplicate member occurrences are explicit in addresses. Overlapping edits, root removal, wildcard mutation, and unsupported structural changes return stable errors. Callers needing arbitrary restructuring construct a full replacement through `JsonWriter`.

A no-op edit returns a shallow clone without parsing or allocation.

### Equality

`wire_eq` compares exact root bytes and is infallible.

Semantic equality is explicit, fallible, and budgeted:

```rust
pub fn semantic_eq(
    left: &JsonDocument,
    right: &JsonDocument,
    policy: JsonSemanticPolicy,
    budget: &mut JsonBudget,
) -> Result<bool, JsonError>;
```

`JsonSemanticPolicy::LegacySerdeValue` preserves current reducer behavior:

- object insertion order is ignored;
- arrays remain ordered;
- strings and booleans compare by decoded value;
- duplicate object names use last-occurrence-wins semantics for compatibility;
- numbers accepted by the current `serde_json::Number` parser retain its `PosInt`/`NegInt`/finite-`Float` classification and equality, including unequal cross-class values;
- when either lexeme is valid JSON but outside the current `serde_json::Number` domain, both are normalized and compared as arbitrary-precision decimal values using sign, significant digits, and a signed decimal exponent represented as digit strings; this operation never converts to `f64` or an unbounded numeric type and is charged by input bytes/work;
- work/memory exhaustion is an error, never equality.

Decimal normalization strips insignificant leading/trailing zeroes, canonicalizes all zero spellings, and adjusts the signed decimal exponent through bounded digit-string arithmetic. Differential tests freeze every number currently accepted by `serde_json`; huge integers and exponents add new, explicitly mathematical equality semantics.

Transport acceptance still preserves duplicate members exactly; specific typed protocols may reject them. The reducer continues comparing complete provisioned entries with this object-order-insensitive, array-order-sensitive policy; opaque extensions do not fall back to byte equality.

### Typed shallow schemas

There is no public unrestricted `decode<T: DeserializeOwned>()` on `JsonDocument`.

Known typed adapters may use an internal explicit shallow decoder or a capability-specific method with a declared semantic policy. Arbitrary nested fields terminate in `JsonDocument`, never `Value`.

For built-in tools, a helper may deserialize a known finite schema through the existing stack-growing compatibility path, but only after:

- the generic document has passed raw byte/work admission;
- the tool declares a schema-specific semantic policy;
- the target type contains no generic `serde_json::Value` field;
- the result is not stored as canonical wire state.

A derive or compile-time audit should reject `Value` fields in tool argument DTOs intended for generic raw input.

## Stable error interface

```rust
pub struct JsonError {
    pub kind: JsonErrorKind,
    pub offset: Option<u64>,
}

pub enum JsonErrorKind {
    InvalidRange,
    InvalidUtf8,
    Syntax(JsonSyntaxCode),
    InputLimitExceeded { policy: &'static str, limit: u64 },
    OutputLimitExceeded { policy: &'static str, limit: u64 },
    WorkLimitExceeded { policy: &'static str, limit: u64 },
    DeadlineExceeded { policy: &'static str },
    TypeMismatch { expected: JsonKind, actual: JsonKind },
    MissingField { name: String },
    DuplicateField { name: String },
    NumberOutOfRange,
    InvalidWriterState,
    InvalidEdit,
    UnsupportedTransform,
}
```

No Struson or Serde error crosses the foundational seam. Owning adapters map `JsonError` into existing `SessionWireError`, `HistoryError`, `ToolError`, `PluginError`, `ProviderError`, RPC errors, MCP errors, and codemode failures without string matching.

## Capability wrappers

Wrappers are transparent ownership handles over one `JsonDocument`; they validate an invariant once at construction. The approved wrappers are intentionally narrow:

```rust
#[derive(Clone)]
pub struct RpcFrame(JsonDocument);        // validated Pi RPC command/event envelope
#[derive(Clone)]
pub struct McpEnvelope(JsonDocument);     // validated JSON-RPC object or accepted batch
#[derive(Clone)]
pub struct ProviderPayload(JsonDocument); // provider-specific envelope validation completed
```

`ToolArguments` and `ToolSchema` are not root-object wrappers. Preparation currently receives arbitrary JSON before default object validation, and JSON Schema itself may be boolean. Those paths carry `JsonDocument`; capability is established by successful tool/schema validation rather than by a misleading structural newtype.

## Message and tool contracts

Open-ended message fields move to raw documents:

```rust
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: JsonDocument,
    pub thought_signature: Option<String>,
    pub namespace: Option<String>,
}

pub struct ToolResult {
    pub content: Vec<ContentBlock>,
    pub structured_content: Option<JsonDocument>,
    pub details: Option<JsonDocument>,
    // existing typed fields
}
```

The same rule applies to:

- custom message body/details;
- assistant diagnostics;
- deferred provider data;
- tool result/update details;
- provider compatibility metadata and open-ended sampling values;
- plugin custom entries and hook payloads;
- unknown wire extensions.

Standard message fields used by runtime logic remain typed. `AgentMessage` retains a typed standard projection plus an optional original `JsonDocument`; custom messages retain role/type metadata plus raw wire. The original raw document is authoritative for unknown extensions.

The generic tool contract changes deliberately:

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    fn nested_tool_json_budget_class(&self) -> ToolJsonBudgetClass {
        ToolJsonBudgetClass::Standard
    }

    async fn prepare_arguments(
        &self,
        context: &ToolContext,
        input: JsonDocument,
    ) -> Result<JsonDocument, ToolError> {
        Ok(input)
    }

    fn validate_arguments(
        &self,
        input: &JsonDocument,
    ) -> Result<(), ToolError>;

    async fn execute(
        &self,
        context: ToolContext,
        id: ToolCallId,
        input: JsonDocument,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError>;
}
```

Nested tools, scheduler queues, tool hooks, updates, events, results, and transcript persistence carry the same raw handle. Ordering remains prepare → validate → ordered hooks → execute → result hooks → persistence. `JsonDocument` construction has already validated JSON syntax; `prepare_arguments` performs async/context-aware normalization and may accept any JSON root, while `validate_arguments` is the synchronous semantic acceptance step for the prepared value. The default validator requires a root object, exactly as today, but an overriding tool may accept another root. Preparation therefore runs before any object invariant. Hook replacements still go directly to execution without a second validation, preserving current scheduler semantics; the hook is responsible for its replacement. This migration preserves the existing two-stage contract rather than introducing a new `PreparedToolArguments` API or a stronger side-effect guarantee.

Tool byte policy is selected once at ingress and carried by a host-owned context that scripts/providers cannot forge:

```rust
pub enum ToolJsonBudgetClass {
    Standard,
    CodemodeNested,
}

pub struct ToolInvocationJsonPolicy {
    pub class: ToolJsonBudgetClass,
    pub argument: &'static JsonPolicy,
    pub result_value: &'static JsonPolicy,
    pub result_envelope: &'static JsonPolicy,
    pub single_input_adapter_envelope: &'static JsonPolicy,
    pub tool_result_hook_envelope: &'static JsonPolicy,
}
```

A provider/model call receives `Standard` (64 MiB argument, 64 MiB per open-ended result value, 128 MiB result envelope). When the generic scheduler installs a nested executor into a top-level tool context, it reads `Tool::nested_tool_json_budget_class()` from that resolved outer tool; the default is `Standard`, while the codemode tool implementation returns `CodemodeNested`. This capability method is plugin code fixed at generation construction, not a field accepted from model/script input, and avoids a tool-name switch in the runtime. The resulting dedicated `NestedToolExecutor` is configured for a 512 MiB argument/result/reply, a 528 MiB single-input prepare/execute/`tool_call` frame, and a 1,040 MiB `tool_result` frame. `NestedToolExecutor`, `ToolContext`, `ToolCallEvent`, `ToolResultEvent`, scheduler queues, and result projection carry this policy; no generic scheduler step re-admits a 512 MiB codemode document under the 64 MiB standard policy.

The override ends at the codemode bridge. Current nested execution maps start/update/end to small updates on the model-issued outer codemode call and returns the nested structured value to QuickJS; it does not append the nested tool call/result as a standalone session entry. Codemode prepare, execute, and `tool_call` adapters carry a 512 MiB input in the dedicated 528 MiB frame, and a codemode `tool_result` hook carries the 512 MiB validated input plus 512 MiB result envelope in the dedicated 1,040 MiB frame; neither is re-admitted under the standard 512 MiB aggregate frame. The outer codemode result continues to obey the standard 128 MiB durable tool-result envelope. Any future feature that promotes a nested value into a provider request, session record, RPC frame, or other durable/external envelope must pass that owning boundary's policy before its side-effect cut point; it cannot inherit `CodemodeNested` implicitly.

A tool may reject syntactically valid deeply nested arguments because its declared schema does not accept them. That is `ToolError::InvalidArguments`, not a transport nesting error.

## Session and JSONL

Pi v4 JSONL is the sole current session wire format. The raw representation change preserves its current schema, unknown-extension fidelity, shared mutation sequence, tree/lane semantics, selected-branch behavior, lazy first-response materialization, and persistence/state-before-event order. No previous session format reader, writer, migration, or byte-compatibility path is part of this design.

### Retained shared ownership

Keep:

- `SharedSessionEntry` and `SharedSessionRecord`;
- shared lane-record handles;
- one live record allocation across mutation/state/document/query/projection/event;
- fork/export fresh record envelopes with shared unchanged entry payloads;
- replay detachment without source mutation;
- Arc-backed plugin snapshots and runtime events;
- immutable queued/deferred drafts and commit-time normalization;
- commit/persistence-before-event ordering.

### Representation changes

Replace arbitrary `Value` fields inside session entries and messages with `JsonDocument` or capability wrappers. Replace `OriginalMessage::{parsed Value, shared raw}` with one raw-origin model.

JSONL replay uses a bounded physical-line collector. It must stop at the record policy limit before allocating the full hostile line. A shared file/replay buffer may back every record range, with detachment when retention ratio policy requires it.

A shallow session codec identifies mutation kind and known scalar metadata through iterative cursor access. Deep message/custom/lane payloads remain raw fragments or are decoded only into shallow typed heads whose open-ended leaves remain documents.

Unknown record and message fields are retained raw. Unchanged records may be written verbatim. Rebuilt shallow envelopes insert deep fields through `JsonWriter::raw_value`.

Torn-tail recovery preserves the current predicate exactly: on the final physical record only, any low-level parser error mapped to Serde's current `is_syntax() || is_eof()` class truncates to the previous accepted offset, whether or not the file ended with a newline. Header errors, wire/shape/semantic errors, input-byte/work/deadline failures, I/O failures, and errors on non-final records are never repairable torn tails. Golden tests enumerate the current parser error-category mapping before and after the parser swap.

Session headers, fork/export/import, compaction, context edits, recovery, and reducers preserve current schema and ordering. Fixed `SESSION_JSON_MAX_DEPTH` disappears from opaque transport acceptance.

## Plugin contracts and native ABI

Plugin session snapshots, tree nodes, entry views, boundary drafts, tool hooks, provider hooks, and custom events carry `JsonDocument` or capability wrappers instead of `Arc<Value>`/`Value`.

Provider request hooks become replacement-oriented:

```rust
pub struct BeforeProviderRequestEvent {
    pub payload: ProviderPayload,
}

async fn before_provider_request(
    &self,
    context: ProviderPluginContext,
    event: BeforeProviderRequestEvent,
) -> Result<Option<ProviderPayload>, PluginError>;
```

Built-in mutators use the iterative editor or writer. Hook registration order and replacement chaining remain unchanged.

Native plugin descriptors and exact-build fingerprints change in the same cutover. ABI 37 is the only current native ABI, descriptor v1 remains current, and the exact constructor symbol set is `PluginCreateV37`, `ProviderPluginCreateV37`, `pi_plugin_create_v37`, and `pi_provider_plugin_create_v37`. The audit rejects V26 names, every other versioned constructor alias or export, and every unsuffixed constructor alias or export. Descriptor, ABI, and fingerprint mismatches fail before constructor symbol resolution. No `Value` adapter remains in canonical product paths.

JavaScript plugin adapters exchange JSON bytes/text with the Node/JS host. JavaScript may parse into its own runtime model; Rust must not first create a DOM. `undefined` remains absence and JSON `null` remains a present raw document.

## Provider construction and transport

Provider adapters build one `ProviderPayload` through typed shallow envelopes plus raw leaves, or directly through `JsonWriter`.

Tool schemas, tool arguments, sampling extensions, compatibility metadata, reasoning replay, encrypted payloads, and open-ended provider fields remain raw until a provider specifically inspects them.

The provider transport interface accepts encoded raw payload bytes/document, not `&Value`. JSON encoding happens once. Existing header precedence, retry behavior, authentication, SSE limits, WebSocket behavior, request hooks, cancellation, and completion fences remain unchanged.

Incoming provider JSON chunks are collected under byte policy and decoded shallowly. Open-ended response items remain raw where runtime logic does not need their structure.

## RPC

RPC input collection:

1. collect one bounded line;
2. validate one complete document;
3. decode only `id` and `type`;
4. shallow-decode selected command fields;
5. retain arbitrary command payloads raw;
6. dispatch;
7. preserve the publication barrier;
8. enqueue one complete raw output plus newline through the existing ordered writer.

RPC output constructs `RpcFrame` with raw inserted event/message/tool/session fields. It does not materialize a `Value` or recursively serialize one. Existing event filtering, provenance, enqueue point, and error categories remain unchanged.

## MCP

MCP is a mandatory completion criterion, not a leaf exception.

Current `rmcp` model types retain tool schemas, call arguments, structured results, and error data as recursive `Value`/`JsonObject`. Keeping those extension points would leave a depth-dependent hole.

The selected design is:

- implement only protocol `2026-07-28` and its `server/discover` lifecycle
- retain current MCP configuration, authentication, supervision, retry, session capture, discovery, diagnostics, and HTTP/SSE policy as behavior, rather than as `rmcp` service objects
- introduce a pi-owned shallow JSON-RPC codec using `McpEnvelope` and raw params/result/error-data fragments
- introduce `McpPeer`, `McpService`, and a pi-owned transport contract
- replace `rmcp` peer, running service, correlation, cancellation, inbound handler dispatch, stdio framing, and HTTP worker message channels in the production client path
- read and write only the private OAuth credential document `{version: 1, servers: BTreeMap<String, ServerAuthState>}` already implemented in `plugins/features/pi-plugin-mcp/src/auth/store.rs`
- keep the credential file's 1 MiB cap, sibling lock, atomic replacement, credential revisions, secret redaction, vendor-field fidelity, pending authorization state, and shared refresh ownership
- remove rmcp credential projections and production rmcp ownership during the cutover.

The current lifecycle sends `server/discover` directly with an empty params object. The request envelope `_meta` contains `io.modelcontextprotocol/protocolVersion`, `io.modelcontextprotocol/clientInfo`, and `io.modelcontextprotocol/clientCapabilities`. Protocol version and client capabilities are required client-context keys. Generic request dispatch additionally supplies `progressToken` when applicable. The accepted discovery result fields are `resultType`, `supportedVersions`, `capabilities`, optional `instructions`, `ttlMs`, `cacheScope`, and optional `_meta`. Server implementation information is read from `_meta["io.modelcontextprotocol/serverInfo"]`. `cacheScope` accepts lowercase `public` or `private`. `supportedVersions` must contain `2026-07-28`, and the client selects that version. The current lifecycle goes directly through discovery. A discovery rejection follows the current retry and diagnostic policy.

The pi-owned runtime has these explicit seams:

```rust
struct McpPeer {
    pending: Mutex<HashMap<McpRequestId, PendingRequest>>,
    subscriptions: Mutex<HashMap<McpRequestId, SubscriptionRoute>>,
    next_id: AtomicU64,
    control_tx: mpsc::Sender<McpOutbound>,
    data_tx: mpsc::Sender<McpOutbound>,
    cancellation: CancellationToken,
    handler: McpClientHandler,
}

trait McpTransport: Send + 'static {
    async fn run(
        self,
        control_rx: mpsc::Receiver<McpOutbound>,
        data_rx: mpsc::Receiver<McpOutbound>,
        inbound_tx: mpsc::Sender<McpEnvelope>,
        cancellation: CancellationToken,
    ) -> Result<(), McpTransportError>;
}
```

`McpPeer` owns request-id allocation, pending-response correlation, cancellation notifications, server request/notification dispatch, progress, discovery/shutdown, subscription lifecycle, and exactly-once pending completion. `McpService` owns the transport task and close/cancel lifecycle. The HTTP implementation ports the current separate control/data admission, POST completion responder, session/version/header capture, common SSE replacement, bounded concurrency, token/replay behavior, and cached-credentials-only DELETE. Custom headers load first. POST then overwrites `Accept` with `application/json, text/event-stream` and `Content-Type` with `application/json`. GET overwrites `Accept` with `text/event-stream`. Captured session, cursor, and OAuth state overwrite `MCP-Session-Id`, `Last-Event-Id`, and `Authorization`. Every protocol request and DELETE cleanup sends `MCP-Protocol-Version: 2026-07-28`. Per-call requests add `MCP-Method`, `MCP-Name`, and scalar `MCP-Param-*` headers. DELETE excludes those per-call headers and uses only the last cached credential token. One authentication rejection permits at most one coordinated refresh or sign-in replay. A replacement SSE response/common stream becomes authoritative together with its captured session and protocol metadata, and delayed headers cannot restore retired session state. The stdio implementation ports process lifetime, framed writes, bounded line reads, stderr handling, and shutdown. Neither transport performs correlation.

A pi-owned `McpSubscription`/`PendingMcpSubscription` reproduces current `Peer::listen` behavior:

- register the listen request and a dedicated bounded notification route before dispatch;
- require the first routed message to be `notifications/subscriptions/acknowledged` with the originating subscription ID;
- reject and cancel an acknowledged filter that is not a subset of the requested filter;
- route subscription notifications exclusively to the subscription, not also to ordinary handler callbacks;
- validate subscription ID and acknowledged-filter membership for every notification;
- distinguish graceful complete result, abrupt transport close/protocol failure, explicit cancellation, and lagged-channel terminal states;
- unregister on every terminal path;
- send bounded cancellation when establishment times out, the pending request is dropped, the active handle is dropped, the consumer lags, an invalid notification arrives, or discovery is cancelled;
- preserve `DiscoveryControl` revision/error publication and retain the last discovered inventory when the subscription ends.

The codec covers single messages, batches where supported, requests, notifications, responses, errors, `server/discover` schemas, tool-call arguments, structured results, resources, prompts, roots, progress/logging notifications, subscription acknowledgments/final results/cancellations, OAuth metadata bodies, and extension fields. Current-contract tests freeze protocol `2026-07-28`, the exact discovery request/result metadata above, direct discovery, HTTP header precedence, single auth replay, SSE replacement, DELETE cleanup, `McpConnection::{cancel,close,is_closed}`, `Peer::listen` acknowledgment and filter rules, dedicated routing, all subscription terminal states, lag behavior, establishment/drop/timeout cancellation, dispatch gates, discovery revisions, notification ordering, and the authoritative completion-error precedence from Slice 1.

The private credential store accepts only document version 1 with `{version, servers}` and current `ServerAuthState {credentials, pending}` values. It rejects a missing version, any non-1 version, unknown top-level fields, and unversioned or foreign document shapes. Golden version-1 fixtures preserve ordered raw vendor token fields and pending PKCE, CSRF, issuer, and scope state across round trip. Existing 1 MiB cap, sibling lock, atomic replacement, credential revisions, secret redaction, shared refresh ownership, 16 MiB HTTP JSON response cap, auth/replay budgets, SSE framing, observer behavior, provider mapping, caller authentication, and cached-credentials-only cleanup remain unchanged.

## Codemode

Keep codemode call envelopes and declarations typed/shallow. Change nested tool arguments/results and persistent store values to raw documents.

```rust
type CodemodeStore = BTreeMap<String, JsonDocument>;

struct StoreWrites {
    set: Vec<(String, JsonDocument)>,
    delete: Vec<String>,
}
```

`store` obtains bounded JSON text from QuickJS and captures it raw. `load` gives raw text to QuickJS for materialization. Rust never constructs a recursive store DOM.

The existing retained-state JavaScript limits remain authoritative: one value is at most 262,144 UTF-16 JSON characters, and keys plus stored JSON total at most 1,048,576 UTF-16 characters. They do not bound the pending-write map because unique deletion tombstones are retained until completion. Arguments and replies likewise have no current semantic quota. Rust therefore uses the conservative VM-derived 512 MiB host-transfer ceiling in the policy table rather than citing output or retained-store limits.

That 512 MiB policy is not merely a VM bridge allowance followed by a smaller generic tool cap. The codemode-owned nested executor stamps `CodemodeNested` before capturing the argument and preserves it through scheduler preparation/validation, tool-call hooks, execution, result hooks, nested-result projection, reply serialization, and QuickJS materialization. The host rejects over-budget input before tool dispatch and over-budget output before bridge settlement. VM memory, wall time, output characters, and QuickJS native stack remain separate existing limits. A QuickJS materialization failure becomes a codemode error; it does not force Rust persistence to reject a syntactically valid document by nesting depth.

Pending writes retain the 512 MiB logical bridge ceiling without weakening the 128 MiB physical-session-record policy. Every write uses the current `codemode-store` transaction format. Small writes produce one committed record. Larger envelopes produce multiple ordered payload records so even one deletion key larger than a record can be represented.

The host iteratively base64-encodes the canonical pending-write JSON bytes into ordered format-1 records. Every record carries fields in the order `format`, `transactionId`, `index`, `count`, `encoding`, `payload`, `logicalBytes`, `encodedBytes`, `commit`. `format` equals 1. `count` is the total record cardinality, valid indexes are the half-open range `0..count`, and records are contiguous from index 0. `logicalBytes` and `encodedBytes` are transaction-wide values repeated identically on every record. `encoding` equals `base64`. Every payload is nonempty, no more than 127 MiB of base64 text, and divisible by four. Non-final payloads contain no base64 padding. Exactly the final index has `commit: true`, so a one-record transaction has index 0, count 1, and commit true. `encodedBytes` equals the exact base64 length derived from `logicalBytes`. `count` is large enough to provide one nonempty quartet per record and small enough that `count × 127 MiB` can contain `encodedBytes`. A transaction ID cannot appear again after its commit on the selected branch.

The 127 MiB limit applies only to payload text inside the transaction data. The complete physical session JSONL record is limited to 128 MiB, including transaction data, custom-entry framing, generated IDs, parent, timestamp, and session framing. The 1 MiB reserve covers all non-payload framing. A 512 MiB logical envelope expands to at most 682⅔ MiB of base64, requiring at most six records. The complete physical transaction is capped at 704 MiB. These packing constants are host API constants used by codemode before it calls `append_entries`. Encoding is streaming and rejects before session append if any per-record or aggregate output budget would be exceeded.

The plugin session capability gains an atomic ordered custom-entry batch operation during the ABI-37 cutover:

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

The host enforces 128 MiB on every fully encoded physical record and 704 MiB on the fully encoded format-1 batch. Callers cannot supply or relax those policies. Codemode prebuilds and validates every payload record, then submits the complete vector once. The session store validates and encodes the complete mutation batch, appends it under one state/persistence critical section, updates live state only after persistence succeeds, and publishes entry events synchronously in record order only after the batch is durable. Injected persistence failure publishes zero state changes and zero events. A partial write may leave only a repairable torn physical tail and cannot create a logically committed store transaction without the final committed payload record. Concurrent batches never interleave, event order matches record order, an empty batch is a no-op, and lazy first-response materialization remains unchanged.

Replay reads only format 1 and is iterative. It validates the selected branch while collecting one contiguous transaction at a time and applies a transaction at its final committed payload record. A transaction is valid only when exactly one valid payload record exists for every index `0..count`, the records are contiguous and consistently described, `commit` is true exactly on the final index, no record follows a committed transaction with the same ID, every payload satisfies the base64 quartet, padding, and size rules, `encodedBytes` is the exact base64 expansion of `logicalBytes`, `count` satisfies both cardinality bounds, decoded bytes stay inside the 512 MiB logical policy, encoded transaction bytes stay inside the 704 MiB physical policy, and declared lengths match the payload. An incomplete transaction is tolerated only at the selected branch tip.

At the commit position, replay iteratively decodes the payload records into one bounded raw document, validates the canonical pending-write schema, reconstructs the transaction, applies **all deletes first and then all sets**, and only then exposes the new store state. Invalid transactions fail. An incomplete transaction is tolerated only at the selected branch tip and never applies partially. A branch ending between payload records therefore sees none of that script's writes.

Delete-before-set, last-write-wins, persistence-before-event, selected-branch, and lazy-session-materialization semantics remain unchanged. The selected-branch reload and disk-resume regression becomes resource-budget based rather than 512/513-depth based.

## Error and ordering preservation

The representation migration must not reorder:

- tool prepare/validate/hooks/execute/result hooks;
- session validation, persistence, state publication, and events;
- observer revision assignment and synchronous acknowledgement;
- RPC publication barrier and output enqueue;
- provider hook chaining, authentication, dispatch, completion, retry, and cleanup;
- MCP discovery, notification/request dispatch, capture, recovery, and shutdown
- compaction preview/commit normalization;
- queue/deferred mutation and cancellation fences.

Resource failure occurs before the owning operation's side-effect cut point. Errors map into existing product categories with structured sources, not formatted string matching.

## Current-contract implementation strategy

Every stage must compile and must not introduce a second persistent canonical representation.

### Stage 0 — freeze and supersede old work

- Preserve the cancelled external-adapter work in a stash/reference for audit only.
- Mark the old fixed-depth Task 5–7 plan superseded.
- Retain Tasks 1–4 commits as the baseline because their shared ownership and ordering work remains valid.

### Stage 1 — foundational raw JSON module

- Add exact `struson = 0.8.0` as a private `pi-core` dependency with `default-features = false`; do not enable `serde` or `simple-api`.
- Implement document, buffer, budget-aware validation, cursor, writer, JSONL scanner, semantic equality, stable errors, and deep lifecycle tests.
- Add CI checks that no public interface exposes Struson and no Struson Serde/simple feature is enabled.
- Keep existing fixed-depth helpers temporarily for unmigrated callers.

### Stage 2 — prepare vertical raw codecs without changing public contracts

- Implement shallow session/message, provider, plugin, RPC, MCP, and codemode codecs behind private interfaces.
- Add wire-golden, ordering, budget, and differential tests against the current implementations.
- Do not store both a DOM and raw document in durable state; these codecs operate on fixtures/current bytes until cutover.
- Keep the workspace compiling and all public types unchanged.

### Stage 3 — atomic workspace contract/ABI-37 cutover

This is one public-contract atom and is not split into separately published intermediate artifacts:

- bump `NATIVE_PLUGIN_ABI_VERSION` from 36 to 37 first in the same changeset as the first changed `pi-core`/`pi-plugin` public layout;
- change tool arguments, schemas, structured content, details, diagnostics, deferred data, custom messages, unknown extensions, and provider payloads to raw documents;
- change `Tool`, `NestedToolExecutor`, scheduler, hooks, updates, results, events, transcripts, session/plugin views, boundary proposals, provider hooks, and sampling contracts;
- replace session parsing/reduction/context edits while retaining Tasks 1–4 Arc identity and fork rules;
- convert every first-party tool, plugin, provider, JS/native adapter, RPC/transfer/frontend, ACP, SDK, subagent, memory, evaluation, and benchmark caller needed for a workspace build;
- cut MCP over to the pi-owned peer/service/HTTP/stdin-stdout transports, protocol `2026-07-28`, direct `server/discover`, and private credential document version 1 in the same atom so no canonical raw path round-trips through `rmcp::Value`
- cut codemode bridge/store over while preserving its UTF-16 limits, add the atomic custom-entry batch capability and format-1 transaction replay, and propagate the host-owned `CodemodeNested` policy through the complete nested-tool execution spine
- rename native constructor types and exported symbols to V37 and verify any non-37 descriptor rejects before constructor resolution.

The branch may be temporarily uncompilable inside this atom, but no commit or review checkpoint is. A temporary generic raw-to-`Value` bridge is forbidden.

### Stage 4 — finalize current runtime ownership

- Remove arbitrary-payload uses of `clone_with_max_depth`, `to_value_with_max_depth`, `from_*_with_max_depth`, `semantically_equal_with_max_depth`, and global `*_JSON_MAX_DEPTH` constants.
- Remove `serde_stacker` if no intentionally shallow typed compatibility route still requires it.
- Audit remaining `serde_json::Value` uses and allowlist only trusted shallow schemas/tests.
- Remove residual non-v4 session, rmcp lifecycle/model/credential, non-`2026-07-28` MCP, fixed-depth, non-format-1 Codemode, and pre-V37 native implementation paths.
- Update architecture documentation and dependency/license notices.

## Test strategy

### Foundational lifecycle

On a deliberately small native stack, using documents nested at least 100,000 levels:

- validate valid arrays, objects, and alternating shapes;
- reject equally deep truncated/malformed input;
- clone handles;
- traverse and skip iteratively;
- raw-copy and serialize;
- rewrite a shallow field while transferring deep children;
- drop the final owner.

No test may enlarge the native stack to make recursive behavior pass.

### Syntax and fidelity

Cover:

- invalid UTF-8 and control characters;
- Unicode escapes;
- leading-zero, incomplete fraction, and incomplete exponent numbers;
- comments, trailing commas, multiple roots, and trailing non-whitespace;
- huge valid integer and exponent lexemes;
- duplicate object members;
- escaped member names and values;
- exact no-op pass-through of whitespace, ordering, duplicates, escapes, and numbers;
- expected normalization only around rewritten containers.

### Budgets

Prove deterministic failures for:

- input bytes at limit and limit + 1 before proportional allocation;
- output bytes before partial publication;
- validation/traversal/equality/edit work exhaustion;
- deadline expiry;
- JSONL physical record limit;
- retained-source detachment policy;
- codemode's 512 MiB argument/result policies, 528 MiB single-input adapter frame, and 1,040 MiB result-hook frame, using reduced-size injected policies for combination arithmetic where allocating production maxima would make the test unsafe;
- codemode pending-write base64 chunk packing against the 512 MiB logical-write, 704 MiB physical-batch, and complete encoded 128 MiB per-record policies, including one tombstone key larger than a record.

No public JSON policy contains a nesting limit.

### Shared ownership and sessions

Retain and extend existing pointer-identity tests:

- live mutation/state/document/query/projection/event share records and raw sources;
- lane records share raw fields;
- forks allocate new envelopes and share unchanged raw payloads;
- replay detachment releases unselected buffers;
- reopen promises values/wire, not pointers;
- unknown extensions survive resume, fork, context edit, compaction, export/import, and provider projection;
- lazy materialization and state/persistence-before-event remain unchanged;
- final-owner drop is depth-independent.

The atomic custom-entry batch matrix uses the exact regressions `append_entries_injected_journal_failure_keeps_state_and_events_unchanged`, `append_entries_partial_write_leaves_only_repairable_torn_tail`, `failed_append_entries_publishes_no_state_or_events`, `concurrent_append_entries_batches_do_not_interleave`, `append_entries_is_durable_before_the_first_event`, `append_entries_events_follow_record_order`, `empty_append_entries_is_a_no_op`, `append_entries_preserves_lazy_first_response_materialization`, `append_entries_returns_ids_in_record_order`, `append_entries_persists_the_complete_batch_before_the_first_event`, `failed_batch_sync_publishes_no_events_and_keeps_live_state_unchanged`, and `session_snapshot_preserves_the_canonical_record_handle`.

### Tool and plugin contracts

Cover deep arguments through:

- provider stream assembly;
- prepare and semantic validation;
- ordered hooks and replacement;
- nested execution;
- tool execution and updates;
- result hooks;
- transcript persistence;
- resume and provider replay.

Verify native plugin ABI mismatch and JS `undefined` versus JSON `null`.

### Providers and external adapters

- Snapshot every provider request before hooks, after each hook, and at transport.
- Verify no-op hooks preserve exact deep raw fragments.
- Verify chained replacements receive the previous replacement.
- Exercise reasoning/encrypted replay, SSE, WebSocket, HTTP retry, and explicit content-type precedence.
- Preserve RPC enqueue order, publication barrier, and wire fixtures.
- Preserve transfer JSONL fixtures and ACP/CLI/TUI visible output.

### MCP

Cover adversarially deep:

- protocol `2026-07-28` `server/discover` requests, responses, and capability documents
- tool input/output schemas;
- call arguments;
- structured results and error data;
- resources/prompts/roots;
- single and batch JSON-RPC messages;
- stdio, HTTP JSON, and SSE;
- OAuth refresh/replay and session recovery;
- private credential document version 1, including the 1 MiB cap, sibling lock, atomic replacement, revisions, redaction, and shared refresh ownership
- notification/request interleaving and cleanup.

Named MCP contract tests include `protocol_2026_07_28_is_the_only_accepted_version`, `server_discover_is_the_only_setup_lifecycle`, `discover_request_has_empty_params_and_required_2026_07_28_client_context_meta`, `discover_response_accepts_current_fields_and_server_info_meta`, `discover_rejects_missing_current_supported_version_and_invalid_cache_scope`, `http_requests_apply_current_protocol_and_standard_header_precedence`, `auth_rejection_replays_at_most_once_after_coordinated_refresh`, `sse_replacement_preserves_authoritative_session_and_protocol_metadata`, `delete_cleanup_uses_last_cached_token_and_only_cleanup_headers`, and `delayed_headers_cannot_restore_retired_session_state`.

Named credential tests include `credential_document_rejects_missing_version`, `credential_document_rejects_non_v1_version`, `credential_document_rejects_unversioned_or_foreign_shapes`, `credential_document_v1_golden_round_trip_preserves_vendor_fields_and_pending_state`, `credential_document_version_one_round_trips_without_rmcp_projection`, and `credential_store_preserves_revisions_redaction_cap_lock_atomic_replace_and_shared_refresh`.

### Codemode

- Store and load very-deep values under byte budget.
- Preserve exact JSON across selected-branch reload and disk resume.
- Keep delete-before-set and last-write-wins.
- Cover format-1 one-record and multi-record transactions, a single over-record tombstone key, incomplete selected-branch tips, malformed base64, length mismatch, metadata changes, noncontiguous indexes, post-commit records, branch-before-commit invisibility, exact record-count checks, final-payload commit, batch persistence-before-event ordering, and lazy materialization.
- Distinguish Rust syntax/budget errors from QuickJS materialization/resource errors.
- Retain VM memory, stack, timeout, and output limits.

The exact format regressions are `current_writes_keep_one_record_transaction_shape`, `current_chunks_respect_logical_record_and_batch_limits`, `current_format_supports_one_tombstone_key_larger_than_a_record`, `current_replay_requires_one_final_commit_and_every_index`, `current_replay_rejects_malformed_base64_and_length_mismatch`, `current_replay_rejects_wrong_encoding_in_incomplete_prefix`, `current_replay_rejects_malformed_base64_in_incomplete_prefix`, `current_replay_rejects_wrong_encoded_length_in_incomplete_prefix`, `current_replay_rejects_wrong_logical_length_in_incomplete_prefix`, `current_replay_rejects_count_requiring_more_nonempty_quartets`, `current_replay_rejects_duplicates_conflicts_and_post_commit_chunks`, `branch_ending_before_commit_observes_no_transaction_writes`, `selected_branch_replay_applies_only_current_committed_transactions`, and `delete_then_set_keeps_the_final_set`.

### Differential and static checks

- Differential-test shallow semantic behavior against the current `serde_json::Value` implementation and current Pi fixtures.
- Fuzz validation, cursor traversal, edits, duplicate-member occurrences, and malformed deep input.
- Add source/API audits rejecting generic `Value` in session/message/tool/plugin/provider/RPC/MCP/codemode contracts.
- Add `abi37_exports_exact_current_constructor_symbol_set` to require all four V37 names and reject V26, other versioned, and unsuffixed aliases or exports. Keep `rejects_mismatched_abi_before_resolving_v37_constructor` for rejection order.
- Check cargo features to forbid Struson Serde/simple adapters.
- Benchmark bytes copied, peak allocations, replay, fork, scheduler handoffs, provider construction, MCP dispatch, and codemode load.

## Verification gates

Each stage runs focused tests and affected-package Clippy. Foundational/public-contract stages additionally run:

```text
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
git diff --check
```

Before every edit, run GitNexus upstream impact for the owning symbols and warn on HIGH/CRITICAL. Treat UNKNOWN as unresolved and confirm callers by text search. Before each commit, run non-partial/non-truncated `detect-changes`.

Real-provider credentials are not required; deterministic wire fixtures and local transports remain the default. A targeted opt-in interoperability check may be run separately.

## Documentation and current contracts

Update `docs/architecture.md` to record:

- `JsonDocument` as the canonical arbitrary JSON representation;
- explicit byte/output/work/deadline policy with no independent depth limit;
- raw source/range sharing and detachment;
- shared journal identities retained from Tasks 1–4;
- tool/plugin/provider/native ABI changes;
- pi-owned MCP raw JSON-RPC codec, protocol `2026-07-28`, direct `server/discover`, and private credential document version 1
- Codemode format-1 transactions committed by their final payload record
- exact Pi v4 and product-ordering invariants;
- the allowlisted role of `serde_json::Value` for trusted shallow schemas only.

The old `2026-11-28-session-record-shared-ownership-design.md` remains useful historical rationale for immutable sharing but is superseded wherever it mandates fixed-depth adapters or retains generic `Value` external projections. Its unfinished execution plan is superseded by a new implementation plan after this design is approved.

## Expected outcome

An arbitrary JSON payload is validated once under a named byte/work policy and retained as shared flat bytes. Session, tool, plugin, provider, RPC, MCP, and codemode paths pass handles or validated ranges rather than recursive trees. Unchanged data can travel from wire to journal to event to provider and back without semantic materialization or nesting-proportional native stack use.

Known shallow code remains typed and ergonomic. A specific tool or protocol may reject a shape it does not support, but the generic Rust transport no longer rejects valid JSON solely because it is nested more deeply than an unrelated global constant.
