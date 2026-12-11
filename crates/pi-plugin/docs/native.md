# Native plugins with pi-plugin

Author-facing interface for version-locked native `pi-rs` plugins.

## Create a plugin / 创建插件

The CLI can scaffold, build, verify and publish native plugins:

~~~bash
pi plugin new hello --kind plugin
pi --cwd hello plugin package
pi plugin verify hello/dist
pi plugin install ./hello/dist
~~~

For an unreleased working checkout, add --sdk /path/to/pi-rs to new and run the pi binary built
from that same checkout. The scaffold pins its Rust toolchain and seeds Cargo.lock; commit the
completed lock after the first build and use package --locked in CI. See the
[author tools guide](../../pi-plugin-manager/docs/authoring.md) for provider templates, options,
multi-platform release workflows, GitHub publication and static registry fragments.

One crate exports exactly one plugin kind. Build both `cdylib` for loading and `rlib` for tests:

```toml
[package]
name = "hello"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
pi-plugin = { path = "/path/to/pi-rs/crates/pi-plugin", features = ["native"] }
```

The SDK is currently consumed from the workspace (or a pinned Git revision). Independent crates.io
publication is not available: the current fingerprint consumes the full workspace source/lock
layout. Host and plugin must use the same SDK build fingerprint; a matching SDK semver alone does
not establish native compatibility.

无配置插件实现 `Default`，作者不需要写 native constructor 或 `id()`：

```rust
use pi_plugin::prelude::*;

#[derive(Default)]
pub struct HelloPlugin;

#[pi_plugin::native_plugin]
impl Plugin for HelloPlugin {
    fn register(&self, context: &mut RegisterContext<'_>) -> Result<()> {
        // context.register_tool(...)
        Ok(())
    }
}
```

## Runtime context / 运行时上下文

Execution contexts and `PrepareContext` expose `env()` as an immutable, domain-neutral
`Environment` carrying open JSON metadata (readable across native `cdylib` and JavaScript
boundaries) and zero-cost in-process typed extensions. Coding plugins and hosts layer
`WorkspaceSnapshot`, `cwd`, `agent_dir`, and `project_trusted` onto `Environment` through
`pi-workspace` (`CodingContextExt`, `coding_environment`, and metadata keys `"pi-rs.workspace"`,
`"pi-rs.agent-dir"`, `"pi-rs.project-trusted"`). Rebuild native plugins against this SDK: ABI 43
and the exact-build fingerprint reject artifacts with previous context layouts.

Native callbacks receive Pi plugin capabilities directly on their context. There is no `pi()`
accessor and plugins never retain or lock the concrete `AgentSession`. The host PluginContext is
implemented by `pi-session` against `AgentSession` / `PiSession` / `PiRuntime`; the native path does
not use the JavaScript `query` / `notify` / `request` wire protocol:

```rust
#[pi_plugin::native_plugin]
impl Plugin for HelloPlugin {
    async fn before_agent_start(
        &self,
        context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> std::result::Result<BeforeAgentStartPatch, PluginError> {
        let model = context.models.current()?;
        let session = context.session.snapshot()?;
        let trusted: bool = context
            .env()
            .metadata("pi-rs.project-trusted")
            .ok()
            .flatten()
            .unwrap_or(false);

        context.ui.notify(
            NoticeLevel::Info,
            format!("model={model:?}, session={:?}, trusted={trusted}", session.name()),
        )?;

        Ok(BeforeAgentStartPatch {
            system_prompt: Some(event.system_prompt),
            ..BeforeAgentStartPatch::default()
        })
    }
}
```

`AgentPluginContext`, `InputContext`, `ToolContext`, `ProviderPluginContext`, and
`SessionPluginContext` expose three explicit capability fields: `session`, `models`, and `ui`.
There is no implicit `Deref` or generic `runtime` bucket. Session identity and live state,
model-catalogue queries, and semantic product interaction therefore remain visibly separate at call
sites. Their existing callback metadata such as plugin ID, run ID, provider/model ID, tool-call ID,
and session identity remains available through read-only accessors such as `plugin_id()`,
`run_id()`, `env()`, and `signal()`. `context.session.snapshot()` captures identity, entries, the
current branch, leaf, and labels in one coherent read; each entry has typed metadata and retains its
complete Pi wire value through `raw()`. Domain plugins read workspace/host facts from
`context.env()` (or via `pi_workspace::CodingContextExt` in Coding plugins). Standalone tool and
command tests use `ToolContext::standalone(signal)` / `CommandContext::standalone(signal)` (plus
`.with_env(...)` or `pi_workspace::standalone_tool_context(...)`), making the
absence of session, model, and presentation capabilities explicit.
Session contexts also expose typed `active_tools()`, `tools()`, and `commands()` reads. Async
`context.ui.confirm(title, message)` requests a semantic yes/no decision from an interactive
frontend and resolves to `false` in non-interactive product modes; the frontend retains all
terminal ownership.

