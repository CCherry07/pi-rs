# Legacy Pi Core MCP Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add C08 acceptance for configured and extension MCP servers, HTTP/session/recovery authority, current OAuth flow and credential-store durability, dynamic publication, and complete cleanup.

**Architecture:** Local stdio, Streamable HTTP, SSE, and authorization fixtures expose deterministic barriers and protocol transcripts. `pi-plugin-mcp` already owns its protocol codec (`protocol/`), peer lifecycle (`peer.rs`), transports (`transport/`), and credential store (`auth/store.rs`) from `main`; C08 stays a thin real-product vertical acceptance layer driving standalone and Node/NAPI products. Align only with Legacy's latest behavior—do not add historical `servers`-envelope or URL-only key migration layers.

**Tech Stack:** Rust `pi-plugin-mcp`, Node conformance fixtures, JSON-RPC/MCP, stdio, HTTP/SSE, local OAuth 2.0/PKCE fixture, file locks and atomic replacement.

**Spec:** `docs/superpowers/specs/2026-11-28-legacy-pi-core-scenario-conformance-design.md`

## Global Constraints

- Inherit all master and prior tranche constraints.
- Configured global/project MCP runs in standalone Rust and Node/NAPI Rust; extension MCP additionally runs through Node/NAPI.
- HTTP authority is dispatch-affine: credential wait/retry re-reads active session before dispatch, while admitted streams retain their opening protocol/session/cursor context.
- Safe resource reads may be retried according to the reviewed policy; ambiguous `tools/call` must never be replayed.
- Response-tail cancellation stops only that tail and does not poison/reinitialize the service.
- Expired transports drain admitted work before deleting only their captured session identity; repeated expiry remains lazy after replacement allowance is exhausted.
- Extension registrations remain generation/session runtime-local and never write `mcp.json`, settings, or session history.
- Disk configured entries override normalized extension namespaces and produce visible diagnostics.
- No real OAuth credential/browser/network is used. Every token and secret is fake and marker-scanned.
- Current-behavior-only rule (2026-12-01): align with Legacy's latest MCP and OAuth behavior without implementing historical `servers`-envelope or URL-only migration layers.

## Review Focus

- A delayed old HTTP response must not overwrite a newer active session ID; Task 3 asserts response-opening authority and final store identity.
- Recovery must never replay a tool side effect even when the first response is ambiguous; Task 3 counts fixture calls and durable results.
- Concurrent OAuth refresh/write access must serialize safely with bounded cancellation and stale-lock recovery; Task 4–5 inspect lock and crash outcomes.
- Killing a store writer must leave either the old or complete new document, never a silently accepted partial credential; Task 5 injects crashes at write/fsync/rename boundaries.
- Removing the final extension MCP registration must retire old connections/observers without exposing an empty `/mcp`; Task 7 inventories commands, transports, callbacks, and scopes.

---

## Task 1: Build deterministic MCP stdio/HTTP/SSE/OAuth fixtures

**Files:**
- Create: `conformance/legacy-pi-core/fixtures/mcp/stdio-server.mjs`
- Create: `conformance/legacy-pi-core/fixtures/mcp/http-server.mjs`
- Create: `conformance/legacy-pi-core/fixtures/mcp/oauth-server.mjs`
- Create: `conformance/legacy-pi-core/fixtures/mcp/control.mjs`
- Create: `conformance/legacy-pi-core/test/mcp-fixtures.test.mjs`

**Interfaces:**
- Produces `McpFixture.start(options)` with endpoints/control barriers and transcript methods `requests()`, `sessions()`, `toolCalls()`, `resourceReads()`, `openStreams()`, `release(name)`, and `close()`.
- Supports JSON response, SSE response, GET resume stream, session rotation/404/expiry, delayed tail, malformed events, auth challenge/token/refresh/logout, and child-process lifecycle.

- [ ] **Step 1: Write failing fixture self-tests**

Use a small reference JSON-RPC client to assert initialize/list/call/read/prompt, ordered SSE metadata/data, session capture/rotation, resume cursor, 401 challenge, refresh, explicit DELETE, stdio shutdown, barriers, and zero open streams/children/listeners after repeated close.

- [ ] **Step 2: Verify desired-red**

Run: `node --test conformance/legacy-pi-core/test/mcp-fixtures.test.mjs`

Expected: FAIL because fixtures are missing.

