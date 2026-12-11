# `pi-plugin-feishu` Phase 2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver `plugins/channels/pi-plugin-feishu` — a pure-Rust, single-binary native Feishu `ChannelPlugin` (outbound WebSocket `pbbp2`, CardKit v1 streaming + `PATCH` fallback, `<3s` `card.action.trigger` approvals/revisions, 1A+2A thread routing, bidirectional attachments/images, `read_thread_context`) together with minimal domain-neutral host bridges in `pi-plugin`, `pi-daemon`, `pi-coding`, and `pi-cli`.

**Architecture:** Extend `pi-plugin` / `pi-daemon` / `pi-coding` only with vendor-neutral contracts (outbound attachments + SQLite v2 migration + path fence, 300ms `live_events_tx -> update_live_progress` throttle bridge, `AdmitOutcome::Paired` auto-receipt, `pi-media` multimodal image feeding). Implement all Feishu protocol, CardKit/PATCH rendering, attachment I/O, and thread context inside a first-party crate `plugins/channels/pi-plugin-feishu` (`rlib` wired into `apps/pi-cli` via `0600` `<agent_dir>/channels.json` + env fallback, plus optional `native` `cdylib` feature), verified end-to-end offline by a local Mock Feishu Open Platform Server.

**Tech Stack:** Rust 2024 (`rustc 1.98+`), `pi-plugin` (`features = ["channel"]`, `CHANNEL_PLUGIN_ABI_VERSION = 2`), `pi-daemon` (`rusqlite` WAL), `pi-media`, `reqwest 0.13` (`json`, `multipart`, `rustls-no-provider`), `tokio-tungstenite 0.30` (`rustls-tls-native-roots`), hand-rolled zero-`protoc` protobuf v3 `pbbp2` wire codec, `axum 0.8` (`ws`) test mock server.

**Spec:** [`docs/superpowers/specs/2026-12-11-pi-plugin-feishu-design.md`](../specs/2026-12-11-pi-plugin-feishu-design.md)

## Global Constraints

1. **Inward Dependency DAG (`crates/pi/tests/dependency_graph.rs`)**: `crates/pi-core`, `crates/pi-plugin`, and `crates/pi-daemon` MUST contain zero Feishu-specific symbols, structs, URLs, or dependencies; `crates/pi-plugin` (`channel`) keeps zero HTTP/WS/SQLite dependencies; `plugins/channels/pi-plugin-feishu` is wired only in `apps/pi-cli`.
2. **ABI Safety**: Adding `attachments` to `OutboundDelivery` changes its Rust layout across `cdylib` boundaries, so `CHANNEL_PLUGIN_ABI_VERSION` bumps from `1` to `2` (leaving `NATIVE_PLUGIN_ABI_VERSION = 45` intact for non-channel plugins).
3. **3-Second WebSocket ACK Hard Ceiling**: Never block a `pbbp2` `method = 1` ACK on LLM execution or slow attachment downloads (use the 1.2s fast-path budget, ACK first on timeout, finish download asynchronously, then call `runtime.admit`).
4. **Zero Media Blobs in SQLite**: `state.db` stores only `0700`/`0600` local file path references under `<agent_dir>/daemon/attachments/`, never raw image/file bytes or base64 strings.
5. **Guaranteed CardKit Streaming Close**: Every exit path (`DirectReply`, `Completed`, `Failed`, `Interrupted`, `AwaitingApproval`) MUST issue `PATCH /open-apis/cardkit/v1/cards/:card_id/settings` with `streaming_mode: false` when a CardKit card is active.
6. **Fail-Closed Attachment Exfiltration & Secret Redaction**: `GuestOncall` hard-denies all outbound `path` attachments and non-image inbound file path exposure; `Owner` canonicalizes outbound `path` against allowed roots and blocks `~/.ssh`, `~/.aws`, `<agent_dir>/{auth.json,mcp-auth.json,channels.json,daemon/state.db}`, and `.env*`; `app_secret` and `tenant_access_token` must never appear in logs, errors, `Debug` output, or SQLite.
7. **0600 Config Permissions**: `<agent_dir>/channels.json` is rejected with `DaemonError::InvalidInput` if group/other permissions (`mode & 0o077 != 0`) or symlinked.

## Review Focus

1. **Mid-run expired/invalid `tenant_access_token` (`401` / `99991663` / `99991668`)**: Must invalidate cache, single-flight refresh once, and transparently retry the failed REST request without dropping cards or leaking the secret (pinned in Task 3).
2. **Malformed `card.action.trigger` or empty `revise_instruction` form submission**: Must synchronously return a `<3s` warning `{ toast }` without panicking, without triggering Feishu `200340` loading errors, and without admitting invalid events into `DurableInbox` (pinned in Task 4).
3. **Oversized (>28KB) Markdown reply while a CardKit streaming card is active**: Must finalize the active card with chunk 1 + close `streaming_mode: false`, then post chunks 2..N via `reply_in_thread: true` without splitting inside a multi-byte UTF-8 char or fenced code block (pinned in Task 5).
4. **Symlink / path-traversal exfiltration via `outbox_send` attachment `path`** (e.g., workspace symlink targeting `~/.ssh/id_rsa` or `<agent_dir>/channels.json`): Must `fs::canonicalize` BEFORE checking allowed roots and sensitive denylist, rejecting before inserting any `outbox_items` row (pinned in Task 1).
5. **Streaming card close on `RunFinished(error)` / `Interrupted` and atomic `pi daemon reload` rollback**: Must close `streaming_mode: false` on error/interrupt paths, and a malformed `channels.json` during `pi daemon reload` must preserve the live WebSocket generation without disconnecting or printing `appSecret` (pinned in Tasks 5 & 6).

---