`context.session.execution_origin()?` distinguishes `SessionExecutionOrigin::User` from a managed
`Subagent`. The origin survives live generation replacement and nested delegation but is not a
session wire field. Feature plugins use it for their own background-work policy; ordinary tools
remain available. `ToolContext::run_id()` exposes the same `RunId` seen by the Agent's hooks,
including argument preparation and execution; standalone tool contexts return `None`. Invocation
state and observations belong to plugins, not a core type-erased state bag. Foreground plugins can
own state between `agent_start` and `agent_end`; ephemeral callers attach fresh tool-hook-only
plugin instances to own their private state through completion or cancellation.

`context.session.record_usage(usage, details)` attributes detached provider work to the parent
session without adding a message or context entry. The host persists it as an explicit signed
usage adjustment; `details` should identify the task so accounting consumers can distinguish the
source. It remains available while an awaited shutdown hook is finishing and retires with the
generation.

`context.session.complete(DirectCompletionRequest { ... }, signal).await` runs one isolated,
tool-free provider completion using the active session model and request-time credentials. It does
not append messages, emit agent lifecycle events, or share the main agent's tool loop. Plugins must
keep this work bounded and supply their own cancellation signal. For side work requiring tools,
use the ephemeral Agent entry instead.
`Tool::prepare_arguments(&ToolContext, ...)` and `Tool::execute(ToolContext, ...)` observe the same
runtime generation, including retirement; argument compatibility shims can therefore use the same
typed product capabilities as execution without a separate adapter context.

`ToolContext::nested_tools()` lists active direct and exposed deferred tools within the invocation's
scope. `execute_tool(name, arguments, signal).await` runs one through the normal tool pipeline without
adding an independent transcript message. The first version permits one nested level; nested child
contexts have no further executor. Parent completion retires this capability and cancels outstanding
calls. Started pipelines have a one-second grace period for interruption hooks before remaining async
tasks are aborted and joined. `Tool::model_only()` excludes tools from scripts, and `Tool::structured_output(&result)` opts
into structured nested output after result hooks; ordinary tools return joined text. Native plugins
must rebuild for these trait and context changes under the existing exact-build fingerprint.

`ModelsContext` also exposes typed chat/classifier/image catalog queries and the async `classify`
and `generate_images` operations. `ProviderRegisterContext` registers or replaces typed catalogs;
`Provider` may implement these operations without implementing chat streaming. The frozen
`ModelRuntime` remains generation-local. Existing chat model selection and session wire data stay
unchanged. Model IDs resolve against host metadata; plugins never receive resolved credentials from
catalog queries. `ToolContext::record_usage(&Usage)` attributes completed side-call usage to an
interrupted invocation; normal tool results must still carry their own aggregate usage. The ledger
is inactive outside an invocation and retires with it. Native plugins must rebuild against this SDK
for the extended provider/context traits and typed values; the existing exact-build fingerprint
rejects previous artifacts before constructor resolution. Descriptor and loading policy are unchanged.

Registered commands receive the stronger `CommandContext`; session replacement and navigation are
unavailable on ordinary hooks and tools. `NewSessionOptions` accepts an optional `parent_session`
and durable header `metadata` map so domain commands such as Coding's `/workspace` can encode target
workspace metadata (e.g. `"pi-rs.workspace"`, `"pi-rs.workspace-preset"`, `"pi-rs.workspace-confine"`)
and let the host's `SessionGenerationFactory::allocate_new_session` port allocate the target session
file and header wire fields atomically:

```rust
match context.session.create(NewSessionOptions::default()).await? {
    SessionReplacement::Cancelled => {}
    SessionReplacement::Replaced(session) => {
        session
            .send_user_message(
                CustomMessageContent::Text("Continue here".to_string()),
                SendUserMessageOptions::default(),
            )
            .await?;
    }
}
```

## Terminal components / 终端组件

`context.ui.custom(component, signal).await` mounts a generation-owned `UiComponent`.
Its `render()` callback returns a `UiSurfaceFrame` of regions containing `UiNode` trees. The
frontend supplies ownership and increasing revisions, and renders the same component types used
by JavaScript plugins. Native plugins never calculate terminal coordinates or return ANSI output.

Stable region and node IDs retain frontend-owned selection, text, cursor and focus state across
updates. `Input` and `Editor` initial values apply when a node first mounts; a new ID mounts fresh
state. Plugins receive semantic `Change`, `Submit`, `Activate`, `Cancel` and shortcut events through
`handle_event()`. Returning `UiComponentUpdate::Complete(value)` resolves the mounting future;
cancellation, generation retirement, callback failure or dropping the future releases the surface.
A retained `UiComponentWaker` schedules an updated description for background work and becomes
unavailable after close. `examples/native-ui.rs` is a complete button-and-text component example.

`context.ui.multi_select(request).await` mounts the shared semantic `MultiSelect` node through this
same exchange; it does not use a product-specific prompt channel. JavaScript slot and dialog helpers
are convenience adapters over the same `UiSurfaceFrame` interface. Native plugins keep persistent
business state in `UiComponent` rather than learning a second UI lifecycle.