- [ ] **Step 3: Implement fixtures**

All state transitions occur after explicit control commands; no timing sleep determines correctness. Log hashes/redacted headers rather than token bodies, while preserving raw protocol bodies in protected run-local evidence for the marker scanner.

- [ ] **Step 4: Verify and commit**

Run focused test and commit as `test(conformance): add deterministic MCP fixtures`.

## Task 2: Implement C08-01/02 configured transports, exposure, schema, and partial startup

**Files:**
- Create: `conformance/legacy-pi-core/scenarios/C08-01.mjs`
- Create: `conformance/legacy-pi-core/scenarios/C08-02.mjs`
- Create: `conformance/legacy-pi-core/test/C08-configured.test.mjs`
- Modify only on observed failure: `plugins/features/pi-plugin-mcp/src/config.rs`, `library.rs`, `library/supervised.rs`, `plugin/manager.rs`, `apps/pi-cli/src/mcp_commands.rs`, and focused tests

**Interfaces:**
- Consumes Task 1 fixtures and C01 project tree.
- Produces semantic inventory records for server scope/source/status, qualified tool/resource/prompt names, exposure decision, and output schema.

- [ ] **Step 1: Write failing configured-MCP tests**

C08-01 asserts global/project stdio and HTTP JSON/SSE connection, trust/precedence, ordered folded caller headers, tool/resource/prompt discovery, and real invocation. C08-02 asserts one healthy plus one failing server still exposes healthy inventory, exposure policy/qualified naming/output-schema projection, visible failure diagnostics, and cleanup.

- [ ] **Step 2: Verify desired-red**

Run: `node --test conformance/legacy-pi-core/test/C08-configured.test.mjs`

Expected: FAIL because scenarios are absent.

- [ ] **Step 3: Implement real-product scenarios**

Configure products through isolated `mcp.json`; never call `McpLibrary` directly for acceptance. Capture `/mcp`/inventory presentation and fixture protocol transcripts.

- [ ] **Step 4: Verify owner and formal evidence**

```bash
cargo test --locked -p pi-plugin-mcp
cargo test --locked -p pi-cli --test mcp_management
node --test conformance/legacy-pi-core/test/C08-configured.test.mjs
node scripts/check-legacy-pi-core.mjs formal --manifest "$CORE_MANIFEST" --scenario C08-01 --scenario C08-02 --legacy-dir "$LEGACY_PI_DIR" --rust-cli "$RUST_PI" --node-cli "$NODE_PI" --native-binding "$PI_RS_NATIVE_BINDING_UNDER_TEST" --receipt-dir "$CORE_RECEIPTS/mcp-c08-configured-formal"
```

- [ ] **Step 5: Commit**

Commit as `test(conformance): cover configured MCP servers`.

## Task 3: Implement C08-03/04/05 HTTP authority, safe recovery, expiry, reconnect, and shutdown

**Files:**
- Create: `conformance/legacy-pi-core/scenarios/C08-03.mjs`
- Create: `conformance/legacy-pi-core/scenarios/C08-04.mjs`
- Create: `conformance/legacy-pi-core/scenarios/C08-05.mjs`
- Create: `conformance/legacy-pi-core/test/C08-http-recovery.test.mjs`
- Modify only on observed failure: `plugins/features/pi-plugin-mcp/src/http_client/`, `http_transport/`, `client/request.rs`, `client/retry.rs`, `client/lifetime.rs`, `client/recovery.rs`, and focused tests

**Interfaces:**
- Produces request/stream records that bind each dispatch to protocol version, session ID, cursor, operation kind, retry reason, cleanup identity, and call count.

- [ ] **Step 1: Write failing C08-03 tests**

Assert HTTP JSON/SSE framing, CR/LF/CRLF and chunk boundaries, bootstrap protocol negotiation, successful early session capture, rejected response non-authority, credential-wait late authority, GET resume with current session and originating protocol/cursor, tail affinity, and cancellation after primary reply.

- [ ] **Step 2: Write failing C08-04/05 tests**

Assert safe resource retry after repair, exactly one `tools/call` side effect under ambiguous response, lazy expired-session replacement, repeated expiry without eager third setup, explicit reconnect, session 404 replacement, admitted-work drain before DELETE, captured-identity cleanup, and shutdown with zero streams/tasks/listeners.

