mod dreaming_runner;
mod host_impl;
mod persona;
mod timer_source;
mod tool_fence;
mod wakeup_prompt;
mod workspace_tool;
mod worktrees;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pi::MultiSessionManager;
use pi::session::{
    OpenSessionOptions, PiSession, PluginContextBinding, SessionGenerationOverlay,
    SessionRepository,
};
use pi_coding::{
    Config, ProductSessionFactory, ProjectTrustService, expand_tilde_path, jsonl_session_options,
};
use pi_daemon_kernel::{
    AccessProfile, ApprovalGatePlugin, ApprovalService, DREAM_SESSION_FILENAME, DaemonError,
    DaemonHomeMemory, DaemonStore, DreamingConfig, DreamingScheduler, DurableInbox, DurableOutbox,
    FinalizeRunOutcome, GlobalTimerTicker, LiveEventSink, OutboxEnqueueRequest, OutboxTarget,
    OwnerPermissionMode, PairingService, PermissionConfig, PermissionRuleSet, RulePersister,
    RunOutboxContext, UnattendedPolicy, is_dream_thread,
};
use pi_js_plugin::JsPluginHost;
use pi_plugin::PresentationMode;
use pi_plugin::SessionExecutionOrigin;
use pi_plugin::channel::{ChannelPluginDriver, OutboundLevel, ThreadKey};
use pi_plugin_bash::BashToolOptions;
use pi_plugin_workspace::NamedWorkspacePreset;
use pi_session_jsonl::JsonlSessionRepo;
use pi_settings::SettingsManager;
use pi_workspace::{CreateSessionOptionsWorkspaceExt, WorkspaceSpec};
use serde::{Deserialize, Serialize};

pub use timer_source::CodingTimerSource;
pub use workspace_tool::{WORKSPACE_ENTER_TOOL_NAME, WorkspaceEnterMode, WorkspaceEnterTool};
pub use worktrees::{ManagedWorktree, ManagedWorktreeService};

use wakeup_prompt::{DaemonLiveApprovalGatePlugin, DaemonSessionPlugin};
use workspace_tool::{
    DaemonSessionState, DaemonWorkspaceState, merge_allowlisted_commands,
    read_persisted_workspace_state,
};
use worktrees::{ensure_private_dir, short_hex_hash};

/// Default idle eviction TTL for daemon-managed [`PiSession`]s (5 minutes).
pub const DEFAULT_DAEMON_SESSION_IDLE_TTL: Duration = Duration::from_secs(300);

/// Snapshot of an in-memory cached daemon session reported by [`DaemonSessionRunner::active_sessions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveDaemonSessionInfo {
    pub thread: ThreadKey,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<PathBuf>,
    pub active_cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace: Option<String>,
    pub is_idle: bool,
    pub idle_for_ms: u64,
}