## Context lifetime / 上下文生命周期

Contexts are generation-bound capabilities. A context retained after its runtime generation is
replaced returns `PluginContextError::Retired`; it never follows a stale native plugin into a
new generation. A successful `new_session`, `fork`, or `switch_session` carries a
`ReplacedSessionContext` bound to the replacement generation, while `reload` returns that fresh
context directly. The hidden `switch_prepared` capability is reserved for first-party adapters
that transfer an RAII publication guard and an erased host-owned prepared-session resource into the
complete-on-drop replacement transaction. The host validates and reuses that exact resource rather
than reopening its pathname; ordinary plugins continue to use `switch_session`. This additive
capability-trait change is covered by the exact-build fingerprint, so native plugins must rebuild
against the updated SDK. Use the returned
value for every follow-up operation. UI access is semantic
(`notify`) and never exposes terminal or Ratatui ownership to a plugin.

The plugin macro derives the exact hook-interest set from the callback methods present in the impl.
Authors do not declare a parallel list and there is no catch-all `ALL` mode. A registration-only
plugin therefore participates in `register()` but receives no runtime hook calls. Statically linked
plugins inside a host use `#[pi_plugin::plugin]` for the same derivation without exporting a
dynamic-library descriptor or constructor. That same attribute covers Session hooks;
static provider plugins use `#[pi_plugin::provider_plugin]`. These lifecycle attributes all
expand async callback methods, so plugin impls do not need a separate `#[async_trait]` attribute.
Lower-level async traits such as `Tool`, `Command`, and `Provider` still use `#[async_trait]` when
implemented directly.

Use `#[pi_plugin::native_provider]` with the `native` feature or
`#[pi_plugin::native_plugin]` with the `native` feature for Agent and Session hooks. The macro must
annotate the matching trait impl. Each macro also supplies its async-trait expansion, and a dynamic
library may contain only one export macro. A Plugin implementation can define both Agent and Session hooks;
register it once. See [pi-plugin](../README.md) for shared ownership and preparation.

## Fallible/configured construction / 配置与可失败初始化

Configured plugins define `Options` and `prepare` directly in their plugin trait impl:

```rust
use pi_plugin::prelude::*;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Options {
    base_url: String,
}

struct AcmePlugin {
    options: Options,
}

#[pi_plugin::native_provider(factory)]
impl ProviderPlugin for AcmePlugin {
    type Options = Options;

    fn prepare(
        _context: &PrepareContext,
        options: Self::Options,
    ) -> PrepareResult<Option<Self>> {
        Ok(Some(Self { options }))
    }
}

```

The same pattern applies to `#[pi_plugin::native_plugin(factory)] impl Plugin`.
The `factory` option requires an explicit `prepare`; without it, the macro supplies unit options
and prepares through `Default`. Adding `ratatui` (`#[pi_plugin::native_plugin(ratatui)]` or
`#[pi_plugin::native_plugin(factory, ratatui)]`) requires `pi-plugin = { ..., features = ["native", "ratatui"] }`
and a companion `impl TuiPlugin for MyPlugin`; the macro emits both `pi_plugin_create_v45` (for
headless hosts) and `pi_plugin_create_tui_v45` (returning `(Arc<dyn Plugin>, Arc<dyn TuiPlugin>)`
from the same `Arc<Self>` instance) and populates `ratatui_abi_version` + `ratatui_fingerprint` on
`NativePluginDescriptorV1`. Both native constructors call the owning trait's `prepare`.
This replaces the separate `PluginFactory` author interface. Rebuild native plugins against the
updated SDK: ABI 45 uses `PluginCreateV45`, `PluginCreateTuiV45`, `ProviderPluginCreateV45`, and
`ChannelPluginCreateV45` (`pi_plugin_create_v45`, `pi_plugin_create_tui_v45`,
`pi_provider_plugin_create_v45`, `pi_channel_plugin_create_v45`) and keeps
`NativePluginDescriptorV1` layout-invariant across `--features native`, `--features native,ratatui`,
and `--features native,channel`.
See `crates/pi-plugin/examples/native-ratatui.rs` for a complete Ratatui `cdylib` example,
`crates/pi-plugin/examples/native-channel.rs` for a minimal Channel `cdylib` example, and
`plugins/channels/pi-plugin-feishu/examples/feishu_cdylib.rs` for a production configured
`#[pi_plugin::channel(factory, id = "pi-plugin-feishu")]` `cdylib` example.

