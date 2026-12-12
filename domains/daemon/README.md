# pi-daemon

`pi-daemon` is the Always-On Daemon domain crate (`domains/daemon`).

It re-exports the domain-neutral Always-On primitives from [`pi-daemon-kernel`](kernel/Cargo.toml)
(`storage`, `inbox`, `timers`, `memory`, `permissions`, `outbox`, and `runtime` / `ipc`) and composes
them with [`pi-coding`](../coding/Cargo.toml) under `host/` (**public exports** vs crate-internal
components):

- **Public:** `DaemonSessionRunner` (plus backward-compatible `CodingDaemonSessionRunner` type alias, `ActiveDaemonSessionInfo`, `DaemonClaimOutcome`, `DEFAULT_DAEMON_SESSION_IDLE_TTL`) implementing `DaemonSessionHost`
- **Public:** `CodingTimerSource` bridging `<agent_dir>/schedule` and trusted `<repo>/.pi/schedule` stores into `GlobalTimerTicker`
- **Public:** `ManagedWorktreeService`, `ManagedWorktree`, `WorkspaceEnterTool` (`WORKSPACE_ENTER_TOOL_NAME`), and `WorkspaceEnterMode` for lazy `read_only` / `isolated_worktree` repository access
- **Internal (`host/persona`):** initializes `0700`/`0600` `<agent_dir>/daemon/home/{instructions.md, index.md, notes/}` via public `DaemonHomeMemory`, sanitizes read-only `SOUL.md`/`USER.md` + frozen `instructions.md` into the session prefix, and disables `pi-plugin-memory-hermes` in Daemon sessions
- **Internal (`host/wakeup_prompt`):** `DaemonSessionPlugin` & `DaemonLiveApprovalGatePlugin` reshaping the base system prompt into a lean Always-On prefix (stripping TUI `<docs>` wakeup tax & static `<cwd>`, freezing the `<daemon_runtime>` three-outcomes contract ahead of `<soul>`/`<user_profile>`/`<daemon_instructions>`), assembling per-wake context (`## Active Wake Context`, `index.md` <= 4 KB, SQLite 48h `reported` ledger + `TaskCheckpoint`), registering `checkpoint_save` (omitted in Dreaming passes), and forwarding live progress events
- **Internal (`host/tool_fence`):** `DaemonBoundTool`, `DaemonDynamicScheduleTool`, and `check_daemon_tool_confinement` for live workspace/root rebinding, personal `index.md`/`notes/**` write exemptions (even in `read_only` workspaces), and constitutional write protection for `instructions.md`
- **Internal (`host/dreaming_runner`, exposed via `DaemonSessionRunner`):** drives the 24h idle Dreaming consolidation pass with public `DreamingScheduler` (0-token skip when inactive, fresh single-turn `dreaming.jsonl` excluded from `list_sessions()`, >7d `task_checkpoints` pruning on completion, `pi-plugin-budget` cooldown on exhaustion, and `IpcRequest::TriggerDream`)

First-party Always-On Daemon plugins live under `plugins/` inside this domain:

- [`plugins/channels/pi-plugin-feishu`](plugins/channels/pi-plugin-feishu/Cargo.toml): pure-Rust Feishu/Lark `ChannelPlugin` (outbound WebSocket `pbbp2`, CardKit v1 streaming + `PATCH` fallback, interactive approval cards, and attachment delivery)

`domains/coding` (`pi-coding`) stays completely decoupled from `pi-daemon` and `pi-daemon-kernel` (enforced by `crates/pi/tests/dependency_graph.rs`).