/// Summary returned after [`DaemonSessionRunner::execute_claim`] completes one [`pi_daemon_kernel::InboxClaim`].
#[derive(Debug, Clone)]
pub struct DaemonClaimOutcome {
    pub claim_id: String,
    pub thread: ThreadKey,
    pub session_id: String,
    pub session_file: Option<PathBuf>,
    pub active_cwd: PathBuf,
    pub active_workspace: Option<String>,
    pub assistant_text: Option<String>,
    pub finalize_outcome: FinalizeRunOutcome,
    pub diagnostics: Vec<String>,
    pub deferred_for_approval: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedThreadBinding {
    thread: ThreadKey,
    session_id: String,
    jsonl_path: PathBuf,
}

#[derive(Clone)]
struct CachedDaemonSession {
    thread: ThreadKey,
    session: PiSession,
    state: Arc<DaemonSessionState>,
    jsonl_path: PathBuf,
    use_subagent_origin: bool,
    last_target: OutboxTarget,
    last_active_at: Instant,
    diagnostics_reported: Arc<AtomicBool>,
}

/// Backward-compatible type alias preserved for callers migrating from `pi_coding::CodingDaemonSessionRunner`.
pub type CodingDaemonSessionRunner = DaemonSessionRunner;

/// Coding-domain daemon session runner executing [`pi_daemon_kernel::InboxClaim`]s against
/// `idle_ttl`-cached [`PiSession`]s with lazy `workspace_enter` worktrees and native-only
/// JavaScript extension fallback.
pub struct DaemonSessionRunner {
    base_config: Config,
    owner_config: Config,
    home_memory: DaemonHomeMemory,
    frozen_prefix: Arc<[String]>,
    home_dir: PathBuf,
    sessions_dir: PathBuf,
    settings: SettingsManager,
    project_trust: ProjectTrustService,
    store: DaemonStore,
    pairing: PairingService,
    inbox: DurableInbox,
    outbox: DurableOutbox,
    approvals: ApprovalService,
    worktrees: ManagedWorktreeService,
    budget_service: Arc<pi_plugin_budget::BudgetService>,
    owner_manager: MultiSessionManager,
    idle_ttl: Duration,
    timer_ticker: Option<GlobalTimerTicker>,
    channel_driver: Option<Arc<ChannelPluginDriver>>,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
    mcp_oauth_host: Option<Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
    permission_config: Arc<std::sync::RwLock<PermissionConfig>>,
    dreaming_config: Arc<std::sync::RwLock<DreamingConfig>>,
    dreaming_scheduler: DreamingScheduler,
    dream_lock: Arc<tokio::sync::Mutex<()>>,
    active_ordinary_claims: Arc<AtomicUsize>,
    extra_readonly_tools: BTreeSet<String>,
    base_allowlisted_build_commands: Vec<String>,
    extra_presets: Arc<BTreeMap<String, NamedWorkspacePreset>>,
    cache: Mutex<HashMap<ThreadKey, CachedDaemonSession>>,
    session_id_to_thread: Mutex<HashMap<String, ThreadKey>>,
    adopted_locators: Mutex<HashMap<ThreadKey, PathBuf>>,
    live_event_sink: std::sync::RwLock<Option<LiveEventSink>>,
}

impl std::fmt::Debug for DaemonSessionRunner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active_count = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        formatter
            .debug_struct("DaemonSessionRunner")
            .field("home_dir", &self.home_dir)
            .field("sessions_dir", &self.sessions_dir)
            .field("idle_ttl", &self.idle_ttl)
            .field("active_sessions", &active_count)
            .finish_non_exhaustive()
    }
}