`PrepareContext` exposes the immutable domain-neutral `Environment` through `env()`. Native and
statically linked plugins receive the same host environment (JSON metadata works across `cdylib`
boundaries; in-process plugins may also use typed extensions). For Coding hosts, `pi-workspace`
populates `"pi-rs.workspace"`, `"pi-rs.agent-dir"`, and `"pi-rs.project-trusted"` on `Environment`
without persisting runtime-only host facts (`agent_dir`, `project_trusted`) into durable `.jsonl`
session headers. The host decides whether project-local settings and resources may be enabled;
plugins read that decision from the environment rather than their own `Options`. It is not a
filesystem or tool-execution permission. Plugins own configuration, data and cache paths and
create their own directories when needed; the loader does not create per-plugin data/cache
directories. Package paths remain internal to manifest/artifact resolution, while load
scope and generation bookkeeping stay outside the preparation interface. Terminal state, mutable
registries, sessions and provider credentials are also unavailable during preparation.

Direct callers use `PrepareContext::new(environment)` (or `pi_workspace::coding_prepare_context`
for Coding); runtime callers configure `.env(environment)` on `PiRuntime::builder()` and register
`prepare_plugin::<P>(options)`. Native loaders use the same resolved trust for discovery and
preparation. Rebuild native libraries against this SDK: ABI 43 and the exact-build fingerprint
reject artifacts using previous context layouts.

## Local loading / 本地加载

Build the crate, then pass the dynamic library directly while developing:

```bash
cargo build
cargo run -p pi-cli -- --plugin target/debug/libhello.dylib
```

`--plugin` may be repeated and also accepts a `pi-plugin.toml` path or its containing directory.
The platform suffix is `.so` on Linux and `.dll` on Windows.

Installed global manifests are discovered below `<agent-dir>/plugins`. Trusted project manifests
are discovered below `<project>/.pi/plugins`; an untrusted project plugin file is never opened.

```toml
schema = 1

[plugin]
id = "hello"
version = "0.1.0"
kind = "plugin"
artifact = "libhello.dylib"

[options]
# Plugin-specific typed options
```

The manifest identity must match the binary descriptor. Artifacts must remain inside their package
directory. Duplicate IDs fail within each plugin kind (`plugin`, `provider`, or `channel`).

## Touchpoint Channel plugins / 触点通道插件

Daemon-level external touchpoints (Feishu/Lark, Slack, Telegram, webhook bridges) implement
`pi_plugin::channel::ChannelPlugin` behind `features = ["native", "channel"]` and export a single
`NativePluginKind::Channel = 3` library (`kind = "channel"` in `pi-plugin.toml`, scaffolded via
`pi plugin new my-channel --kind channel`). Statically linked host channels use
`#[pi_plugin::channel_plugin]`, while external `cdylib` crates use `#[pi_plugin::channel]` or
`#[pi_plugin::channel(factory, id = "my-channel")]`:

```rust
use pi_plugin::channel::{
    ChannelCapabilities, ChannelDeliveryError, ChannelPlugin, ChannelRuntimeContext,
    OutboundDelivery, OutboundReceipt,
};
use pi_plugin::prelude::*;

#[derive(Default)]
pub struct MyChannel;

#[pi_plugin::channel]
impl ChannelPlugin for MyChannel {
    fn channel_id(&self) -> &str {
        "my-channel"
    }

    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            live_progress: true,
            interactive_buttons: true,
            thread_context: true,
            attachments: false,
        }
    }

    async fn start(
        &self,
        runtime: ChannelRuntimeContext,
        cancel: AbortSignal,
    ) -> std::result::Result<(), PluginError> {
        // Admit inbound envelopes via `runtime.admit(envelope).await` until `cancel.wait().await`.
        let _ = runtime;
        cancel.wait().await;
        Ok(())
    }

    async fn deliver(
        &self,
        _item: OutboundDelivery,
        _signal: AbortSignal,
    ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
        Ok(OutboundReceipt::default())
    }
}
```

- **ABI & descriptor layout:** `#[pi_plugin::channel]` emits `pi_plugin_descriptor_v1` with
  `abi_version = NATIVE_PLUGIN_ABI_VERSION` (`45`), `kind = NativePluginKind::Channel as u32` (`3`),
  and `channel_abi_version = CHANNEL_PLUGIN_ABI_VERSION` (`3`), alongside `pi_channel_plugin_create_v45`
  (`ChannelPluginCreateV45`) and `pi_plugin_options_schema_v1`. Channel ABI `3` adds
  `ApprovalAction::ApproveForSession` for reusable session-scoped tool approvals (building on
  Channel ABI `2`'s `OutboundAttachment` / `OutboundAttachmentKind` and `OutboundDelivery::attachments`,
  leaving `NATIVE_PLUGIN_ABI_VERSION = 45` unchanged for non-channel plugins). `NativePluginLoader`
  verifies both the exact-build `build_fingerprint` and
  `channel_abi_version == CHANNEL_PLUGIN_ABI_VERSION` before resolving `pi_channel_plugin_create_v45`
  (returning `NativePluginError::ChannelAbiMismatch` on mismatch).
  See `plugins/channels/pi-plugin-feishu/examples/feishu_cdylib.rs` for a configured
  `#[pi_plugin::channel(factory, id = "pi-plugin-feishu")]` wrapper pattern (`feishu-cdylib` example).