## File Structure Map

- **Contract & Daemon Host Extensions**
  - Modify: `crates/pi-plugin/src/channel/{types.rs, mod.rs}`, `crates/pi-plugin/src/native.rs`, `crates/pi-plugin/docs/native.md`
  - Modify: `crates/pi-daemon/src/{store.rs, outbox.rs, tools.rs, ipc.rs, engine.rs, lib.rs}`
  - Modify: `domains/coding/Cargo.toml`, `domains/coding/src/daemon_host/mod.rs`, `domains/coding/tests/integration/daemon_sessions.rs`
- **First-Party Native Feishu Channel Crate**
  - Modify: `Cargo.toml`
  - Create: `plugins/channels/pi-plugin-feishu/Cargo.toml`
  - Create: `plugins/channels/pi-plugin-feishu/src/{lib.rs, auth.rs, ws_proto.rs, ws_client.rs, inbound.rs, attachments.rs, cards.rs, outbound.rs, thread_context.rs}`
  - Create: `plugins/channels/pi-plugin-feishu/tests/feishu_mock_e2e.rs`
- **CLI Wiring & Docs**
  - Modify: `apps/pi-cli/Cargo.toml`, `apps/pi-cli/src/commands/daemon.rs`, `apps/pi-cli/tests/daemon_lifecycle.rs`
  - Modify: `docs/architecture.md`, `apps/pi-cli/README.md`

---

### Task 1: Domain-Neutral Outbound Attachments Contract, SQLite v2 Migration & `OutboxSendTool` Security Fence

**Files:**
- Modify: `crates/pi-plugin/src/channel/types.rs`
- Modify: `crates/pi-plugin/src/channel/mod.rs`
- Modify: `crates/pi-plugin/src/native.rs`
- Modify: `crates/pi-daemon/src/store.rs`
- Modify: `crates/pi-daemon/src/outbox.rs`
- Modify: `crates/pi-daemon/src/tools.rs`
- Modify: `crates/pi-daemon/src/lib.rs`
- Test: `crates/pi-daemon/src/{store.rs, outbox.rs, tools.rs}`

**Interfaces:**
- Produces in `pi_plugin::channel`:
  - `pub enum OutboundAttachmentKind { Image, File }` (serde `camelCase`)
  - `pub struct OutboundAttachment { pub name: String, pub path: String, pub mime_type: Option<String>, pub kind: OutboundAttachmentKind }` (serde `camelCase`)
  - `OutboundDelivery.attachments: Vec<OutboundAttachment>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`), `OutboundDelivery::with_attachments(self, Vec<OutboundAttachment>) -> Self`, `OutboundDelivery::with_reply_to_message_id(self, impl Into<String>) -> Self`
  - `CHANNEL_PLUGIN_ABI_VERSION: u32 = 2`
- Produces in `pi_daemon`:
  - `SCHEMA_VERSION: i32 = 2` (`outbox_items.attachments_json TEXT NOT NULL DEFAULT '[]'`, idempotent migration from v1)
  - `OutboxRecord.attachments: Vec<OutboundAttachment>`, `OutboxEnqueueRequest.attachments: Vec<OutboundAttachment>`, `OutboxEnqueueRequest::with_attachments(self, Vec<OutboundAttachment>) -> Self`
  - `RunOutboxContext::with_allowed_attachment_roots(self, Vec<PathBuf>) -> Self`, `RunOutboxContext::allowed_attachment_roots(&self) -> &[PathBuf]`
  - `OutboxAttachmentRef.path: Option<String>` + `validate_outbound_attachment_path(raw_path: &str, name: &str, allowed_roots: &[PathBuf], agent_dir: Option<&Path>) -> Result<OutboundAttachment, DaemonError>`
  - Constants: `MAX_OUTBOUND_IMAGE_BYTES = 10 * 1024 * 1024`, `MAX_OUTBOUND_FILE_BYTES = 30 * 1024 * 1024`, `MAX_OUTBOUND_ATTACHMENTS = 8`

