# pi-daemon

`pi-daemon` is the Always-On Daemon domain crate (`domains/daemon`).

It re-exports the domain-neutral Always-On primitives from [`pi-daemon-kernel`](kernel/Cargo.toml)
(`storage`, `inbox`, `timers`, `memory`, `permissions`, `outbox`, and `runtime` / `ipc`) and composes
them with [`pi-coding`](../coding/Cargo.toml) under `host/`:

- `DaemonSessionRunner` (plus backward-compatible `CodingDaemonSessionRunner` type alias) implementing `DaemonSessionHost`
- `DaemonHomeMemory` + `persona` initializing `0700`/`0600` `<agent_dir>/daemon/home/{instructions.md, index.md, notes/}`, sanitizing read-only `SOUL.md`/`USER.md` + frozen `instructions.md` into the session prefix, and disabling `pi-plugin-memory-hermes` in Daemon sessions
- `DaemonSessionPlugin` & `DaemonLiveApprovalGatePlugin` assembling Lean Wakeup context (`index.md` <= 4 KB + SQLite 48h `reported` ledger + `TaskCheckpoint`), registering `checkpoint_save`, and forwarding live progress events
- `DaemonBoundTool`, `DaemonDynamicScheduleTool`, and `check_daemon_tool_confinement` for live workspace/root rebinding, personal `index.md`/`notes/**` write exemptions (even in `read_only` workspaces), and constitutional write protection for `instructions.md`
- `dreaming_runner` + `DreamingScheduler` driving the 24h idle Dreaming consolidation pass (0-token skip when inactive, fresh single-turn `dreaming.jsonl` excluded from `list_sessions()`, >7d `task_checkpoints` pruning, `pi-plugin-budget` 24h cooldown on exhaustion, and `IpcRequest::TriggerDream`)
- `CodingTimerSource` bridging `<agent_dir>/schedule` and trusted `<repo>/.pi/schedule` stores into `GlobalTimerTicker`
- `ManagedWorktreeService` and `WorkspaceEnterTool` (`workspace_enter`) for lazy `read_only` / `isolated_worktree` repository access

`domains/coding` (`pi-coding`) stays completely decoupled from `pi-daemon` and `pi-daemon-kernel` (enforced by `crates/pi/tests/dependency_graph.rs`).