- **Daemon singleton lifecycle & reload (`ChannelPluginDriver`):** Unlike per-session `Plugin`
  instances, a `ChannelPlugin` spans `0..N` sleeping/waking daemon sessions. `LoadedNativePlugins`
  exposes `channel_factories()` exclusively to daemon hosts while `apply_runtime` skips `Channel`
  libraries completely so standalone `pi-cli` sessions incur zero channel construction or network
  I/O. Inside `pi-daemon`, `ChannelPluginDriver` snapshots the active immutable channel generation
  `Arc` without holding locks across `.await` for `deliver`, `update_live_progress`, and
  `read_thread_context`. On `pi daemon reload` (`ChannelPluginDriver::swap_generation`), candidate
  factories are prepared and validated for unique `channel_id` and `PluginId` values *before*
  cancelling and draining retiring connections; any preparation or duplicate-ID error leaves the
  running channel generation and its active connections untouched.

## Compatibility and reload / 兼容与重载

The export macro emits a C-layout descriptor containing ABI version, plugin kind, identity,
version, and a fingerprint derived from the core/plugin/macro sources, workspace lockfile,
Rust compiler, target, panic strategy, target features, and encoded Rust flags. The host checks that
descriptor before resolving a Rust-ABI trait-object constructor. The SDK prelude exposes lifecycle
contracts from `pi-plugin` and durable wire types from `pi-core::session`; native authors do not
need the `pi-session` runtime crate. Native libraries are
trusted in-process code and are intentionally never unloaded during the process lifetime. Before
loading, the host snapshots each artifact below `<agent-dir>/cache/plugins/artifacts/<sha256>`;
unchanged content reuses one pinned handle, while a rebuilt artifact gets a new load path on reload.
The SDK also pins the `serde_json::Value` map representation used by constructor options, so feature
unification in a host workspace cannot silently change that Rust-ABI type's layout.

The current contract is native **ABI 45** (with Ratatui companion **ABI 2** and Channel **ABI 3**).
Channel ABI 3 adds `ApprovalAction::ApproveForSession` for session-scoped tool approvals, extending
Channel ABI 2's channel-neutral `OutboundDelivery::attachments` (`OutboundAttachmentKind::{Image, File}`)
while keeping `NATIVE_PLUGIN_ABI_VERSION = 45` unchanged for non-channel plugins. ABI 45 introduced daemon-level `ChannelPlugin` support
(`NativePluginKind::Channel = 3`, `CHANNEL_PLUGIN_ABI_VERSION`, layout-invariant
`NativePluginDescriptorV1::channel_abi_version`, `ChannelPluginCreateV45` /
`pi_channel_plugin_create_v45`, and `#[pi_plugin::channel]` / `#[pi_plugin::channel_plugin]`), and
uses `PluginCreateV45` (`pi_plugin_create_v45`), `PluginCreateTuiV45` (`pi_plugin_create_tui_v45`),
`ProviderPluginCreateV45` (`pi_provider_plugin_create_v45`), and `ChannelPluginCreateV45`
(`pi_channel_plugin_create_v45`).
Previously, ABI 44 exposed
`SessionContext::context_budget()` and `SessionContext::pending_messages()` on the domain-neutral
session capability surface. `TuiHost::transform_attachments` and
`TuiHost::merge_attachments` (with `AttachmentTransform`) add default-implemented coordinate
translation and merging for opaque host-owned media attachments (OSC 8 hyperlinks, inline images)
across framing/railing wrappers, covered by the exact-build `ratatui_fingerprint` without bumping
the descriptor ABI number. Previously, ABI 43 removed the host-level `PluginSettingsStore`
contract from `pi-plugin` (`PrepareContext` / `CommandContext`) so plugins own any optional
settings-persistence port themselves (for example `TidySettingsStore` in `pi-plugin-tidy` and
`StarlineSettingsStore` in `pi-plugin-starline`, wired to `settings.json` only by
`domains/coding`); ABI 42 trimmed Ratatui-specific variants from the
semantic `Presentation` IR (moving direct terminal rendering onto the opt-in `pi-plugin` `ratatui`
feature) and extended `NativePluginDescriptorV1` with layout-invariant `ratatui_abi_version` and
`ratatui_fingerprint` fields; ABI 40/41 introduced the frontend-agnostic semantic
`Presentation` IR (`ToolPresenter` / `MessagePresenter` middleware registration on
`RegisterContext`), plugin-published background `ActivitySnapshot`s (`publish_activity` /
`clear_activity` on `SessionContext`), and read-only `IsolatedSessionHandle::subscribe_progress`,
ABI 39 replaced hardcoded `workspace` / `cwd` /
`agent_dir` / `project_trusted` fields on `PrepareContext`, execution contexts, `SessionIdentity`,
`SessionSnapshot`, and `NewSessionOptions` with the domain-neutral `Environment` carrier (`env()`),
moving Coding workspace types into `domains/coding/workspace` (`pi-workspace`), ABI 38
exposed `send_message`, `append_entry_with_receipt`, `path`, and `restore_isolated_session` on
`SessionContext`, `send_custom_message` on `IsolatedSessionHandle`, and `shared_record` on
`SessionEntryView`, while ABI 37 switched open JSON values to `Arc<serde_json::value::RawValue>`.
The stable descriptor entry point remains `pi_plugin_descriptor_v1` / `PluginDescriptorFnV1`.

