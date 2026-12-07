# pi-plugin

Shared plugin contracts for pi-rs. One `Plugin` owns typed preparation, registration, Agent hooks and Session hooks.
`ProviderPlugin` remains a separate interface for providers, routing and model catalogs.

```rust
use std::sync::atomic::{AtomicBool, Ordering};
use pi_plugin::{Plugin, PluginId, SessionPluginContext, PluginError, SessionStartEvent};

#[derive(Default)]
struct Example {
    started: AtomicBool,
}

#[pi_plugin::plugin]
impl Plugin for Example {
    fn id(&self) -> PluginId { PluginId::new("example") }

    async fn session_start(
        &self,
        _: &SessionPluginContext,
        _: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        self.started.store(true, Ordering::Release);
        Ok(())
    }
    // register(), before_agent_start(), tool_call(), session_shutdown(), etc.
    // use the same instance and state.
}
```

Register once on `PiRuntime::builder()` using `plugin_factory`, `try_plugin`, or typed
`prepare_plugin::<P>(options)`. `AgentSessionOptions` has no separate plugin list.
`PluginDriver` owns the immutable registration set and directly dispatches both callback families.
Session dispatch receives a `SessionDispatchContext` containing identity and generation; capabilities
come from the driver's generation-bound context. Agent, Session and Provider hooks return `PluginError`.
`diagnostics()` / `take_diagnostics()` expose one ordered stream for Agent and Session failures.
Each `PluginDiagnostic` carries a typed `PluginHook` and optional generation metadata (present
for Session and Provider callbacks). Hook names keep their string representation in JSON;
custom background-operation names are preserved. Callbacks retain registration order and error
isolation; a before-hook cancellation still stops subsequent callbacks.

Configured plugins define construction alongside their callbacks in the same trait impl:

```rust
use pi_plugin::{Plugin, PluginId, PrepareContext, PrepareError};
use serde::Deserialize;

#[derive(Clone, Deserialize)]
struct Options {
    enabled: Option<bool>,
}

struct Example { enabled: bool }

#[pi_plugin::plugin]
impl Plugin for Example {
    type Options = Options;

    fn id(&self) -> PluginId { PluginId::new("example") }

    fn prepare(context: &PrepareContext, overrides: Options) -> Result<Option<Self>, PrepareError> {
        // A real plugin reads domain environment facts from `context.env()` (typed extensions
        // in-process or JSON metadata across native `cdylib` boundaries).
        let _profile: Option<String> = context.env().metadata("example.profile").ok().flatten();
        let enabled = overrides.enabled.unwrap_or(true);
        Ok(enabled.then_some(Self { enabled }))
    }
}
```

Recommended precedence: explicit optional overrides > plugin config file > defaults. No `new()` is
required and no shared product settings schema is imposed. `None` disables the plugin for that
candidate. `Options` and `prepare` require `Self: Sized`, so the runtime still uses `Arc<dyn Plugin>`
without carrying an options type. `ProviderPlugin` owns the same construction members independently.
`Options` describes user-configurable plugin inputs. Native loaders pass manifest `[options]`
without knowing individual fields; plugins own the type, validation, defaults and config-file
loading. Host-derived facts belong in `PrepareContext`. Product wiring should use default options
when it has no user overrides, leaving private configuration resolution inside the plugin.
The static plugin macros supply `type Options = ()` when omitted. A plugin constructed through a
host closure can omit `prepare`; calling its default typed preparation returns an initialization
error explaining that a host-provided factory is required. Native plugins without `factory` get
both unit options and a `prepare` implementation using `Default`.

To migrate, move `type Options` and `fn prepare` from the former `PluginFactory` impl into the
`Plugin` or `ProviderPlugin` impl, and import that trait at direct preparation call sites.
`prepare_plugin` requires only `P: Plugin + 'static` and cloneable options.