- [ ] **Step 3: Verify desired-red**

Run: `node --test conformance/legacy-pi-core/test/C08-http-recovery.test.mjs`

Expected: FAIL because vertical scenarios are absent; if current product diverges, preserve the first failure receipt.

- [ ] **Step 4: Add owning red regressions for actual differences**

Before editing, run GitNexus impact for the precise transport/recovery symbol. Reproduce the divergence in `http_transport/tests`, `http_client/tests`, or `client/recovery_tests`; prove old behavior fails; implement the smallest fix; retain red/green command output.

- [ ] **Step 5: Verify owner and formal evidence**

```bash
cargo test --locked -p pi-plugin-mcp http_transport -- --nocapture
cargo test --locked -p pi-plugin-mcp recovery -- --nocapture
node --test conformance/legacy-pi-core/test/C08-http-recovery.test.mjs
node scripts/check-legacy-pi-core.mjs formal --manifest "$CORE_MANIFEST" --scenario C08-03 --scenario C08-04 --scenario C08-05 --legacy-dir "$LEGACY_PI_DIR" --rust-cli "$RUST_PI" --node-cli "$NODE_PI" --native-binding "$PI_RS_NATIVE_BINDING_UNDER_TEST" --receipt-dir "$CORE_RECEIPTS/mcp-c08-http-formal"
```

Expected: no replayed tool call and no leaked tail/session cleanup.

- [ ] **Step 6: Commit**

Commit harness as `test(conformance): cover MCP HTTP recovery`; commit each owning fix separately.

## Task 4–5 (Simplified 2026-12-01): Verify current OAuth credential-store durability and locking

> Historical `servers`-envelope migration, URL-only key takeover, and Legacy `proper-lockfile` disk-sharing tasks were retired under the greenfield/current-behavior-only rule. `plugins/features/pi-plugin-mcp/src/auth/store.rs` and `auth/refresh.rs` already exist on `main`.

**Files:**
- Inspect/modify only on observed failure: `plugins/features/pi-plugin-mcp/src/auth/store.rs`, `plugins/features/pi-plugin-mcp/src/auth/refresh.rs`, `plugins/features/pi-plugin-mcp/src/auth/store_tests.rs`
- Create if needed: `plugins/features/pi-plugin-mcp/tests/auth_store_durability.rs`

**Checks:**
- Namespaced save/load/remove isolation (same URL, different server names), client registration, token expiry, pending PKCE state, concurrent refresh coalescing, bounded/cancellable lock wait, stale-lock recovery, protected file permissions, atomic temp-file/fsync/rename crash safety, and redacted malformed-input errors.

## Task 6: Implement C08-06 OAuth login/logout/refresh/crash evidence

**Files:**
- Create: `conformance/legacy-pi-core/scenarios/C08-06.mjs`
- Create: `conformance/legacy-pi-core/test/C08-oauth.test.mjs`
- Modify only on observed failure: `apps/pi-cli/src/mcp_oauth.rs`, `apps/pi-cli/src/mcp_oauth/`, `plugins/features/pi-plugin-mcp/src/auth.rs`, `auth/refresh.rs`

**Interfaces:**
- Consumes OAuth server fixture and current credential store.
- Produces login challenge/callback/refresh/logout/store/crash records with token values redacted.

- [ ] **Step 1: Write failing C08-06 tests**

Assert local browser URL/callback and pasted redirect paths, cancellation, client metadata/DCR variant, token save/use, concurrent refresh coalescing, step-up challenge where supported, logout, killed refresh holder recovery, and no token marker in any output.

- [ ] **Step 2: Verify desired-red**

Run: `node --test conformance/legacy-pi-core/test/C08-oauth.test.mjs`

Expected: FAIL because C08-06 scenario is absent.

- [ ] **Step 3: Implement through real `/mcp` and CLI login/logout surfaces**

Inject a fake browser opener; never launch the user's browser. Bind callbacks only to loopback. Record store bytes under run-local restricted evidence and semantic redactions separately.

- [ ] **Step 4: Verify formal and commit**

Run MCP auth owner tests, C08-06 Node test, same-run formal comparison, and secret scan. Commit as `test(conformance): cover MCP OAuth interoperability`.

## Task 7: Implement C08-07 dynamic registration, precedence, scope, and observer retirement