The loader reads `abi_version` at offset 0 first, verifies ABI 45 before dereferencing the full
`NativePluginDescriptorV1`, and checks the exact-build fingerprint (plus `ratatui_abi_version` and
`ratatui_fingerprint` in TUI hosts when `ratatui_abi_version != 0`, and `channel_abi_version` when
`kind == NativePluginKind::Channel as u32`) before resolving any Rust
constructor symbol. Plain native `cdylib` plugins without `ratatui` load cleanly in TUI hosts,
Ratatui native `cdylib` plugins load cleanly in headless hosts via `pi_plugin_create_v45`, and
Channel native `cdylib` plugins are skipped cleanly by non-daemon session runtimes.
Rebuild native plugins against this SDK after any public contract or fingerprint input changes. The
RawValue migration changes Rust layouts throughout both native plugin traits and their event values,
and the exact-build fingerprint rejects artifacts compiled against the former JSON contracts.

`ProviderRequest::cache_retention` adds a typed request-local prompt-cache override. `None`
preserves provider defaults; `Some(CacheRetention::None)` disables explicit cache writes and
cache affinity without changing process configuration. Summary callers can supply a fresh
routing identity separately. Native providers must rebuild against this SDK: the existing
exact-build source fingerprint covers this additive request-layout change and rejects previous
artifacts before constructor resolution. Descriptor symbols and library lifetime are unchanged.

The current source fingerprint also covers `BeforeAgentStartPatch::prompt_contributions` and
`ToolDiscovery::origin`. Source fragments are optional accounting metadata; they do not change
prompt text or tool exposure. Rebuild native plugins against the exact SDK after these layout changes.

The current source fingerprint also covers `Tool::reaches_tools` and the Session capability query
and active-selection setter. Tools that execute or activate other tools should opt into the marker;
ordinary tools default to false. Retained Session capabilities reject selection/query calls after
generation retirement. Rebuild native plugins against this exact SDK after these contract changes.

`UiAppAction` additionally includes `ModelSelect`, `ModelCycleForward`, `ModelCycleBackward`,
`ThinkingCycle`, `ThinkingToggle`, `ThinkingSave`, and `ToolsExpand` so custom editor components
forward all app-level shortcuts through the shared product command channel. This additive enum
change is covered by the exact-build source fingerprint; native plugins must rebuild against the
updated SDK.

`UiContextAccess::ui_dialog` adds typed semantic confirmation, selection and text-entry requests.
`UiContext` uses these capabilities in RPC frontends and retains declarative rendering in TUI
frontends. Cancelled dialogs do not open a fallback surface. The extended trait is covered by the
exact-build source fingerprint; rebuild native plugins against this SDK.

`UiContext::notification` sends typed `UiNotification` updates for notices, keyed statuses, text
widgets, titles and editor text through the frontend's semantic bridge. Text widgets carry an
optional `UiWidgetPlacement`; omitted status text or widget lines clears that key. RPC preserves
omitted optional fields separately from empty text, including dialog placeholders and editor
prefills. These capability and request changes are covered by the exact-build source fingerprint;
native plugins must be rebuilt against this SDK.

`Plugin::model_select` observes completed model selections with the previous model and the
selection source. Product model changes await these observers. `Plugin::thinking_level_select`
observes changed, clamped thinking levels without delaying the setter response, including changes
caused by a model switch. Both use `SessionPluginContext` and the generation's unified driver.
`Plugin::user_bash` runs in registration order before a user shell command. The first handler can
return a complete `UserBashResult` or an `Arc<dyn UserBashOperations>` backend; failures prevent
fallback execution. Backends receive the command, cwd, abort signal and raw-byte output sink, while
the session owns streaming, capture and persistence. A completed override works without a local
shell executor and preserves lazy session-file creation. These Session hook and routing changes
are covered by the exact-build source fingerprint; rebuild native plugins against this SDK.

ABI 34 introduced shared context snapshots. Context events and boundary-preview entry/message vectors
use shared `Arc<Vec<_>>` snapshots. Read through the shared view; use `Arc::unwrap_or_clone` or
`Arc::make_mut` when preparing an owned context replacement. `Plugin::context_hook_batch` optionally
exposes one stable borrowed `ContextHookBatch` for adjacent hooks sharing a transport; ordinary
native plugins keep the default individual dispatch. Rebuild native artifacts against the new SDK.