impl DaemonSessionRunner {
    pub fn new(mut config: Config, store: DaemonStore) -> Result<Self, DaemonError> {
        // Disable `pi-plugin-memory-hermes` unconditionally for Daemon sessions;
        // `DaemonHomeMemory` + `persona::load_frozen_daemon_prefix` own Daemon memory.
        config.features.memory = false;
        fs::create_dir_all(&config.agent_dir)?;

        let daemon_root = config.agent_dir.join("daemon");
        let home_memory = DaemonHomeMemory::open_and_initialize_dir(&daemon_root)?;
        let home_dir = home_memory.home_dir().to_path_buf();
        let sessions_dir = daemon_root.join("sessions");
        ensure_private_dir(&sessions_dir).map_err(DaemonError::InsecurePath)?;
        let frozen_prefix: Arc<[String]> =
            persona::load_frozen_daemon_prefix(&config.agent_dir, &home_memory).into();

        let settings = SettingsManager::new(&config.agent_dir);
        let initial_settings = settings.load(&config.settings_context(false));
        let default_trust = initial_settings.default_project_trust();
        let initial_permission_config = Arc::new(std::sync::RwLock::new(
            permission_config_from_settings(&initial_settings.global().permissions),
        ));
        let (project_trust, _trust_rx) = ProjectTrustService::new(
            &config.agent_dir,
            config.trust_override,
            false,
            default_trust,
        )
        .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;

        let mut owner_config = config.clone();
        owner_config.cwd = home_dir.clone();
        owner_config.workspace = None;
        owner_config.workspace_preset = None;
        owner_config.additional_dirs.clear();

        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store.clone(), pairing.clone());
        let outbox = DurableOutbox::new(store.clone(), pairing.clone());
        let outbox_for_budget = outbox.clone();
        let budget_service = pi_plugin_budget::BudgetService::from_agent_dir(&config.agent_dir)
            .with_alert_sink(Arc::new(move |alert: pi_plugin_budget::BudgetAlert| {
                let now_ms = pi_utils::time::unix_timestamp_ms();
                let mut req = OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Digest,
                    alert.owner_message,
                );
                req.topic_key = Some(format!(
                    "budget:{}:{}",
                    alert.scope_key,
                    alert.kind.as_str()
                ));
                let _ = outbox_for_budget.enqueue(req, now_ms);
            }));

        let owner_manager = build_manager(
            owner_config.clone(),
            project_trust.clone(),
            settings.clone(),
            Arc::clone(&budget_service),
            None,
            None,
        );

        let approvals = ApprovalService::new(store.clone(), outbox.clone()).with_rule_persister(
            build_rule_persister(settings.clone(), Arc::clone(&initial_permission_config)),
        );
        let worktrees = ManagedWorktreeService::new(&config.agent_dir);

        let persisted_index = load_persisted_session_index(&sessions_dir);
        let dreaming_config = Arc::new(std::sync::RwLock::new(DreamingConfig::default()));
        let dreaming_scheduler = DreamingScheduler::new(
            store.clone(),
            inbox.clone(),
            sessions_dir.clone(),
            DreamingConfig::default(),
        )
        .with_shared_config(Arc::clone(&dreaming_config));

        Ok(Self {
            base_config: config,
            owner_config,
            home_memory,
            frozen_prefix,
            home_dir,
            sessions_dir,
            settings,
            project_trust,
            store,
            pairing,
            inbox,
            outbox,
            approvals,
            worktrees,
            budget_service,
            owner_manager,
            idle_ttl: DEFAULT_DAEMON_SESSION_IDLE_TTL,
            timer_ticker: None,
            channel_driver: None,
            js_plugin_host: None,
            mcp_oauth_host: None,
            permission_config: initial_permission_config,
            dreaming_config,
            dreaming_scheduler,
            dream_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_ordinary_claims: Arc::new(AtomicUsize::new(0)),
            extra_readonly_tools: BTreeSet::new(),
            base_allowlisted_build_commands: Vec::new(),
            extra_presets: Arc::new(BTreeMap::new()),
            cache: Mutex::new(HashMap::new()),
            session_id_to_thread: Mutex::new(persisted_index),
            adopted_locators: Mutex::new(HashMap::new()),
            live_event_sink: std::sync::RwLock::new(None),
        })
    }

    pub fn with_idle_ttl(mut self, idle_ttl: Duration) -> Self {
        self.idle_ttl = idle_ttl;
        self
    }

    pub fn with_timer_ticker(mut self, ticker: GlobalTimerTicker) -> Self {
        self.timer_ticker = Some(ticker);
        self
    }

    pub fn with_channel_driver(mut self, driver: Arc<ChannelPluginDriver>) -> Self {
        self.channel_driver = Some(driver);
        self
    }

    pub fn with_js_plugin_host(mut self, host: Arc<dyn JsPluginHost>) -> Self {
        self.js_plugin_host = Some(host);
        self.rebuild_managers();
        self
    }

    pub fn with_mcp_oauth_host(mut self, host: Arc<dyn pi_plugin_mcp::McpOAuthHost>) -> Self {
        self.mcp_oauth_host = Some(host);
        self.rebuild_managers();
        self
    }

    pub fn with_readonly_tools(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for tool in tools {
            let trimmed = tool.into().trim().to_owned();
            if !trimmed.is_empty() {
                self.extra_readonly_tools.insert(trimmed);
            }
        }
        self
    }

    pub fn with_permission_mode(self, mode: OwnerPermissionMode) -> Self {
        self.permission_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode = mode;
        self
    }

    pub fn with_shared_permission_config(
        mut self,
        config: Arc<std::sync::RwLock<PermissionConfig>>,
    ) -> Self {
        self.approvals = self.approvals.with_rule_persister(build_rule_persister(
            self.settings.clone(),
            Arc::clone(&config),
        ));
        self.permission_config = config;
        self
    }

    pub fn permission_config(&self) -> PermissionConfig {
        self.permission_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn permission_mode(&self) -> OwnerPermissionMode {
        self.permission_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode
    }

    pub fn with_shared_dreaming_config(
        mut self,
        config: Arc<std::sync::RwLock<DreamingConfig>>,
    ) -> Self {
        self.dreaming_scheduler = self
            .dreaming_scheduler
            .with_shared_config(Arc::clone(&config));
        self.dreaming_config = config;
        self
    }

    pub fn dreaming_config(&self) -> DreamingConfig {
        self.dreaming_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn dreaming_scheduler(&self) -> &DreamingScheduler {
        &self.dreaming_scheduler
    }

    /// Returns a [`RulePersister`] that atomically appends remembered `permissions.allow` rules
    /// to global `settings.json` and hot-updates this runner's shared [`PermissionConfig`].
    pub fn rule_persister(&self) -> RulePersister {
        build_rule_persister(self.settings.clone(), Arc::clone(&self.permission_config))
    }

    pub fn with_allowlisted_build_commands(
        mut self,
        commands: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let extra: Vec<String> = commands.into_iter().map(Into::into).collect();
        self.base_allowlisted_build_commands =
            merge_allowlisted_commands(&self.base_allowlisted_build_commands, &extra);
        self
    }

    pub fn with_workspace_preset(mut self, preset: NamedWorkspacePreset) -> Self {
        let mut map = (*self.extra_presets).clone();
        map.insert(preset.name.clone(), preset);
        self.extra_presets = Arc::new(map);
        self
    }

    fn rebuild_managers(&mut self) {
        self.owner_manager = build_manager(
            self.owner_config.clone(),
            self.project_trust.clone(),
            self.settings.clone(),
            Arc::clone(&self.budget_service),
            self.js_plugin_host.clone(),
            self.mcp_oauth_host.clone(),
        );
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    pub fn home_memory(&self) -> &DaemonHomeMemory {
        &self.home_memory
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    pub fn pairing(&self) -> &PairingService {
        &self.pairing
    }

    pub fn inbox(&self) -> &DurableInbox {
        &self.inbox
    }

    pub fn outbox(&self) -> &DurableOutbox {
        &self.outbox
    }

    pub fn approvals(&self) -> &ApprovalService {
        &self.approvals
    }

    pub fn worktrees(&self) -> &ManagedWorktreeService {
        &self.worktrees
    }

    pub fn timer_source(&self) -> CodingTimerSource {
        let mut source =
            CodingTimerSource::new(&self.base_config.agent_dir, self.project_trust.clone())
                .with_configured_cwd(&self.base_config.cwd);
        for preset in self.extra_presets.values() {
            source = source.with_workspace_preset(preset.clone());
        }
        source
    }

    pub fn timer_ticker(&self) -> Option<&GlobalTimerTicker> {
        self.timer_ticker.as_ref()
    }

    /// Snapshots all currently cached in-memory daemon sessions.
    pub fn active_sessions(&self) -> Vec<ActiveDaemonSessionInfo> {
        let now = Instant::now();
        let mut list: Vec<ActiveDaemonSessionInfo> = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|entry| {
                let current = entry.session.current();
                ActiveDaemonSessionInfo {
                    thread: entry.thread.clone(),
                    session_id: entry.session.id(),
                    session_file: entry
                        .session
                        .session_file()
                        .or_else(|| Some(entry.jsonl_path.clone())),
                    active_cwd: entry.state.active_cwd(),
                    active_workspace: entry.state.active_workspace_name(),
                    is_idle: current.is_idle(),
                    idle_for_ms: u64::try_from(
                        now.saturating_duration_since(entry.last_active_at)
                            .as_millis(),
                    )
                    .unwrap_or(u64::MAX),
                }
            })
            .collect();
        list.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        list
    }

    /// Closes and evicts idle sessions from memory whose idle time has reached `self.idle_ttl`,
    /// preserving their Pi v4 JSONL session logs and workspace sidecars on disk for seamless resume.
    pub async fn evict_idle_sessions(&self) -> usize {
        let now = Instant::now();
        let to_evict: Vec<CachedDaemonSession> = {
            let mut guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expired_keys: Vec<ThreadKey> = guard
                .iter()
                .filter(|(_, entry)| {
                    entry.session.current().is_idle()
                        && now.saturating_duration_since(entry.last_active_at) >= self.idle_ttl
                })
                .map(|(thread, _)| thread.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };

        let mut evicted = 0;
        for entry in to_evict {
            let _ = self.owner_manager.close_session(&entry.session).await;
            evicted += 1;
        }
        evicted
    }

    /// Releases an in-memory session lease for `thread` (closing the live handle while keeping
    /// its persisted Pi v4 JSONL file on disk, e.g. for `pi attach`).
    pub async fn release_session_lease(&self, thread: &ThreadKey) -> bool {
        let removed = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(thread);
        let Some(entry) = removed else {
            return false;
        };
        let _ = self.owner_manager.close_session(&entry.session).await;
        true
    }

    /// Releases an in-memory session lease by `session_id`, returning its JSONL file path if known.
    pub async fn release_session_by_id(&self, session_id: &str) -> Option<PathBuf> {
        let thread = {
            let cache_guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache_guard
                .iter()
                .find_map(|(thread, entry)| {
                    (entry.session.id() == session_id).then(|| thread.clone())
                })
                .or_else(|| {
                    self.session_id_to_thread
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(session_id)
                        .cloned()
                })
        }?;
        let path = self.jsonl_path_for_thread(&thread);
        let _ = self.release_session_lease(&thread).await;
        path.exists().then_some(path)
    }

    /// Binds `thread` to an existing Pi v4 JSONL session file on disk (`pi handoff` / `AdoptSession`),
    /// returning the adopted session ID.
    pub async fn adopt_session(
        &self,
        thread: &ThreadKey,
        session_locator: &Path,
    ) -> Result<String, DaemonError> {
        let canonical = fs::canonicalize(session_locator).map_err(|err| {
            DaemonError::InvalidInput(format!(
                "cannot adopt session {}: {err}",
                session_locator.display()
            ))
        })?;
        let doc = pi_session_jsonl::read_jsonl(&canonical).map_err(|err| {
            DaemonError::InvalidInput(format!(
                "invalid Pi v4 session {}: {err}",
                canonical.display()
            ))
        })?;
        let _ = self.release_session_lease(thread).await;
        self.adopted_locators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread.clone(), canonical.clone());
        self.record_thread_binding(thread, &doc.header.id, &canonical);
        Ok(doc.header.id)
    }

    /// Gracefully closes all cached daemon sessions.
    pub async fn shutdown(&self) -> Result<(), DaemonError> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.owner_manager
            .shutdown()
            .await
            .map_err(|err| DaemonError::TransientStorage(err.to_string()))?;
        Ok(())
    }

    async fn acquire_session_for_thread(
        &self,
        thread: &ThreadKey,
        access_profile: &AccessProfile,
        run_ctx: &RunOutboxContext,
        chain_depth: u32,
        use_subagent_origin: bool,
    ) -> Result<CachedDaemonSession, DaemonError> {
        let stale_origin_entry = {
            let mut guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get_mut(thread) {
                if existing.use_subagent_origin == use_subagent_origin {
                    existing.last_active_at = Instant::now();
                    return Ok(existing.clone());
                }
                guard.remove(thread)
            } else {
                None
            }
        };
        let inherited_diagnostics_reported = stale_origin_entry
            .as_ref()
            .map(|entry| Arc::clone(&entry.diagnostics_reported));
        if let Some(evicted) = stale_origin_entry {
            let _ = self.owner_manager.close_session(&evicted.session).await;
        }

        let jsonl_path = self.jsonl_path_for_thread(thread);
        let state_sidecar_path = Some(self.workspace_sidecar_path_for_thread(thread));

        let AccessProfile::Owner {
            in_isolated_worktree,
            allowlisted_build_commands,
            ..
        } = access_profile;
        let merged_allowlist = merge_allowlisted_commands(
            &self.base_allowlisted_build_commands,
            allowlisted_build_commands,
        );
        let initial_ws_state = DaemonWorkspaceState {
            workspace_name: None,
            mode: None,
            snapshot: WorkspaceSpec::from_cwd(&self.home_dir).snapshot(),
            confine_to_roots: false,
            worktree: None,
            workspace_instructions: None,
            context_files: Vec::new(),
        };
        let initial_profile = AccessProfile::Owner {
            in_isolated_worktree: *in_isolated_worktree,
            allowlisted_build_commands: merged_allowlist,
            is_background_wake: use_subagent_origin,
        };

        let state = Arc::new(DaemonSessionState::new(
            self.base_config.agent_dir.clone(),
            self.home_memory.clone(),
            self.project_trust.clone(),
            false,
            initial_ws_state,
            initial_profile,
            self.base_allowlisted_build_commands.clone(),
            state_sidecar_path.clone(),
        ));
        if let Some(ref sidecar) = state_sidecar_path
            && let Some(persisted) =
                read_persisted_workspace_state(sidecar).map_err(DaemonError::FatalStorage)?
        {
            state.apply_persisted(&persisted);
        }
        state.set_run_context(Some(run_ctx.clone()), chain_depth);

        let overlay =
            self.build_generation_overlay(thread.clone(), Arc::clone(&state), use_subagent_origin);

        let session = if jsonl_path.exists() {
            self.owner_manager
                .open_session(
                    &jsonl_path,
                    OpenSessionOptions {
                        generation_overlay: overlay,
                    },
                )
                .await
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?
        } else {
            let create_opts = jsonl_session_options(&jsonl_path)
                .overlay(overlay)
                .with_cwd(&self.home_dir)
                .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;
            self.owner_manager
                .create_session(create_opts)
                .await
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?
        };

        let session_id = session.id();
        state.set_session_id_hint(session_id.clone());
        self.record_thread_binding(thread, &session_id, &jsonl_path);

        let entry = CachedDaemonSession {
            thread: thread.clone(),
            session,
            state,
            jsonl_path,
            use_subagent_origin,
            last_target: run_ctx.target().clone(),
            last_active_at: Instant::now(),
            diagnostics_reported: inherited_diagnostics_reported
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
        };
        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .entry(thread.clone())
            .or_insert_with(|| entry.clone())
            .clone())
    }

    fn build_generation_overlay(
        &self,
        bound_thread: ThreadKey,
        state: Arc<DaemonSessionState>,
        use_subagent_origin: bool,
    ) -> SessionGenerationOverlay {
        self.build_generation_overlay_with_permission_config(
            bound_thread,
            state,
            use_subagent_origin,
            None,
        )
    }

    fn build_generation_overlay_with_permission_config(
        &self,
        bound_thread: ThreadKey,
        state: Arc<DaemonSessionState>,
        use_subagent_origin: bool,
        permission_config_override: Option<Arc<std::sync::RwLock<PermissionConfig>>>,
    ) -> SessionGenerationOverlay {
        let settings_snapshot = self.settings.load(
            &self
                .owner_config
                .settings_context(state.is_project_trusted()),
        );
        let effective_settings = settings_snapshot.effective();
        let effective_features = self.owner_config.effective_features(effective_settings);
        let auto_resize_images = effective_settings.images.auto_resize;
        let has_hashline = effective_features.hashline;
        let has_schedule = effective_features.schedule;
        let bash_options = BashToolOptions::new(
            effective_settings
                .shell_path
                .as_deref()
                .map(expand_tilde_path),
            effective_settings.shell_command_prefix.clone(),
        );

        let outbox = self.outbox.clone();
        let worktrees = self.worktrees.clone();
        let channel_driver = self.channel_driver.clone();
        let extra_presets = Arc::clone(&self.extra_presets);
        let state_for_daemon_plugin = Arc::clone(&state);

        let approvals = self.approvals.clone();
        let effective_permission_config = permission_config_override
            .as_ref()
            .map(|cfg| {
                cfg.read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_else(|| self.permission_config());
        let shared_permission_config =
            permission_config_override.unwrap_or_else(|| Arc::clone(&self.permission_config));
        let scoped_overlay_perms = if self.owner_config.workspace_preset.is_some() {
            &settings_snapshot.workspace().permissions
        } else {
            &settings_snapshot.project().permissions
        };
        let scoped_rules = PermissionRuleSet {
            deny: scoped_overlay_perms.deny.clone(),
            ask: scoped_overlay_perms.ask.clone(),
            allow: scoped_overlay_perms.allow.clone(),
        };
        let policy = UnattendedPolicy::new()
            .with_permission_config(effective_permission_config)
            .with_rules(scoped_rules)
            .with_readonly_tools(self.extra_readonly_tools.iter().cloned())
            .with_daemon_home(self.home_memory.clone())
            .with_cwd(state.active_cwd());
        let state_for_approval_gate = Arc::clone(&state);
        let frozen_prefix = Arc::clone(&self.frozen_prefix);

        let mut overlay = SessionGenerationOverlay::new();
        if use_subagent_origin {
            overlay = overlay.with_execution_origin(SessionExecutionOrigin::Subagent);
        }
        if is_dream_thread(&bound_thread) {
            let mut dream_allowed_tools = vec![
                "read".to_owned(),
                "grep".to_owned(),
                "find".to_owned(),
                "ls".to_owned(),
                "write".to_owned(),
                "edit".to_owned(),
                "bash".to_owned(),
                "powershell".to_owned(),
            ];
            if has_hashline {
                dream_allowed_tools.push("hashline_edit".to_owned());
            }
            overlay = overlay.with_allowed_tools(dream_allowed_tools);
        }

        overlay
            .with_plugin(move || {
                Arc::new(DaemonSessionPlugin {
                    state: Arc::clone(&state_for_daemon_plugin),
                    outbox: outbox.clone(),
                    worktrees: worktrees.clone(),
                    channel_driver: channel_driver.clone(),
                    bound_thread: bound_thread.clone(),
                    extra_presets: Arc::clone(&extra_presets),
                    frozen_prefix: Arc::clone(&frozen_prefix),
                    auto_resize_images,
                    has_hashline,
                    has_schedule,
                    bash_options: bash_options.clone(),
                })
            })
            .with_plugin(move || {
                let clock_state = Arc::clone(&state_for_approval_gate);
                let mut gate = ApprovalGatePlugin::new(approvals.clone())
                    .with_policy(policy.clone())
                    .with_shared_permission_config(Arc::clone(&shared_permission_config))
                    .with_shared_access_profile(Arc::clone(&state_for_approval_gate.access_profile))
                    .with_clock(move || clock_state.effective_now_ms());
                if let Some(sid) = state_for_approval_gate.session_id_hint() {
                    gate = gate.with_session_id(sid);
                }
                Arc::new(DaemonLiveApprovalGatePlugin {
                    inner: gate,
                    state: Arc::clone(&state_for_approval_gate),
                })
            })
    }

    fn resolve_adoptable_session_path(
        &self,
        session_id_or_path: &str,
    ) -> Result<PathBuf, DaemonError> {
        let candidate = Path::new(session_id_or_path.trim());
        if candidate.is_file()
            && candidate.file_name().and_then(|n| n.to_str()) != Some(DREAM_SESSION_FILENAME)
        {
            return Ok(candidate.to_path_buf());
        }
        let target_id = session_id_or_path.trim();
        for root in [
            self.sessions_dir.clone(),
            self.base_config.agent_dir.join("sessions"),
        ] {
            if !root.is_dir() {
                continue;
            }
            let repo = JsonlSessionRepo::new(&root);
            if let Ok(summaries) = SessionRepository::list(&repo)
                && let Some(path) = summaries
                    .into_iter()
                    .find(|summary| {
                        summary.id == target_id
                            && summary
                                .session_file
                                .as_deref()
                                .and_then(|p| p.file_name())
                                .and_then(|n| n.to_str())
                                != Some(DREAM_SESSION_FILENAME)
                    })
                    .and_then(|summary| summary.session_file)
            {
                return Ok(path);
            }
        }
        Err(DaemonError::InvalidInput(format!(
            "unknown session to adopt: {session_id_or_path:?}"
        )))
    }

    fn thread_file_stem(&self, thread: &ThreadKey) -> String {
        let canonical = serde_json::to_string(&(
            &thread.channel_id,
            &thread.conversation_id,
            &thread.thread_id,
        ))
        .unwrap_or_else(|_| thread.to_string());
        let hash = short_hex_hash(&canonical);
        let slug: String = format!("{}-{}", thread.channel_id, thread.conversation_id)
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                    ch
                } else {
                    '-'
                }
            })
            .take(36)
            .collect();
        let slug = slug.trim_matches('-');
        let slug = if slug.is_empty() { "thread" } else { slug };
        format!("{slug}-{hash}")
    }

    fn jsonl_path_for_thread(&self, thread: &ThreadKey) -> PathBuf {
        if let Some(adopted) = self
            .adopted_locators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(thread)
            .cloned()
        {
            return adopted;
        }
        let binding_path = self.thread_binding_path_for_thread(thread);
        if let Ok(raw) = fs::read_to_string(&binding_path)
            && let Ok(binding) = serde_json::from_str::<PersistedThreadBinding>(&raw)
        {
            return binding.jsonl_path;
        }
        self.sessions_dir
            .join(format!("{}.jsonl", self.thread_file_stem(thread)))
    }

    fn workspace_sidecar_path_for_thread(&self, thread: &ThreadKey) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.workspace.json", self.thread_file_stem(thread)))
    }

    fn thread_binding_path_for_thread(&self, thread: &ThreadKey) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.thread.json", self.thread_file_stem(thread)))
    }

    fn record_thread_binding(&self, thread: &ThreadKey, session_id: &str, jsonl_path: &Path) {
        if is_dream_thread(thread)
            || jsonl_path.file_name().and_then(|n| n.to_str()) == Some(DREAM_SESSION_FILENAME)
        {
            return;
        }
        if !session_id.trim().is_empty() {
            self.session_id_to_thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session_id.to_owned(), thread.clone());
        }
        let binding = PersistedThreadBinding {
            thread: thread.clone(),
            session_id: session_id.to_owned(),
            jsonl_path: jsonl_path.to_path_buf(),
        };
        let path = self.thread_binding_path_for_thread(thread);
        if let Ok(bytes) = serde_json::to_vec_pretty(&binding)
            && let Ok(mut temp) = tempfile::NamedTempFile::new_in(&self.sessions_dir)
            && temp.write_all(&bytes).is_ok()
            && temp.flush().is_ok()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = temp
                    .as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600));
            }
            let _ = temp.persist(path);
        }
    }

    fn lookup_thread_for_session_id(&self, session_id: &str) -> Option<ThreadKey> {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(found) = self
            .session_id_to_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(trimmed)
            .cloned()
        {
            return Some(found);
        }
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find_map(|(thread, entry)| (entry.session.id() == trimmed).then(|| thread.clone()))
    }

    fn update_cached_target(&self, thread: &ThreadKey, target: OutboxTarget) {
        if let Some(entry) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(thread)
        {
            entry.last_target = target;
            entry.last_active_at = Instant::now();
        }
    }

    fn touch_cached_session(&self, thread: &ThreadKey, session_id: &str, jsonl_path: &Path) {
        if let Some(entry) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(thread)
        {
            entry.last_active_at = Instant::now();
        }
        self.record_thread_binding(thread, session_id, jsonl_path);
    }
}