**Files:**
- Create: `conformance/legacy-pi-core/scenarios/C08-07.mjs`
- Create: `conformance/legacy-pi-core/test/C08-dynamic.test.mjs`
- Modify only on observed failure: `packages/pi/src/mcp-servers.ts`, extension host/protocol, `domains/coding/src/dynamic_mcp.rs`, `domains/coding/src/generation.rs`, MCP manager/lifecycle tests

**Interfaces:**
- Consumes C07 lifecycle fixture and MCP fixtures.
- Produces extension registration snapshots, generation/scope revisions, visible override diagnostics, `/mcp` inventory, observer callback records, and resource cleanup inventory.

- [ ] **Step 1: Write failing C08-07 tests**

Assert register/replace/unregister ownership and namespace normalization; configured global/trusted-project precedence; relative cwd/session path semantics; whole-generation publication at idle boundary; ordinary reload overlay replay without false change event; full snapshot after actual mutation; new/resume/fork fresh scope isolation; failed notification rollback; final removal publishes lifecycle-only candidate, removes `/mcp` if otherwise empty, retires observer/connection, and leaves no disk/history mutation.

- [ ] **Step 2: Verify desired-red**

Run: `node --test conformance/legacy-pi-core/test/C08-dynamic.test.mjs`

Expected: FAIL because C08-07 vertical scenario is absent.

- [ ] **Step 3: Add owning regressions for actual mismatches, then fix minimally**

Use existing DynamicMcpRegistry revision transactions and replacement barriers. Do not add scenario-name branches or mutate live registries.

- [ ] **Step 4: Verify Node/bridge/Rust/formal evidence**

```bash
(cd packages/pi && npm test && npm run build:native && env -u PI_RS_NATIVE_BINDING npm run test:bridge)
cargo test --locked -p pi-coding mcp
cargo test --locked -p pi-plugin-mcp
node --test conformance/legacy-pi-core/test/C08-dynamic.test.mjs
node scripts/check-legacy-pi-core.mjs formal --manifest "$CORE_MANIFEST" --scenario C08-07 --legacy-dir "$LEGACY_PI_DIR" --rust-cli "$RUST_PI" --node-cli "$NODE_PI" --native-binding "$PI_RS_NATIVE_BINDING_UNDER_TEST" --receipt-dir "$CORE_RECEIPTS/mcp-c08-dynamic-formal"
```

- [ ] **Step 5: Commit**

Commit as `test(conformance): cover dynamic MCP lifecycle`; keep fixes separate.

## Task 8: Run official fixture conformance, update ledger, and gate C08 in CI

**Files:**
- Modify: `docs/mcp-post-auth-gap-matrix.md`
- Modify: `conformance/legacy-pi-core/README.md`
- Modify: `.github/workflows/ci.yml`
- Modify: `docs/architecture.md` for any accepted auth/storage/lifecycle invariant

- [ ] **Step 1: Add fixture-only official conformance command**

Expose it through `scripts/check-legacy-pi-core.mjs` as supporting evidence with its own oracle/tool version and receipt; it cannot substitute for C08 product cells.

- [ ] **Step 2: Add routine C08 CI shards**

Linux runs full baseline C08; macOS runs stdio/process cleanup; Windows runs stdio/path/header subset. Node dynamic cells build the local native binding and unset stale external binding.

- [ ] **Step 3: Run tranche gate**

```bash
node --test conformance/legacy-pi-core/test/{mcp-fixtures,mcp-auth-store-corpus,C08-configured,C08-http-recovery,C08-oauth,C08-dynamic}.test.mjs
cargo test --locked -p pi-plugin-mcp -p pi-coding -p pi-cli
cargo clippy --locked -p pi-plugin-mcp -p pi-coding -p pi-cli --all-targets -- -D warnings
(cd packages/pi && npm run check && npm test && npm run build:native && env -u PI_RS_NATIVE_BINDING npm run test:bridge)
cargo fmt --all -- --check
git diff --check
```

Run full workspace tests/Clippy because auth storage and generation lifecycle are foundational.

- [ ] **Step 4: Update evidence without rewriting history**

Append current exact counts/receipts and remaining Failed/Blocked/P entries. Preserve older oracle revisions and earlier failure receipts verbatim.

- [ ] **Step 5: Run complete GitNexus change detection and commit**

Commit CI/docs as `ci: gate legacy MCP scenarios` after non-partial/non-truncated analysis.