ABI 33 adds correlated custom mouse events and retained component identities; ABI 32 adds overlay
placement and region snapshots; ABI 31 adds plugin-drawn content. ABI 30 separates surface lifecycle, product presentation and host-operation commands behind one typed UI transport envelope. ABI 29 replaces plugin-supplied terminal lines and raw input with declarative `UiNode` trees and semantic events. Rust owns node layout, focus, editor state and rendering for both native and JavaScript plugins. ABI 28 added host operations and transcript presentation; ABI 27 added frontend geometry. ABI 26 added extension UI surface capabilities and generation retirement cleanup. ABI 25 adds actionable session boundaries, context edits,
and retained-entry provenance. ABI 24 moves native contracts into `pi-plugin` and
consolidates host services in `pi-plugin-manager`. ABI 23 unifies callback errors as `PluginError` and
uses typed `PluginHook` diagnostics with optional generation metadata. ABI 22 unifies Agent and Session callbacks under one Plugin, moves preparation
to pi-plugin and permits disabled instances. ABI 21 added
`IsolatedSessionOptions::fork_turns`, which limits a fork to the most recent complete
user-originated turns while preserving tool-call/result grouping. `None` keeps the complete
effective fork; a positive value keeps that many turns. The host rejects zero and any turn limit
paired with fresh context. ABI 20 adds persistent managed-isolated-session turns,
non-starting message delivery, queued follow-ups, and turn-specific wait/abort handles. ABI 19 adds
`SessionContext::isolated_fork_point()` and `IsolatedSessionOptions.fork_point`.
An `IsolatedForkPoint { parent_session_id, parent_entry_id }` identifies the persisted caller's
branch before its active tool batch and lets deferred
forks use that same prefix even after the parent continues or compacts. The host rejects foreign
parent sessions, missing entries, and fork points supplied with fresh context. Capturing an
unsaved or empty branch returns `None`; the feature decides whether to require fork or prefer fresh.
ABI 18 adds aggregate `usage` to
`IsolatedSessionOutcome`, so managed child sessions can report and attribute their complete billed
usage. ABI 17 adds `IsolatedSessionOptions.context` with
`IsolatedContextMode::{Fresh, Fork}`. Omission preserves fresh-session behavior; fork initializes
an independent child from the persisted caller's effective branch before its active tool batch. Ancestor
history survives reload without importing ancestor configuration or billed usage. This does not
copy the workspace or inherit the parent's assembled system prompt.
ABI 16 adds aggregate `usage` and `api_calls` to
`EphemeralSessionOutcome` plus `SessionContext::record_usage` for parent-session attribution. ABI 15 replaces core tool-run state with `ToolContext::run_id()`
and adds explicit `EphemeralSessionRequest.plugins` attachments. ABI 14 added `EphemeralCompactionOptions`, execution-origin
inspection, and typed invocation-private tool state (removed in ABI 15). ABI 13 extended the ephemeral Agent entry
introduced in ABI 12 with inherited effective prompt/history, optional history-tail digest,
invocation-local tool observations and aggregate input-token budgets. Advertised schemas remain those of the
parent's active tools; `tools` is an execution allowlist enforced before preparation and execution.
Model/thinking default to the parent. Provider instances, routing and request-time auth are reused.

No parent agent/session hooks, UI, model-control or child-launch capabilities are given to tools;
history is copied, never appended to the parent. There is no managed-session entry or JSONL file.
`plugins` accepts invocation-private `Plugin` instances using the ordinary Agent hook driver.
Duplicate IDs fail before provider execution. Their `register` methods are not invoked:
registrations come from the immutable parent generation. The driver awaits interested plugins
in registration order, including prompt/context, Agent/turn/message, and tool hooks. Prompt and
context patches affect only the private Agent. This structured-prompt entry does not run the
product `input` pipeline or emit `agent_settled` or `Plugin` lifecycle events.
Normal tool blocking, initial argument validation, and result patches remain intact;
hook-replaced arguments execute without revalidation, matching Pi.
Use an empty vector when no private hooks are needed. Stateful plugins must be constructed fresh
for each invocation, not reused by cloning a request. The runtime releases its private plugin
instances on all exit paths; use plugin-owned RAII for cleanup, since cancellation or dropping
the future can bypass `agent_end`. Cleanup must not spawn detached work.
Set a positive `timeout` and `max_tool_iterations`; awaiting returns an `EphemeralSessionOutcome`
with completion, abort, timeout, or failure status, aggregate usage from every completed assistant,
metered tool, and detached compaction call, and the number of provider calls represented by the
outcome. Cancellation and dropping the future abort the
temporary Agent; completed tool side effects are not rolled back. The entry works inside awaited
shutdown hooks without the session-manager lock. Use launch/wait/abort for ordinary managed
subagents. Rebuild native plugins for the new exact-build context layout.

