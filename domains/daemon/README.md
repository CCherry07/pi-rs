# pi-daemon

`pi-daemon` is the Always-On Daemon domain crate (`domains/daemon`).

It re-exports the domain-neutral Always-On primitives from [`pi-daemon-kernel`](kernel/Cargo.toml)
(`storage`, `inbox`, `timers`, `memory`, `permissions`, `outbox`, and `runtime` / `ipc`) and composes
them with [`pi-coding`](../coding/Cargo.toml) under `host/`:

- `DaemonSessionRunner` (plus backward-compatible `CodingDaemonSessionRunner` type alias) implementing `DaemonSessionHost`
- `CodingTimerSource` bridging `<agent_dir>/schedule` and trusted `<repo>/.pi/schedule` stores into `GlobalTimerTicker`
- `DaemonBoundTool`, `DaemonDynamicScheduleTool`, and `check_daemon_tool_confinement` for live workspace/root rebinding
- `DaemonSessionPlugin` and `DaemonLiveApprovalGatePlugin` for wakeup prompt assembly and approval gating
- `ManagedWorktreeService` and `WorkspaceEnterTool` (`workspace_enter`) for lazy `read_only` / `isolated_worktree` repository access

`domains/coding` (`pi-coding`) stays completely decoupled from `pi-daemon` and `pi-daemon-kernel`.