fn build_manager(
    config: Config,
    project_trust: ProjectTrustService,
    settings: SettingsManager,
    budget_service: Arc<pi_plugin_budget::BudgetService>,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
    mcp_oauth_host: Option<Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
) -> MultiSessionManager {
    let mut factory = ProductSessionFactory::new(config, project_trust, settings)
        .with_daemon_native_only(true)
        .with_budget_service(budget_service)
        .with_budget_origin_override("daemon")
        .with_plugin_context(PresentationMode::Print, PluginContextBinding::new());
    if let Some(host) = js_plugin_host {
        factory = factory.with_js_plugin_host(host);
    }
    if let Some(oauth) = mcp_oauth_host {
        factory = factory.with_mcp_oauth_host(oauth);
    }
    MultiSessionManager::new(factory)
}

fn load_persisted_session_index(sessions_dir: &Path) -> HashMap<String, ThreadKey> {
    let mut index = HashMap::new();
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return index;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.ends_with(".thread.json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(entry.path())
            && let Ok(binding) = serde_json::from_str::<PersistedThreadBinding>(&raw)
            && !binding.session_id.trim().is_empty()
            && !is_dream_thread(&binding.thread)
            && binding.jsonl_path.file_name().and_then(|n| n.to_str())
                != Some(DREAM_SESSION_FILENAME)
        {
            index.insert(binding.session_id, binding.thread);
        }
    }
    index
}

fn permission_config_from_settings(perms: &pi_settings::PermissionsSettings) -> PermissionConfig {
    let mode = perms
        .default_mode
        .as_deref()
        .and_then(|raw| raw.parse::<OwnerPermissionMode>().ok())
        .unwrap_or_default();
    PermissionConfig::new(
        mode,
        PermissionRuleSet {
            deny: perms.deny.clone(),
            ask: perms.ask.clone(),
            allow: perms.allow.clone(),
        },
    )
}

fn build_rule_persister(
    settings: SettingsManager,
    shared_config: Arc<std::sync::RwLock<PermissionConfig>>,
) -> RulePersister {
    Arc::new(move |rule: &str| {
        settings
            .add_global_allow_permission_rule(rule)
            .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;
        shared_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rules
            .add_allow_rule(rule);
        Ok(())
    })
}