- [ ] **Step 1: Write failing tests for v1→v2 SQLite migration, `OutboundDelivery.attachments` round-trip, and attachment security fence (including Review Focus #4 symlink escape)**

In `crates/pi-daemon/src/store.rs` tests:
- `migrates_v1_state_db_to_v2_adding_outbox_attachments_json`: create a real v1 `state.db` (`PRAGMA user_version = 1` with `outbox_items` lacking `attachments_json` and 1 existing row), reopen via `DaemonStore::open`, assert `schema_version() == 2` and existing row reads `attachments_json == "[]"`.

In `crates/pi-daemon/src/tools.rs` tests:
- `outbox_send_validates_outbound_attachment_fence_and_blocks_symlinks_and_guest_oncall`:
  - `GuestOncall` calling `outbox_send` with `attachments: [{ name: "a.png", path: "<ws>/a.png" }]` returns `Err(ToolError::ExecutionFailed(..))` and inserts **0** `outbox_items` rows.
  - `Owner` calling `outbox_send` with a valid PNG inside workspace (`allowed_attachment_roots`) succeeds, persists `OutboundAttachment { kind: Image, .. }` in `outbox_items`, and `OutboxRecord::to_outbound_delivery()` carries it.
  - `Owner` passing a workspace symlink pointing to a sensitive file outside roots (`~/.ssh/id_rsa` / `<agent_dir>/channels.json` / `.env` / `auth.json` / `mcp-auth.json` / `daemon/state.db`), an empty 0-byte file, a >10 MiB image, a >30 MiB file, or 9 attachments fails closed with **0** `outbox_items` rows inserted.

- [ ] **Step 2: Run targeted tests to verify they fail**

Run: `cargo test -p pi-daemon migrates_v1_state_db_to_v2 outbox_send_validates_outbound_attachment_fence`
Expected: FAIL (missing `OutboundAttachment`, `attachments` field, `SCHEMA_VERSION == 1`).

- [ ] **Step 3: Implement `OutboundAttachment` contract, `CHANNEL_PLUGIN_ABI_VERSION = 2`, SQLite v2 migration, `OutboxRecord`/`OutboxEnqueueRequest` persistence, and `OutboxSendTool` fence**

- In `crates/pi-plugin/src/channel/types.rs` & `mod.rs`: define & re-export `OutboundAttachmentKind`, `OutboundAttachment`, add `attachments` to `OutboundDelivery` with `with_attachments` and `with_reply_to_message_id`.
- In `crates/pi-plugin/src/native.rs`: bump `CHANNEL_PLUGIN_ABI_VERSION` to `2` (update any unit test asserting `== 1`).
- In `crates/pi-daemon/src/store.rs`: bump `SCHEMA_VERSION = 2`; add `attachments_json TEXT NOT NULL DEFAULT '[]'` to `SCHEMA_V1_DDL` for fresh DBs and run an idempotent `PRAGMA table_info(outbox_items)` check + `ALTER TABLE outbox_items ADD COLUMN attachments_json TEXT NOT NULL DEFAULT '[]'` when `user_version == 1`.
- In `crates/pi-daemon/src/outbox.rs`: wire `attachments` into `OutboxRecord`, `OutboxEnqueueRequest`, `INSERT`/`SELECT` queries, and `to_outbound_delivery`; add `allowed_attachment_roots: Vec<PathBuf>` and optional `agent_dir: Option<PathBuf>` to `RunOutboxContext`.
- In `crates/pi-daemon/src/tools.rs`: add `path: Option<String>` to `OutboxAttachmentRef` and JSON schema; enforce `GuestOncall` hard-deny, canonicalize via `fs::canonicalize`, check allowed root containment, explicit sensitive denylist (`.ssh`, `.aws`, `.env` / `.env.*`, `auth.json`, `mcp-auth.json`, `channels.json`, `daemon/state.db`), regular non-empty file, inferred `Image` vs `File` kind & MIME by extension/magic header, and `10MB` / `30MB` / `8` caps before calling `outbox.enqueue`.

- [ ] **Step 4: Run tests and boundary checks**

Run: `cargo test -p pi-plugin --all-features && cargo test -p pi-plugin-manager --all-features && cargo test -p pi-daemon && cargo test -p pi --test dependency_graph`
Expected: PASS (0 failures, `dependency_graph` 12/12).

- [ ] **Step 5: Commit**

```bash
git add crates/pi-plugin crates/pi-plugin-manager crates/pi-daemon
git commit -m "feat(plugin,daemon): add outbound attachment contract, SQLite v2 migration, and outbox attachment security fence"
```

---

### Task 2: Host Bridges — 300ms Live Progress Bridge, `AdmitOutcome::Paired` Auto-Receipt & Coding Multimodal Inbound Attachments

**Files:**
- Modify: `crates/pi-daemon/src/ipc.rs`
- Modify: `crates/pi-daemon/src/engine.rs`
- Modify: `domains/coding/Cargo.toml`
- Modify: `domains/coding/src/daemon_host/mod.rs`
- Modify: `domains/coding/tests/integration/daemon_sessions.rs`
- Test: `crates/pi-daemon/src/ipc.rs`, `domains/coding/tests/integration/daemon_sessions.rs`

**Interfaces:**
- Consumes: Task 1's `RunOutboxContext::with_allowed_attachment_roots`, `OutboundDelivery::with_reply_to_message_id`
- Produces:
  - `DaemonLiveEvent::RunStarted` gains `#[serde(default, skip_serializing_if = "Option::is_none")] pub thread: Option<ThreadKey>` and `#[serde(default, skip_serializing_if = "Option::is_none")] pub reply_to_message_id: Option<String>` (wire backward-compatible)
  - `DaemonEngineOptions.progress_throttle_interval: Duration` (default `Duration::from_millis(300)`)
  - `DaemonEngine` background progress bridge forwarding throttled `RunProgressView` updates + immediate terminal flushes (`AwaitingApproval`, `Completed`, `Failed`, `Interrupted`) to `ChannelPluginDriver::update_live_progress`
  - `NotifyingInboxSink::admit` auto-enqueues a `DirectReply` confirmation message to `DurableOutbox` when `AdmitOutcome::Paired` occurs (telling the owner pairing succeeded + `/stop` and `/adopt` shortcuts)
  - `CodingDaemonSessionRunner::execute_claim_inner` populates `reply_to_message_id`, `allowed_attachment_roots`, and converts local `image/*` `InboundAttachment`s via `pi_media::image::process_image` into `SessionInput::text(...).with_images(images)` (both `Owner` & `GuestOncall` can inspect images; only `Owner` receives local non-image file path hints)

- [ ] **Step 1: Write failing tests for 300ms progress bridge, `AdmitOutcome::Paired` receipt, and multimodal image feeding**

In `crates/pi-daemon/src/ipc.rs` tests:
- `engine_bridges_live_events_to_channel_progress_with_throttle_and_terminal_flush`: emit `RunStarted` (with `thread` + `reply_to_message_id`), rapid `TextDelta`/`ToolStart`/`ToolEnd`, and `RunFinished`; assert `LocalWebhookChannelPlugin::progress_updates()` receives throttled updates carrying `LiveProgressTarget.external_message_id` and a final `RunProgressStage::Completed` (and verify a second run ending with `error: Some(...)` flushes `RunProgressStage::Failed`, and `ApprovalRequested` flushes `RunProgressStage::AwaitingApproval`).
- `pairing_code_redemption_through_engine_enqueues_confirmation_outbox_delivery`: issue a 6-digit code via `client.pair(Some("local-webhook"), false, None)`, send that 6-digit code through the channel's `InboxSink`, assert `LocalWebhookChannelPlugin::deliveries()` receives a `DirectReply` confirmation mentioning `/stop` and `/adopt`.

In `domains/coding/tests/integration/daemon_sessions.rs`:
- `inbound_image_attachments_reach_multimodal_provider_while_guest_strips_non_image_files`:
  - Send `InboundKind::Prompt` containing 1 real local PNG file (`image/png`) + 1 local `.log` file (`text/plain`) as `Owner`, assert the captured OpenAI request contains a `data:image/png;base64,...` image content block AND the `.log` path hint, while SQLite `inbox_events` contains ONLY the file path (no base64).
  - Repeat as `GuestOncall` in an allowlisted Oncall group: assert the PNG image reaches the multimodal request (`image_url`), while the non-image `.log` path is stripped and never exposed in the prompt.

- [ ] **Step 2: Run targeted tests to verify they fail**

Run: `cargo test -p pi-daemon engine_bridges_live_events pairing_code_redemption_through_engine && cargo test -p pi-coding --test integration inbound_image_attachments`
Expected: FAIL (not yet implemented).

- [ ] **Step 3: Implement host bridges in `crates/pi-daemon` and `domains/coding`**

- In `crates/pi-daemon/src/ipc.rs`: add optional `thread` and `reply_to_message_id` fields to `DaemonLiveEvent::RunStarted` (updating both `Serialize` and the `NonMessageEvent` `Deserialize` helper).
- In `crates/pi-daemon/src/engine.rs`:
  - Add `pub progress_throttle_interval: Duration` (default `300ms`) to `DaemonEngineOptions`.
  - Update `NotifyingInboxSink` to call `DurableInbox::admit(&self.inbox, envelope, now_ms)` directly; on `AdmitOutcome::Paired { default_route, .. }`, enqueue a `DirectReply` confirmation into `self.outbox` (with `reply_to_message_id` from the pairing message) and call `self.wake_notify.notify_one()`.
  - Spawn a clean background progress-bridge task in `BoundDaemonEngine::run` subscribing to `state.live_events_tx.subscribe()`, tracking per-`session_id` run state (`LiveProgressTarget`, `started_at`, `stage`, `assistant_preview`, `recent_tool_cards`, `dirty`), ticking at `progress_throttle_interval` to call `channel_driver.update_live_progress` ONLY when the target channel advertises `capabilities().live_progress == true` and state is dirty, and immediately flushing terminal states (`AwaitingApproval`, `Completed`, `Failed`, `Interrupted`) before removing finished runs. Ensure clean shutdown on `stop_signal`.
- In `domains/coding/Cargo.toml` & `domains/coding/src/daemon_host/mod.rs`:
  - Add `pi-media.workspace = true` to `domains/coding/Cargo.toml` (if not already present).
  - Pass `thread: Some(target_thread.clone())` and `reply_to_message_id` into `DaemonLiveEvent::RunStarted` and `RunOutboxContext`.
  - Set `allowed_attachment_roots` on `RunOutboxContext` for `Owner` (`[active_workspace_roots..., <agent_dir>/daemon/attachments, std::env::temp_dir()]`) and `agent_dir` for denylist validation; keep empty for `GuestOncall`.
  - In `execute_claim_inner`, collect local `InboundAttachment`s across `claim.envelopes`: read & process `image/*` files via `pi_media::image::process_image(&bytes, &ImagePolicy::default())` into `Vec<ImageContent>` and call `cached.session.current().prompt(SessionInput::text(prompt_text).with_images(images))`; for non-image attachments, append read-only path lines ONLY when `!is_guest_oncall`.

- [ ] **Step 4: Run tests**

Run: `cargo test -p pi-daemon && cargo test -p pi-coding --test integration daemon_sessions && cargo test -p pi --test dependency_graph`
Expected: PASS (0 failures).

- [ ] **Step 5: Commit**

```bash
git add crates/pi-daemon domains/coding
git commit -m "feat(daemon,coding): add 300ms live progress bridge, pairing auto-receipt, and multimodal inbound attachments"
```

---

### Task 3: `plugins/channels/pi-plugin-feishu` Crate Scaffold, Auth/Bot Identity (`auth.rs`), and `pbbp2` Wire Codec + WebSocket Long-Connection Client (`ws_proto.rs`, `ws_client.rs`)

**Files:**
- Modify: `Cargo.toml`
- Create: `plugins/channels/pi-plugin-feishu/Cargo.toml`
- Create: `plugins/channels/pi-plugin-feishu/src/lib.rs` (options + module roots)
- Create: `plugins/channels/pi-plugin-feishu/src/auth.rs`
- Create: `plugins/channels/pi-plugin-feishu/src/ws_proto.rs`
- Create: `plugins/channels/pi-plugin-feishu/src/ws_client.rs`
- Test: unit tests in `auth.rs`, `ws_proto.rs`, `ws_client.rs`

**Interfaces:**
- Produces in `pi_plugin_feishu`:
  - `pub const FEISHU_CHANNEL_ID: &str = "feishu";`
  - `pub enum FeishuCardMode { Auto, CardKit, Patch }` (`camelCase`, default `Auto`)
  - `pub struct FeishuOptions` (`enabled`, `channel_id`, `domain`, `app_id`, `app_secret`, `app_secret_env`, `card_mode`, `follow_up_without_mention`, `throttle_ms`, `max_inbound_image_bytes`, `max_inbound_file_bytes`, `image_only_debounce_ms`, `attachment_retention_days`, custom `Debug` redacting `app_secret`, `resolve_base_url()`, `resolve_app_secret()`)
  - `pub(crate) struct FeishuAuthClient` (`tenant_access_token(&self) -> Result<String, FeishuApiError>`, `invalidate_token(&self, stale: &str)`, `with_bearer_retry(...)`, `bot_open_id(&self) -> Result<Option<String>, FeishuApiError>`)
  - `pub(crate) struct Pbbp2Header { pub key: String, pub value: String }`, `pub(crate) struct Pbbp2Frame { pub seq_id: u64, pub log_id: u64, pub service: i32, pub method: i32, pub headers: Vec<Pbbp2Header>, pub payload_encoding: String, pub payload_type: String, pub payload: Vec<u8>, pub log_id_new: String }` (`encode(&self) -> Vec<u8>`, `decode(&[u8]) -> Result<Self, ProtoError>`, `header(&self, key: &str) -> Option<&str>`, `set_header(...)`)
  - `pub(crate) struct FragmentAssembler` (`push(message_id, sum, seq, payload, now) -> Option<Vec<u8>>`, TTL eviction)
  - `pub(crate) struct WsDataDispatchOutcome { pub code: i32, pub data_json: Option<serde_json::Value> }`
  - `pub(crate) async fn run_feishu_ws_loop<H, Fut>(client: FeishuAuthClient, cancel: AbortSignal, handler: H) -> Result<(), PluginError>`

- [ ] **Step 1: Add crate to workspace and write failing unit tests in `auth.rs`, `ws_proto.rs`, and `ws_client.rs`**

Tests to write:
- `auth.rs`:
  - `token_cache_refreshes_before_expiry_and_retries_once_on_99991663_without_leaking_secret` (Review Focus #1: mock HTTP server returns expired token error `99991663` on first call, fresh token on refresh, succeeds on retry; asserts `Debug` and error strings never contain `app_secret` or token).
  - `bot_identity_caches_bot_open_id_and_resolves_feishu_lark_and_custom_domains`.
- `ws_proto.rs`:
  - `pbbp2_frame_roundtrips_all_nine_fields_including_varints_and_repeated_headers` (exact protobuf v3 tag numbers 1..=9).
  - `fragment_assembler_reassembles_out_of_order_chunks_and_evicts_expired_partials`.
- `ws_client.rs`:
  - `ws_client_handshakes_pings_dispatches_event_and_card_frames_reconnects_on_stale_pong_and_drains_on_cancel`:
    - Local `axum` WS mock server serves `POST /callback/ws/endpoint` (returning `URL` + short `PingInterval`), pushes a fragmented `method = 1` `type = "event"` frame and a `type = "card"` frame (asserting `<3s` response frame with `biz_rt` and base64 `data`), stops answering `pong` to trigger `2 * PingInterval` stale disconnect + fresh `/callback/ws/endpoint` re-handshake (verifying endpoint hit count == 2), then fires `AbortSignal` and asserts clean WS Close exit.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p pi-plugin-feishu`
Expected: FAIL (unimplemented stubs).

- [ ] **Step 3: Implement `FeishuOptions`, `auth.rs`, `ws_proto.rs`, and `ws_client.rs`**

- Add `"plugins/channels/pi-plugin-feishu"` to workspace `Cargo.toml` members and `[workspace.dependencies]`.
- Configure `plugins/channels/pi-plugin-feishu/Cargo.toml` with `reqwest = { workspace = true, features = ["multipart"] }`, `tokio-tungstenite = { version = "0.30.0", features = ["rustls-tls-native-roots"] }`, `pi-plugin = { workspace = true, features = ["channel"] }` (plus optional `native = ["pi-plugin/native"]`).
- Implement `auth.rs` (single-flight `RwLock` + `Mutex` refresh 5 minutes before expiry, 401/`99991663`/`99991668` single-shot invalidate & retry, `GET /open-apis/bot/v3/info` caching `bot_open_id`).
- Implement zero-`protoc` protobuf v3 wire encoder/decoder in `ws_proto.rs` (tags 1..=9, skipping unknown wire fields safely) and TTL-bounded `FragmentAssembler`.
- Implement `ws_client.rs`: `POST /callback/ws/endpoint` (`{"AppID": ..., "AppSecret": ...}`, `locale: zh`), WSS connect, `method = 0` periodic `ping` + `pong` `ClientConfig` update + `2 * PingInterval` stale detection + fresh endpoint reconnect with jitter, `method = 1` `"event"` / `"card"` dispatch replying with `{"code": ..., "data": "<base64>"}` + `biz_rt` header, and `cancel.wait()` Close drain.

- [ ] **Step 4: Run tests and dependency DAG check**

Run: `cargo test -p pi-plugin-feishu && cargo test -p pi --test dependency_graph`
Expected: PASS (0 failures, `dependency_graph` 12/12).

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock plugins/channels/pi-plugin-feishu
git commit -m "feat(feishu): scaffold pi-plugin-feishu with auth cache, pbbp2 codec, and WS long-connection client"
```

---

### Task 4: Inbound Event & `card.action.trigger` Mapper (`inbound.rs`) + Bidirectional Attachments & 7-Day GC (`attachments.rs`)

**Files:**
- Create: `plugins/channels/pi-plugin-feishu/src/inbound.rs`
- Create: `plugins/channels/pi-plugin-feishu/src/attachments.rs`
- Modify: `plugins/channels/pi-plugin-feishu/src/lib.rs`
- Test: unit tests in `inbound.rs` & `attachments.rs`

**Interfaces:**
- Consumes: Task 3's `FeishuAuthClient`, `FeishuOptions`, `WsDataDispatchOutcome`; `pi_plugin::channel::{ChannelRuntimeContext, InboundEnvelope, InboundKind, InboundAttachment, ApprovalAction, ControlAction, ThreadKey, OutboundAttachment, OutboundAttachmentKind}`
- Produces:
  - `pub(crate) struct FeishuAttachmentStore` (`new(agent_dir: PathBuf, max_image_bytes: u64, max_file_bytes: u64, retention_days: u64)`, `download_message_resources(&self, auth: &FeishuAuthClient, message_id: &str, specs: &[InboundResourceSpec]) -> DownloadBatchResult`, `gc_expired(&self, now_ms: i64) -> usize`, `upload_outbound_image(&self, auth: &FeishuAuthClient, attachment: &OutboundAttachment) -> Result<String, ChannelDeliveryError>`, `upload_outbound_file(&self, auth: &FeishuAuthClient, attachment: &OutboundAttachment) -> Result<String, ChannelDeliveryError>`)
  - `pub(crate) struct FeishuInboundRouter` (`handle_ws_data_frame(&self, frame_type: &str, payload: &[u8], runtime: &ChannelRuntimeContext) -> WsDataDispatchOutcome`, `record_active_bot_thread(&self, thread: &ThreadKey)`)

- [ ] **Step 1: Write failing tests for 1A/2A routing, card callbacks (Review Focus #2), 1.2s slow-download async ACK, and outbound uploads + 7-day GC**

In `inbound.rs` tests:
- `p2p_routing_uses_main_session_and_forks_on_root_id_while_group_enforces_bot_open_id_mention`:
  - `sender_type == "app"` ignored (0 `admit` calls).
  - P2P without `root_id` -> `ThreadKey::new("feishu", "oc_p2p")`; P2P with `root_id: "om_alert_1"` -> `ThreadKey::thread("feishu", "oc_p2p", "om_alert_1")`.
  - Group without mentioning `bot_open_id` (mentioning a human `ou_other`) -> ignored; mentioning `bot_open_id` -> `ThreadKey::thread("feishu", "oc_grp", root_id.unwrap_or(message_id))` with `@_user_1` stripped; `followUpWithoutMention: true` permits follow-ups only in recorded active bot threads.
  - `post` rich text extracts paragraphs + multiple `img` keys in order; `/stop` maps to `ControlAction::Interrupt`; `/adopt sess-42` maps to `ControlAction::AdoptSession { session_id: "sess-42" }`; `merge_forward` / `emoticon` emit readable skip note without failing.
- `card_action_trigger_handles_owner_approval_revise_non_owner_ignored_and_malformed_payloads` (Review Focus #2):
  - Non-owner click (`InboxReceipt::ignored()`) returns `{ toast: { type: "warning", ... } }` with **no `card` field**.
  - Deduplicated click returns `{ toast: { type: "info", ... } }`.
  - Owner approve/reject returns `{ toast: { type: "success", ... }, card: { type: "raw", data: ... } }` (locked card with zero interactive buttons).
  - Owner revise with empty `form_value["revise_instruction"]` returns warning toast without calling `admit`; non-empty instruction calls `admit` with `ApprovalAction::Revise { instruction }` and returns locked card.
  - Non-JSON / unknown `action.value` returns synchronous warning toast without panicking or calling `admit`.

In `attachments.rs` tests:
- `inbound_attachment_fast_path_saves_0700_0600_and_slow_download_returns_ack_within_1200ms_then_admits_async`:
  - Fast download writes `0700` dir + `0600` file and populates `InboundAttachment { uri_or_data: "<local path>", .. }`.
  - Mock endpoint delaying 1.6s causes `handle_ws_data_frame` to return `code: 200` in `< 1.4s`, while background task finishes download and delivers `InboundEnvelope` with the saved path to `InboxSink`.
  - `234043` resource error and >10MB image / >20MB file limits gracefully skip with note; `gc_expired` removes directories older than 7 days while keeping recent ones.
  - Outbound `upload_outbound_image` hits `POST /open-apis/im/v1/images` (`image_type=message`) and `upload_outbound_file` hits `POST /open-apis/im/v1/files` (`file_type=stream`).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p pi-plugin-feishu`
Expected: FAIL (unimplemented modules).

- [ ] **Step 3: Implement `attachments.rs` and `inbound.rs`**

- Implement `attachments.rs`: `0700` dir / `0600` file persistence under `<agent_dir>/daemon/attachments/feishu/<message_id>/`, size caps (`10MB` image / `20MB` file / `8` per message), `234043` skip handling, 7-day GC, and multipart uploads to `/open-apis/im/v1/images` & `/open-apis/im/v1/files` (with retryable/permanent error mapping and bearer retry via `FeishuAuthClient`).
- Implement `inbound.rs`: `im.message.receive_v1` parser/router (1A + 2A, `text`/`post`/`image`/`file`/`merge_forward`/`emoticon`, `/stop`, `/adopt`, optional `image_only_debounce_ms`, 1.2s `tokio::time::timeout` fast-path + bounded `Semaphore`-guarded async fallback task for slow downloads) and `card.action.trigger` synchronous responder (`approval` approve/reject/revise-form, `interrupt`, non-owner warning toast preserving card, malformed payload guard).

- [ ] **Step 4: Run tests**

Run: `cargo test -p pi-plugin-feishu`
Expected: PASS (0 failures).

- [ ] **Step 5: Commit**

```bash
git add plugins/channels/pi-plugin-feishu
git commit -m "feat(feishu): add 1A/2A inbound router, card callbacks, and bidirectional attachment store"
```

---

### Task 5: Schema 2.0 Cards (`cards.rs`), CardKit v1 + PATCH Fallback Outbound (`outbound.rs`), Thread Context (`thread_context.rs`), and Full `ChannelPlugin` (`lib.rs`)

**Files:**
- Create: `plugins/channels/pi-plugin-feishu/src/cards.rs`
- Create: `plugins/channels/pi-plugin-feishu/src/outbound.rs`
- Create: `plugins/channels/pi-plugin-feishu/src/thread_context.rs`
- Modify: `plugins/channels/pi-plugin-feishu/src/lib.rs`
- Test: unit tests in `cards.rs`, `outbound.rs`, `thread_context.rs`, `lib.rs`

**Interfaces:**
- Consumes: Tasks 3 & 4 (`FeishuAuthClient`, `FeishuOptions`, `FeishuInboundRouter`, `FeishuAttachmentStore`, `run_feishu_ws_loop`)
- Produces:
  - `pub struct FeishuChannelPlugin` implementing `ChannelPlugin` (`#[pi_plugin::channel_plugin]`, plus `#[cfg(feature = "native")] #[pi_plugin::channel]`) with `capabilities() = ChannelCapabilities { live_progress: true, interactive_buttons: true, thread_context: true, attachments: true }`
  - `cards.rs`: `build_streaming_progress_card_json`, `build_final_reply_card_json`, `build_approval_card_json` (with embedded `form` for `revise_instruction`), `build_locked_approval_card_json`, `split_markdown_chunks(body: &str, max_bytes: usize) -> Vec<String>` (UTF-8 & fenced-code-block safe, `<= 28 * 1024` bytes)
  - `outbound.rs`: `FeishuOutbound` (`deliver`, `update_live_progress`, CardKit v1 primary + `PATCH` auto-fallback on missing `cardkit:card:write`, guaranteed `streaming_mode: false` close on every terminal transition, `429`/`99991400`/`230020` -> `Retryable`, `230002`/`230011` -> `Permanent`)
  - `thread_context.rs`: `fetch_thread_context(&FeishuAuthClient, &ThreadKey, usize, AbortSignal) -> Result<Vec<ThreadContextMessage>, ChannelDeliveryError>`

- [ ] **Step 1: Write failing tests for cards (Review Focus #3), CardKit lifecycle & PATCH fallback (Review Focus #5), error mapping, and `read_thread_context`**

Tests to write:
- `cards.rs`:
  - `split_markdown_chunks_respects_28kb_utf8_and_fenced_code_blocks` (Review Focus #3: CJK multi-byte + fenced Rust code block > 28KB splits cleanly with balanced fences and each chunk `<= 28 * 1024` bytes).
  - `approval_card_includes_approve_reject_and_revise_form_with_structured_callback_values`.
- `outbound.rs`:
  - `cardkit_streaming_updates_monotonic_sequence_replaces_final_card_with_embedded_images_and_closes_streaming_mode` (verifies `POST /cardkit/v1/cards`, `PUT /elements/:id/content` with strictly increasing `sequence`, final `PUT /cards/:id`, guaranteed `PATCH /cards/:id/settings` `{ "config": { "streaming_mode": false } }`, plus `reply_in_thread: true` follow-up for outbound file and >28KB overflow chunks).
  - `cardkit_closes_streaming_mode_on_failed_interrupted_and_awaiting_approval_stages` (Review Focus #5).
  - `cardkit_permission_error_auto_falls_back_to_patch_messages_and_maps_rate_limit_vs_permanent_errors` (`99991400`/`230020`/`429` -> `Retryable`; `230002`/`230011` -> `Permanent`).
- `thread_context.rs`:
  - `read_thread_context_fetches_and_parses_text_and_post_messages_respecting_limit`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p pi-plugin-feishu`
Expected: FAIL.

- [ ] **Step 3: Implement `cards.rs`, `outbound.rs`, `thread_context.rs`, and wire `FeishuChannelPlugin` in `lib.rs`**

- Implement `cards.rs` with Schema 2.0 (`"schema": "2.0"`, `"config": { "update_multi": true, ... }`) builders and UTF-8 / code-fence safe 28KB chunking.
- Implement `outbound.rs`:
  - Active card map `Mutex<HashMap<ThreadKey, ActiveProgressCard>>` storing `card_id` / `message_id`, `sequence: i32`, `mode`, `last_patch_at`.
  - CardKit v1 path with guaranteed `PATCH /open-apis/cardkit/v1/cards/:card_id/settings` (`streaming_mode: false`) on `DirectReply` replacement and on `Completed`/`Failed`/`Interrupted`/`AwaitingApproval` progress transitions (never leaving `streaming_mode: true` dangling).
  - Auto-fallback to `PATCH /open-apis/im/v1/messages/:message_id` (1s throttle) when `card_mode == Auto` and `POST /cardkit/v1/cards` fails with missing permission error codes (e.g. `99991672` / `99991663`-excluded permission codes / HTTP `403`).
  - Upload outbound `Image` attachments first to embed as `img` elements inside the reply card; send outbound `File` attachments right after as `msg_type: "file"` (`reply_in_thread: true`).
- Implement `thread_context.rs` calling `GET /open-apis/im/v1/messages` with `container_id_type=chat` (or `thread` when `thread_id` is `omt_*` / filtered by `root_id`).
- Wire `FeishuChannelPlugin` in `lib.rs` (including startup attachment 7-day GC, `bot_open_id` initialization, WS loop, `deliver`, `update_live_progress`, `read_thread_context`, and optional `#[cfg(feature = "native")] #[pi_plugin::channel]` export).

- [ ] **Step 4: Run tests**

Run: `cargo test -p pi-plugin-feishu && cargo check -p pi-plugin-feishu --features native`
Expected: PASS (0 failures, both `rlib` and `native` feature compile cleanly).

- [ ] **Step 5: Commit**

```bash
git add plugins/channels/pi-plugin-feishu
git commit -m "feat(feishu): implement Schema 2.0 cards, CardKit streaming with PATCH fallback, thread context, and ChannelPlugin"
```

---

### Task 6: CLI `channels.json` (0600) Wiring, Offline Mock Feishu End-to-End Acceptance Suite (AC #1–#9) & Docs

**Files:**
- Modify: `apps/pi-cli/Cargo.toml`
- Modify: `apps/pi-cli/src/commands/daemon.rs`
- Modify: `apps/pi-cli/tests/daemon_lifecycle.rs`
- Create: `plugins/channels/pi-plugin-feishu/tests/feishu_mock_e2e.rs`
- Modify: `crates/pi-plugin/docs/native.md`
- Modify: `docs/architecture.md`
- Modify: `apps/pi-cli/README.md`

**Interfaces:**
- Consumes: Tasks 1–5 (`FeishuChannelPlugin`, `FeishuOptions`, `DaemonEngine`, `CodingDaemonSessionRunner`)
- Produces:
  - `apps/pi-cli` loads `<agent_dir>/channels.json` (enforcing `0600` on Unix and rejecting symlinks or group/other readable permissions with `InvalidInput`, falling back to `FEISHU_APP_ID` / `FEISHU_APP_SECRET` / `FEISHU_DOMAIN` env vars when configured) into `ChannelDiscoveryConfig::build_factories`, participating in atomic `pi daemon reload` rollback
  - Complete offline Mock Feishu Open Platform Server integration suite proving all 9 Acceptance Criteria from Spec §8

- [ ] **Step 1: Write failing tests for `channels.json` `0600` enforcement/reload and full Mock Feishu E2E (AC #1–#9)**

In `apps/pi-cli/tests/daemon_lifecycle.rs`:
- `daemon_rejects_world_readable_channels_json_and_reloads_valid_feishu_config_atomically` (Review Focus #5: `0644` `channels.json` fails fast with exit 64 without leaking `appSecret`; `0600` `channels.json` starts, invalid edit during `pi daemon reload` rolls back keeping prior generation alive).

In `plugins/channels/pi-plugin-feishu/tests/feishu_mock_e2e.rs` (adding `pi-daemon` and `pi-coding` strictly under `[dev-dependencies]` in `plugins/channels/pi-plugin-feishu/Cargo.toml`, never production `[dependencies]`):
- Reusable offline `MockFeishuServer` (`axum` + `tokio-tungstenite` on `127.0.0.1:0`) supporting `/open-apis/auth/v3/tenant_access_token/internal`, `/open-apis/bot/v3/info`, `/callback/ws/endpoint`, WSS `pbbp2`, `/open-apis/cardkit/v1/cards*`, `/open-apis/im/v1/messages*`, `/open-apis/im/v1/images`, and `/open-apis/im/v1/files`.
- Deterministic E2E tests covering all 9 Spec §8 Acceptance Criteria:
  1. `e2e_ws_handshake_ping_pong_fragment_stale_reconnect_and_3s_ack` (AC #1)
  2. `e2e_six_digit_pairing_auto_receipt_and_1a_2a_routing_with_guest_oncall` (AC #2 & #3)
  3. `e2e_cardkit_streaming_progress_final_close_and_patch_auto_fallback` (AC #4 & #5)
  4. `e2e_approval_card_sync_callback_non_owner_guard_owner_approve_and_revise_form` (AC #6)
  5. `e2e_inbound_images_slow_download_ack_outbound_image_file_fence_thread_context_and_reload` (AC #7, #8 & #9)

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p pi-plugin-feishu --test feishu_mock_e2e && cargo test -p pi-cli --test daemon_lifecycle daemon_rejects_world_readable_channels_json`
Expected: FAIL.

- [ ] **Step 3: Wire `channels.json` + env fallback in `apps/pi-cli` and update docs**

- Add `pi-plugin-feishu.workspace = true` to `apps/pi-cli/Cargo.toml`.
- In `apps/pi-cli/src/commands/daemon.rs`:
  - Add `load_feishu_channel_options(agent_dir: &Path) -> Result<Option<FeishuOptions>, String>`: if `<agent_dir>/channels.json` exists, verify `!symlink` and Unix `mode & 0o077 == 0` (fail closed with actionable `chmod 600` error), parse optional `"feishu"` section; if absent, check `FEISHU_APP_ID` (+ `FEISHU_APP_SECRET`, optional `FEISHU_DOMAIN`); construct `ChannelPluginFactory` via `FeishuChannelPlugin::prepare` inside `ChannelDiscoveryConfig::build_factories` (and stage `latest_webhook` safely so failed reloads never clobber the active handle).
- Update `crates/pi-plugin/docs/native.md` (`CHANNEL_PLUGIN_ABI_VERSION = 2` for `OutboundDelivery.attachments`), `docs/architecture.md` (Phase 2 `pi-plugin-feishu`, 300ms live progress bridge, `channels.json`, attachment security fence), and `apps/pi-cli/README.md` (Feishu setup, `channels.json`, 7 permissions, `pi daemon pair feishu`).

- [ ] **Step 4: Run full workspace verification gates**

Run:
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build -p pi-napi
cargo test --workspace --exclude pi-napi -- --test-threads=4
npm --prefix packages/pi run check && npm --prefix packages/pi test
node .gitnexus/run.cjs detect-changes --scope all --repo .
git diff --check
```
Expected: All commands exit 0 with zero warnings and zero test failures.

- [ ] **Step 5: Commit**

```bash
git add apps/pi-cli plugins/channels/pi-plugin-feishu crates/pi-plugin/docs/native.md docs/architecture.md
git commit -m "feat(cli,feishu): wire 0600 channels.json, offline Mock Feishu E2E suite, and docs"
```