Set `EphemeralSessionRequest.compaction` to `Some(EphemeralCompactionOptions { ... })` to compact
only the private fork between completed tool iterations. Supply a positive pressure threshold,
tail token budget, and summary output budget, plus protected head/tail message counts. The first
provider replay remains untouched. Tool-free summaries reuse the pinned generation/provider/auth,
preserve tool-call/result groups and the current request, and count input/cache usage against the
same review budget. Summary requests use model-aware input estimates and output caps. Cancellation, timeout,
empty/invalid/truncated summaries, and dropping the future cannot mutate the parent or create
session records. `None` disables detached compaction; compaction policy is caller-owned.

ABI 11 added tool-free direct completion to
`SessionContext`. ABI 10 adds inherited model, thinking, and active-tool selection to fresh
isolated sessions. ABI 9 added fresh isolated-session launch, wait, and abort to
`SessionContext`. ABI 8 added async semantic confirmation to `UiContext`.
Each `message_update` carries a constant-size shared
`AssistantStream` handle and the current `StreamEvent` delta. Native hooks call `snapshot()` only
when they need cumulative content; cloning the event no longer clones the accumulated message.
Completed `turn_end` assistant messages remain shared.
ABI 6 shared one immutable cumulative partial instead of deep-cloning it per plugin.
Native hooks normally match on `event.update()`; `event.snapshot()` materializes the cumulative
assistant message only for hooks that need it.
ABI 7 also made command-session reload return the fresh `ReplacedSessionContext` instead of
silently retiring the caller with no continuation handle.
ABI 5 added the generation-bound Pi product context shared by agent, tool preparation/execution,
command, provider, and session callbacks. ABI 4 added provider header/response hooks,
ABI 3 added macro-derived agent hook interests, and ABI 2 added the shared `AgentContext` /
`added_tool_names` surface. Older artifacts are rejected before any Rust-ABI constructor is
resolved. The stable C descriptor remains `pi_plugin_descriptor_v1`; ABI 40 constructors use the
`pi_plugin_create_v40` and `pi_provider_plugin_create_v40` symbols. Rebuild every native plugin
against the current SDK after upgrading the host.

Every factory call creates a fresh instance. Runtime and session reload continue to use the existing
fallible generation factories: a constructor, registration, or validation failure leaves the active
generation unchanged.

`pi-plugin-manager` adds local and HTTP/GitHub Release installation, static Registry resolution,
exact target selection, dependency locking, SHA-256 verification, and a content-addressed package
store. See [plugin manager](../../pi-plugin-manager/README.md) for the release and
Registry formats. Publisher signatures, Git repository sources, OCI artifacts, update, rollback,
and store garbage collection remain later distribution milestones.

## Prompt and tool declarations

ABI 36 carries `RunSystemPrompt` in agent-start events and patches. A prepared, domain-owned
renderer resolves run-local options into ordered system sections. Plugins can update the options
and render them through that state, or return `system_prompt` for an opaque replacement.

`ToolSpec` advertises optional `output_schema` and typed `constrained_sampling`. Structured
results live in `ToolResult::structured_content`; declare their shape when returning them.
`ToolResultPatch::structured_content` explicitly replaces that value. Replacing `content` alone
drops stale structured output, matching Pi; return both fields to retain a structured result.
This layout change is covered by the exact-build fingerprint: rebuild native plugins against
the same SDK. Descriptor symbols and library lifetime are unchanged.
`CompactionEntry` and `BranchSummaryEntry` now preserve optional `from_hook` metadata.
Compactions can carry a validated `SystemMessageSnapshot`, retaining the complete extensible
system wire message rather than only rendered text. Rebuild native plugins for these additive
value-layout changes under the exact-build fingerprint. `CompactionPreparation` and `CompactionEntry` also carry optional `first_kept_entry_id`
source-cut provenance, including boundaries without visible messages; this additive layout change is
covered by the same exact-build source fingerprint. Existing v4 entries without the fields
remain readable; the v4 schema number and shared mutation sequence are unchanged.

Tool-end events and `ToolResultMessage` now carry optional `duration_ms`, measured by the owning
scheduler only for calls entering execution. Preparation failures and synthesized repair results
omit it. This value-layout change also requires rebuilding native plugins against the exact SDK.

`ModelSpec` additionally preserves optional `prompt_cache` lifetimes and
`sampling_params_by_thinking_level` metadata. Explicit empty maps remain distinct from missing
metadata in catalog/RPC serialization. Native plugins must rebuild for this value-layout change
under the existing exact-build fingerprint; descriptor symbols and library lifetime are unchanged.

`Tool::prepare_loadout` can rewrite descriptions and hide declarations for the current request.
It receives original scoped metadata and never mutates the published registry or execution rights.
`PreparedToolLoadout::declarations` retains the complete prepared definitions; `tools` contains
only the request-visible subset. The Agent records changes as typed `SystemMessage::tools_added`
and `tools_removed` deltas before publishing the pending messages. Hidden declarations remain
in committed history and are filtered only from the provider request projection. These value-layout
changes require rebuilding hosts and native plugins against the same ABI and build fingerprint.