`PrepareContext::new(environment)` exposes an immutable, domain-neutral `Environment` through
`env()`, carrying both open JSON metadata (readable across native `cdylib` and JavaScript
boundaries) and zero-cost in-process typed extensions. Domain hosts attach their own concepts
(for example, Coding attaches `WorkspaceSnapshot`, `agent_dir`, and `project_trusted` via
`pi-workspace`'s `coding_environment` and reads them through `CodingContextExt`). The framework
itself does not bake in filesystem directories, workspaces, or trust policy. Runtime typed
registration (`prepare_plugin::<P>(options)`) builds `PrepareContext` directly from the runtime's
configured `Environment` on every preparation.

Preparation occurs before registration and complete generation validation. Failure preserves the
active generation. A successful product reload shuts down the old instances, starts the new ones,
then publishes the replacement. Prepare only unpublished state; start workers in `session_start`
and clean them up in `session_shutdown`/`Drop`. Factories can retain resource caches across reloads;
reuse must account for all relevant inputs, including config, code, resources, paths and trust.

`pi-plugin` depends inward on `pi-core`, which holds messages, models, tool data and shared Pi v4
wire values. Executable Tool/Command/Provider contracts, capabilities, registries and ModelRuntime
live here. Storage and orchestration remain in `pi-session`, `pi-agent` and `pi-runtime`.

## Command argument completion

`RegisterContext::register_command_with_completions(command, Vec<UiCompletion>)` attaches finite,
ordered argument candidates to the command during registration. The existing `register_command`
remains equivalent to an empty completion catalog. Duplicate names reject both command and metadata;
no live registry update or additional callback lifecycle is introduced.

`FrozenRegistries::command_completions()` returns detached `CommandCompletions` snapshots in command
registration order. `SessionCatalog` exposes the same generation-local view. `matching(prefix)`
matches whitespace-delimited positional arguments: preceding words are exact, the current word is
a case-sensitive prefix, and only candidates at that depth appear. `UiCompletion.value` replaces the
complete argument string, excluding the slash-command name; a trailing space advances to the next
argument. `label` and optional `description` belong to the owner. This is not a shell parser or an
arbitrary dynamic JavaScript completion callback.

The native CLI consumes these snapshots through its generic selector: Tab or the first Enter completes
the draft, and a subsequent Enter executes the completed invocation. Escape dismisses suggestions.
Replacement rebuilds the metadata with the owning generation; failed preparation keeps the previous
catalog. Reading candidates executes no plugin code, discovers no files and persists no session data.
Existing exact-build fingerprint checks require rebuilding native plugins against the changed SDK;
command vtables, exported descriptors and library-lifetime policy are unchanged.

Native authors enable the `native` feature and use `pi_plugin::prelude` and `#[pi_plugin::native_plugin]`. Configured native plugins
use `#[pi_plugin::native_plugin(factory)]` and additionally derive `schemars::JsonSchema` for options.
Ratatui TUI plugins enable `features = ["native", "ratatui"]`, implement the companion `pi_plugin::ratatui::TuiPlugin` trait, and annotate their `impl Plugin` with `#[pi_plugin::native_plugin(ratatui)]` (combinable with `factory` and `id = "..."`).
ABI 42 has two kinds (`plugin`, `provider`), passes domain-neutral `Environment` and generic
`PluginSettingsStore` namespaces through `PrepareContext` and `CommandContext`, exposes the lean
semantic `Presentation` IR plus background `ActivitySnapshot` publishing and isolated-session
progress subscriptions, and adds layout-invariant Ratatui descriptor metadata plus dual-handle
`pi_plugin_create_tui_v42` exports (while preserving headless loading via `pi_plugin_create_v42`);
older native libraries must be rebuilt. The SDK owns
exports, macros generate their glue, and `pi-plugin-manager::loader` owns discovery and library lifetime.

See the [native author guide](docs/native.md) and [host manager](../pi-plugin-manager/README.md).
