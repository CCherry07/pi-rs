use std::fs::{self, OpenOptions};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pi_coding::{
    CodingDaemonSessionRunner, CodingHostContext, WorkspaceSpec, attach_coding_environment,
};
use pi_core::Environment;
use pi_daemon::{
    DaemonEngine, DaemonEngineOptions, DaemonError, DaemonIpcClient, DaemonSessionHost,
    DaemonStore, EXIT_FATAL_STORAGE, GlobalTimerTicker, LOCAL_WEBHOOK_CHANNEL_ID,
    LocalWebhookChannelPlugin, LocalWebhookOptions, OncallGroupSpec, PairingService,
    PrivateDaemonDir, SupervisorOptions, WorkerExit, exit_code_for_daemon_error,
    run_supervisor_with_options,
};
use pi_plugin::channel::{ChannelPluginDriver, ChannelPluginFactory, ThreadKey};
use pi_plugin::{AbortHandle, PrepareContext, PrepareError};
use pi_plugin_manager::loader::{NativePluginLoader, NativePluginLoaderOptions};
use pi_settings::SettingsManager;
use serde_json::json;

use crate::cli::{
    Cli, DaemonCommand, DaemonWorktreeCommand, evaluate_noninteractive_project_trust,
    resolve_app_config,
};

const STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn run_daemon(cli: &Cli, command: &DaemonCommand) -> Result<i32, String> {
    match command {
        DaemonCommand::Start {
            webhook_addr,
            webhook_secret,
            idle_ttl_ms,
            json,
        } => {
            run_start(
                cli,
                *webhook_addr,
                webhook_secret.as_deref(),
                *idle_ttl_ms,
                *json,
            )
            .await
        }
        DaemonCommand::Run {
            no_supervisor,
            webhook_addr,
            webhook_secret,
            idle_ttl_ms,
        } => {
            run_foreground(
                cli,
                *no_supervisor,
                *webhook_addr,
                webhook_secret.as_deref(),
                *idle_ttl_ms,
            )
            .await
        }
        DaemonCommand::Status { json } => run_status(cli, *json).await,
        DaemonCommand::Stop { json } => run_stop(cli, *json).await,
        DaemonCommand::Reload { json } => run_reload(cli, *json).await,
        DaemonCommand::Pair {
            channel_id,
            list,
            oncall_group,
            workspace,
            json,
        } => {
            run_pair(
                cli,
                channel_id.as_deref(),
                *list,
                oncall_group.as_deref(),
                workspace.as_deref(),
                *json,
            )
            .await
        }
        DaemonCommand::Handoff {
            session,
            to,
            target_thread,
            json,
        } => {
            let raw_thread = to.as_deref().or(target_thread.as_deref()).ok_or_else(|| {
                "target thread is required: pass `--to <channel>:<conversation>[:<thread>]`"
                    .to_owned()
            })?;
            run_handoff(cli, session, raw_thread, *json).await
        }
        DaemonCommand::Worktree { command, json } => {
            run_worktree(cli, command.as_ref(), *json).await
        }
    }
}

pub(crate) async fn run_approve(
    cli: &Cli,
    approval_id: &str,
    json_output: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let (resolution, wake_receipt_id) = client
        .approve(approval_id, Some("cli:owner".to_owned()))
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        let payload = json!({
            "approval": resolution.approval,
            "grant": resolution.grant,
            "wakeReceiptId": wake_receipt_id,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Approved {} for tool `{}` on session {} (one-time grant minted; session woken).",
            resolution.approval.approval_id,
            resolution.approval.tool_name,
            resolution.approval.session_id
        );
    }
    Ok(0)
}

pub(crate) async fn run_reject(
    cli: &Cli,
    approval_id: &str,
    reason: Option<&str>,
    json_output: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let (resolution, wake_receipt_id) = client
        .reject(
            approval_id,
            reason.map(str::to_owned),
            Some("cli:owner".to_owned()),
        )
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        let payload = json!({
            "approval": resolution.approval,
            "wakeReceiptId": wake_receipt_id,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Rejected {} for tool `{}` on session {} (session woken).",
            resolution.approval.approval_id,
            resolution.approval.tool_name,
            resolution.approval.session_id
        );
    }
    Ok(0)
}

fn resolve_agent_dir_only(cli: &Cli) -> Result<PathBuf, String> {
    cli.agent_dir
        .clone()
        .or_else(pi_coding::default_agent_dir)
        .ok_or_else(|| "cannot determine agent directory; pass --agent-dir".to_owned())
}

fn format_ipc_error(agent_dir: &Path, err: DaemonError) -> String {
    let sock_path = agent_dir.join("daemon").join("daemon.sock");
    match err {
        DaemonError::Io(io_err)
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            format!(
                "daemon is not running (socket {} unavailable: {io_err}); start it with `pi daemon start`",
                sock_path.display()
            )
        }
        other => other.to_string(),
    }
}

pub(crate) fn parse_thread_key(raw: &str) -> Result<ThreadKey, String> {
    let trimmed = raw.trim();
    let mut parts = trimmed.splitn(3, ':');
    let channel_id = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("invalid thread {raw:?}; expected `<channel>:<conversation>[:<thread>]`")
        })?;
    let conversation_id = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("invalid thread {raw:?}; expected `<channel>:<conversation>[:<thread>]`")
        })?;
    let thread_id = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(ThreadKey {
        channel_id: channel_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        thread_id,
    })
}

fn validate_or_create_private_dir_0700(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("{label} {} must not be a symlink", path.display()));
            }
            if !meta.is_dir() {
                return Err(format!("{label} {} is not a directory", path.display()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o777;
                if (mode & 0o022) != 0 {
                    return Err(format!(
                        "{label} {} has group/world-writable permissions ({mode:04o})",
                        path.display()
                    ));
                }
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder
                    .create(path)
                    .map_err(|e| format!("failed creating {}: {e}", path.display()))?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("failed setting 0700 on {}: {e}", path.display()))?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(path)
                    .map_err(|e| format!("failed creating {}: {e}", path.display()))?;
            }
            Ok(())
        }
        Err(err) => Err(format!("failed inspecting {}: {err}", path.display())),
    }
}

fn open_daemon_log_file(agent_dir: &Path) -> Result<(PathBuf, fs::File), String> {
    validate_or_create_private_dir_0700(agent_dir, "agent directory")?;
    let logs_dir = agent_dir.join("logs");
    validate_or_create_private_dir_0700(&logs_dir, "daemon logs directory")?;
    let log_path = logs_dir.join("daemon.log");
    if let Ok(meta) = fs::symlink_metadata(&log_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "daemon log file {} must not be a symlink",
            log_path.display()
        ));
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&log_path)
        .map_err(|err| format!("failed opening daemon log {}: {err}", log_path.display()))?;
    Ok((log_path, file))
}

fn resolve_spawn_executable() -> Result<(PathBuf, Vec<String>), String> {
    if let Ok(explicit_bin) = std::env::var("PI_RS_NATIVE_BIN") {
        let trimmed = explicit_bin.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                return Ok((path, Vec::new()));
            }
        }
    }

    let current_exe =
        std::env::current_exe().map_err(|err| format!("cannot locate pi executable: {err}"))?;
    let exe_stem = current_exe
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if (exe_stem == "node" || exe_stem == "tsx")
        && let Ok(script) = std::env::var("PI_CLI_SCRIPT_ENTRYPOINT")
        && !script.trim().is_empty()
    {
        return Ok((current_exe, vec![script]));
    }
    Ok((current_exe, Vec::new()))
}

async fn run_start(
    cli: &Cli,
    webhook_addr: Option<SocketAddr>,
    webhook_secret: Option<&str>,
    idle_ttl_ms: Option<u64>,
    json_output: bool,
) -> Result<i32, String> {
    let config = resolve_app_config(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&config.agent_dir);

    if let Ok(existing) = client.status().await {
        return Err(format!(
            "daemon is already running (pid {}, socket {})",
            existing.pid,
            existing.socket_path.display()
        ));
    }

    let (log_path, log_file) = open_daemon_log_file(&config.agent_dir)?;
    let log_file_err = log_file
        .try_clone()
        .map_err(|err| format!("failed cloning daemon log file handle: {err}"))?;

    let (exe, prefix_args) = resolve_spawn_executable()?;
    let mut cmd = Command::new(&exe);
    cmd.args(prefix_args);
    cmd.arg("--cwd")
        .arg(&config.cwd)
        .arg("--agent-dir")
        .arg(&config.agent_dir);
    if config.offline {
        cmd.arg("--offline");
    }
    if cli.no_extensions {
        cmd.arg("--no-extensions");
    }
    if cli.no_mcp {
        cmd.arg("--no-mcp");
    }
    if cli.no_skills {
        cmd.arg("--no-skills");
    }
    if cli.no_prompt_templates {
        cmd.arg("--no-prompt-templates");
    }
    if cli.approve {
        cmd.arg("--approve");
    } else if cli.no_approve {
        cmd.arg("--no-approve");
    }
    if let Some(ref model) = cli.model {
        cmd.arg("--model").arg(model);
    }
    if let Some(ref provider) = cli.provider {
        cmd.arg("--provider").arg(provider);
    }
    if let Some(ref workspace) = cli.workspace {
        cmd.arg("--workspace").arg(workspace);
    }
    for plugin_path in &cli.native_plugins {
        cmd.arg("--plugin").arg(plugin_path);
    }

    cmd.args(["daemon", "run"]);
    if let Some(addr) = webhook_addr {
        cmd.arg("--webhook-addr").arg(addr.to_string());
    }
    if let Some(ms) = idle_ttl_ms {
        cmd.arg("--idle-ttl-ms").arg(ms.to_string());
    }
    if let Some(secret) = webhook_secret {
        cmd.env("PI_DAEMON_WEBHOOK_SECRET", secret);
    }
    if let Some(ref key) = cli.api_key {
        cmd.env("OPENAI_API_KEY", key);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_file_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|err| {
        format!(
            "failed spawning background daemon ({}): {err}",
            exe.display()
        )
    })?;

    let expect_webhook = webhook_secret.is_some_and(|s| !s.trim().is_empty());
    let deadline = Instant::now() + STARTUP_WAIT_TIMEOUT;

    loop {
        if let Ok(status) = client.status().await
            && (!expect_webhook || status.webhook_listen_addr.is_some())
        {
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&status).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Daemon started (pid {}, socket {}, channels: [{}])",
                    status.pid,
                    status.socket_path.display(),
                    status.active_channels.join(", ")
                );
            }
            return Ok(0);
        }

        if let Some(exit_status) = child
            .try_wait()
            .map_err(|err| format!("failed checking background daemon status: {err}"))?
        {
            let log_tail = fs::read_to_string(&log_path)
                .unwrap_or_default()
                .lines()
                .rev()
                .take(15)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            if exit_status.code() == Some(EXIT_FATAL_STORAGE) {
                eprintln!(
                    "pi: daemon halted on fatal storage error ({}):\n{}",
                    log_path.display(),
                    log_tail
                );
                return Ok(EXIT_FATAL_STORAGE);
            }
            return Err(format!(
                "background daemon exited prematurely with {exit_status} (log {}):\n{log_tail}",
                log_path.display()
            ));
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err(format!(
                "timed out waiting for daemon.sock readiness (check {})",
                log_path.display()
            ));
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[derive(Clone)]
struct ChannelDiscoveryConfig {
    cwd: PathBuf,
    agent_dir: PathBuf,
    project_trusted: bool,
    explicit_native_plugins: Vec<PathBuf>,
    webhook_addr: Option<SocketAddr>,
    webhook_secret: Option<String>,
    latest_webhook: Arc<Mutex<Option<Arc<LocalWebhookChannelPlugin>>>>,
}

impl ChannelDiscoveryConfig {
    fn build_factories(&self) -> Result<Vec<ChannelPluginFactory>, String> {
        let mut loader_opts = NativePluginLoaderOptions::new(&self.cwd, &self.agent_dir);
        loader_opts.project_trusted = self.project_trusted;
        loader_opts
            .explicit_paths
            .clone_from(&self.explicit_native_plugins);

        let loaded = NativePluginLoader::new(loader_opts)
            .discover()
            .map_err(|err| err.to_string())?;

        let mut factories: Vec<ChannelPluginFactory> = loaded
            .channel_factories()
            .iter()
            .map(|native_factory| {
                let native_factory = native_factory.clone();
                ChannelPluginFactory::new(move |ctx: &PrepareContext| {
                    native_factory
                        .create(ctx)
                        .map_err(|err| PrepareError::initialization(err.to_string()))
                })
            })
            .collect();

        if let Some(ref secret) = self.webhook_secret
            && !secret.trim().is_empty()
        {
            let mut opts = LocalWebhookOptions::loopback(secret.trim());
            if let Some(addr) = self.webhook_addr {
                opts = opts.with_bind_addr(addr);
            }
            let webhook =
                Arc::new(LocalWebhookChannelPlugin::new(opts).map_err(|e| e.to_string())?);
            *self
                .latest_webhook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&webhook));
            factories.push(ChannelPluginFactory::pinned(webhook));
        } else {
            *self
                .latest_webhook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }

        Ok(factories)
    }
}

async fn run_foreground(
    cli: &Cli,
    no_supervisor: bool,
    webhook_addr: Option<SocketAddr>,
    webhook_secret: Option<&str>,
    idle_ttl_ms: Option<u64>,
) -> Result<i32, String> {
    let config = resolve_app_config(cli)?;
    let webhook_secret_owned = webhook_secret
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let (supervisor_abort, supervisor_signal) = AbortHandle::new();
    let active_engine_stop: Arc<Mutex<Option<AbortHandle>>> = Arc::new(Mutex::new(None));

    // Forward OS SIGINT / SIGTERM into graceful engine & supervisor cancellation.
    {
        let sup_abort = supervisor_abort.clone();
        let eng_stop = Arc::clone(&active_engine_stop);
        tokio::spawn(async move {
            wait_for_termination_signal().await;
            sup_abort.abort();
            if let Some(handle) = eng_stop
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                handle.abort();
            }
        });
    }

    let run_one_attempt = {
        let config = config.clone();
        let eng_stop = Arc::clone(&active_engine_stop);
        let sup_sig = supervisor_signal.clone();
        move |_attempt: usize| {
            let config = config.clone();
            let webhook_secret_owned = webhook_secret_owned.clone();
            let eng_stop = Arc::clone(&eng_stop);
            let sup_sig = sup_sig.clone();
            async move {
                WorkerExit::from_result(
                    run_single_daemon_worker(
                        config,
                        webhook_addr,
                        webhook_secret_owned,
                        idle_ttl_ms,
                        eng_stop,
                        sup_sig,
                    )
                    .await,
                )
            }
        }
    };

    let result = if no_supervisor {
        match run_one_attempt(1).await {
            WorkerExit::CleanShutdown => Ok(()),
            WorkerExit::FatalStorage { reason } => Err(DaemonError::FatalStorage(reason)),
            WorkerExit::AlreadyRunning { lock_path } => {
                Err(DaemonError::AlreadyRunning { lock_path })
            }
            WorkerExit::InsecurePath { reason } => Err(DaemonError::InsecurePath(reason)),
            WorkerExit::TransientFailure { reason, .. } => {
                Err(DaemonError::TransientStorage(reason))
            }
        }
    } else {
        run_supervisor_with_options(
            SupervisorOptions::default(),
            supervisor_signal,
            run_one_attempt,
        )
        .await
    };

    match result {
        Ok(()) => Ok(0),
        Err(err) => {
            let code = exit_code_for_daemon_error(&err);
            eprintln!("pi: {err}");
            Ok(code)
        }
    }
}

async fn run_single_daemon_worker(
    config: pi_coding::Config,
    webhook_addr: Option<SocketAddr>,
    webhook_secret: Option<String>,
    idle_ttl_ms: Option<u64>,
    active_engine_stop: Arc<Mutex<Option<AbortHandle>>>,
    supervisor_signal: pi_plugin::AbortSignal,
) -> Result<(), DaemonError> {
    let daemon_dir = PrivateDaemonDir::open(&config.agent_dir)?;
    let store = DaemonStore::open(&daemon_dir)?;

    let settings = SettingsManager::new(&config.agent_dir);
    let (_trust_service, project_trusted) = evaluate_noninteractive_project_trust(
        &config.agent_dir,
        &config.cwd,
        config.trust_override,
        &settings,
    )
    .map_err(DaemonError::InvalidInput)?;

    let env = attach_coding_environment(
        Environment::builder(),
        WorkspaceSpec::from_cwd(&config.cwd).snapshot(),
        Some(CodingHostContext::new(&config.agent_dir, project_trusted)),
    )
    .build();
    let prepare_context = PrepareContext::new(env);

    let latest_webhook: Arc<Mutex<Option<Arc<LocalWebhookChannelPlugin>>>> =
        Arc::new(Mutex::new(None));
    let discovery = ChannelDiscoveryConfig {
        cwd: config.cwd.clone(),
        agent_dir: config.agent_dir.clone(),
        project_trusted,
        explicit_native_plugins: config.native_plugins.clone(),
        webhook_addr,
        webhook_secret: webhook_secret.clone(),
        latest_webhook: Arc::clone(&latest_webhook),
    };

    if webhook_secret.is_some() {
        let pairing = PairingService::new(store.clone());
        if pairing
            .owner_for_channel(LOCAL_WEBHOOK_CHANNEL_ID)?
            .is_none()
        {
            let update_default = pairing.default_owner_route()?.is_none();
            pairing.bind_owner(
                LOCAL_WEBHOOK_CHANNEL_ID,
                "local-owner",
                &ThreadKey::new(LOCAL_WEBHOOK_CHANNEL_ID, "default"),
                update_default,
                chrono::Utc::now().timestamp_millis(),
            )?;
        }
    }

    let initial_factories = discovery
        .build_factories()
        .map_err(DaemonError::InvalidInput)?;
    let channel_driver = Arc::new(
        ChannelPluginDriver::prepare(&prepare_context, initial_factories)
            .map_err(|err| DaemonError::InvalidInput(err.to_string()))?,
    );

    let mut runner = CodingDaemonSessionRunner::new(config, store.clone())?
        .with_channel_driver(Arc::clone(&channel_driver));
    let mut engine_options = DaemonEngineOptions {
        prepare_context,
        channel_reload_fn: Some(Arc::new({
            let discovery = discovery.clone();
            move |_ctx| discovery.build_factories()
        })),
        webhook_addr_probe: Some(Arc::new({
            let latest_webhook = Arc::clone(&latest_webhook);
            move || {
                latest_webhook
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(|plugin| plugin.local_addr())
            }
        })),
        ..DaemonEngineOptions::default()
    };

    if let Some(ms) = idle_ttl_ms {
        let ttl = Duration::from_millis(ms);
        runner = runner.with_idle_ttl(ttl);
        engine_options.idle_check_interval =
            (ttl / 2).clamp(Duration::from_millis(15), Duration::from_secs(5));
    }

    let ticker = GlobalTimerTicker::new(Arc::new(runner.timer_source()), runner.inbox().clone());
    runner = runner.with_timer_ticker(ticker.clone());

    let host: Arc<dyn DaemonSessionHost> = Arc::new(runner);
    let bound = DaemonEngine::bind_with_dir(
        daemon_dir,
        store,
        channel_driver,
        host,
        Some(ticker),
        engine_options,
    )?;

    let stop_handle = bound.stop_handle();
    *active_engine_stop
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop_handle.clone());
    if supervisor_signal.is_aborted() {
        stop_handle.abort();
    }

    let res = bound.run().await;
    *active_engine_stop
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    res
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match sigterm.as_mut() {
                    Some(stream) => {
                        let _ = stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run_status(cli: &Cli, json_output: bool) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let status = client
        .status()
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&status).map_err(|e| e.to_string())?
        );
    } else {
        println!("Daemon running (pid {})", status.pid);
        println!("  Socket:              {}", status.socket_path.display());
        println!("  Uptime:              {}s", status.uptime_ms / 1_000);
        println!(
            "  Channels (gen {}):    [{}]",
            status.channel_generation,
            status.active_channels.join(", ")
        );
        if let Some(addr) = status.webhook_listen_addr {
            println!("  Webhook listener:    http://{addr}");
        }
        println!(
            "  Inbox:               {} pending, {} running, {} completed",
            status.inbox.pending, status.inbox.claimed, status.inbox.completed
        );
        println!("  Pending approvals:   {}", status.pending_approvals);
        println!(
            "  In-memory sessions:  {}",
            status.active_in_memory_sessions
        );
        println!(
            "  Outbox:              {} pending, {} quiet-held, {} delivered, {} local-retained, {} dead-letter",
            status.outbox.pending,
            status.outbox.held_for_quiet_hours,
            status.outbox.delivered,
            status.outbox.local_retained,
            status.outbox.dead_letter
        );
    }
    Ok(0)
}

async fn run_stop(cli: &Cli, json_output: bool) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let sock_path = client.socket_path().to_path_buf();
    client
        .stop()
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    let deadline = Instant::now() + STOP_WAIT_TIMEOUT;
    while sock_path.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "stopped": true,
                "socketPath": sock_path,
            }))
            .map_err(|e| e.to_string())?
        );
    } else {
        println!("Daemon stopped ({}).", sock_path.display());
    }
    Ok(0)
}

async fn run_reload(cli: &Cli, json_output: bool) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let report = client
        .reload()
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Reloaded channels -> generation {} ([{}])",
            report.channel_generation,
            report.active_channels.join(", ")
        );
        for diag in &report.diagnostics {
            println!("  warning: {diag}");
        }
    }
    Ok(0)
}

async fn run_pair(
    cli: &Cli,
    channel_id: Option<&str>,
    list: bool,
    oncall_group: Option<&str>,
    workspace: Option<&str>,
    json_output: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);

    let oncall_spec = match oncall_group {
        Some(conv_id) => {
            let ch = channel_id.ok_or_else(|| {
                "channel_id is required when allowlisting an --oncall-group".to_owned()
            })?;
            let ws = workspace.ok_or_else(|| {
                "--workspace is required when allowlisting an --oncall-group".to_owned()
            })?;
            Some(OncallGroupSpec {
                channel_id: ch.to_owned(),
                conversation_id: conv_id.to_owned(),
                workspace: ws.to_owned(),
            })
        }
        None => None,
    };

    let effective_list = list || (channel_id.is_none() && oncall_spec.is_none());
    let report = client
        .pair(channel_id.map(str::to_owned), effective_list, oncall_spec)
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else if let Some(ref code) = report.issued_code {
        let ch = report.channel_id.as_deref().unwrap_or("unknown");
        println!(
            "Pairing code for `{ch}`: {code} (valid for 10 minutes; send `{code}` from your owner account)."
        );
    } else {
        println!("Owner pairings ({}):", report.owner_pairings.len());
        for entry in &report.owner_pairings {
            println!(
                "  - {}: owner `{}` (thread `{}`)",
                entry.channel_id, entry.owner_user_id, entry.paired_thread
            );
        }
        println!(
            "Allowlisted Oncall groups ({}):",
            report.oncall_groups.len()
        );
        for group in &report.oncall_groups {
            println!(
                "  - {}:{}: workspace `{}`",
                group.channel_id, group.conversation_id, group.workspace
            );
        }
    }
    Ok(0)
}

async fn run_handoff(
    cli: &Cli,
    session_id_or_path: &str,
    raw_thread: &str,
    json_output: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let thread = parse_thread_key(raw_thread)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let report = client
        .handoff(session_id_or_path, thread)
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Adopted session {} ({}) onto thread `{}`.",
            report.session_id,
            report.session_jsonl_path.display(),
            report.thread
        );
    }
    Ok(0)
}

async fn run_worktree(
    cli: &Cli,
    subcommand: Option<&DaemonWorktreeCommand>,
    top_json: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);

    match subcommand {
        None => {
            let worktrees = client
                .worktree_list()
                .await
                .map_err(|err| format_ipc_error(&agent_dir, err))?;
            print_worktrees("Active managed worktrees", &worktrees, top_json)?;
        }
        Some(DaemonWorktreeCommand::List { json }) => {
            let worktrees = client
                .worktree_list()
                .await
                .map_err(|err| format_ipc_error(&agent_dir, err))?;
            print_worktrees("Active managed worktrees", &worktrees, *json || top_json)?;
        }
        Some(DaemonWorktreeCommand::Prune {
            max_idle_hours,
            max_idle_ms,
            json,
        }) => {
            let cutoff_ms = max_idle_ms.unwrap_or_else(|| {
                i64::try_from(max_idle_hours.saturating_mul(3_600_000)).unwrap_or(i64::MAX)
            });
            let pruned = client
                .worktree_prune(cutoff_ms)
                .await
                .map_err(|err| format_ipc_error(&agent_dir, err))?;
            print_worktrees("Pruned clean idle worktrees", &pruned, *json || top_json)?;
        }
    }
    Ok(0)
}

fn print_worktrees(
    heading: &str,
    worktrees: &[pi_daemon::DaemonWorktreeInfo],
    json_output: bool,
) -> Result<(), String> {
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(worktrees).map_err(|e| e.to_string())?
        );
    } else if worktrees.is_empty() {
        println!("{heading}: none.");
    } else {
        println!("{heading} ({}):", worktrees.len());
        for wt in worktrees {
            println!(
                "  - [{}] {} ({} @ {})",
                wt.workspace_name,
                wt.branch,
                wt.worktree_path.display(),
                wt.session_id
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, CliCommand, split_extension_flags};

    #[test]
    fn parse_thread_key_accepts_dm_and_threaded_conversations_and_rejects_malformed() {
        assert_eq!(
            parse_thread_key("feishu:oc_123").unwrap(),
            ThreadKey::new("feishu", "oc_123")
        );
        assert_eq!(
            parse_thread_key("feishu:oc_123:om_root_456").unwrap(),
            ThreadKey::thread("feishu", "oc_123", "om_root_456")
        );
        assert!(parse_thread_key("feishu").is_err());
        assert!(parse_thread_key(":oc_123").is_err());
        assert!(parse_thread_key("feishu:").is_err());
    }

    #[test]
    fn daemon_approve_and_reject_subcommands_parse_cleanly_alongside_global_flags() {
        let (args, ext) = split_extension_flags(vec![
            "--agent-dir".to_owned(),
            "/tmp/pi-agent".to_owned(),
            "daemon".to_owned(),
            "status".to_owned(),
            "--json".to_owned(),
        ]);
        assert!(ext.is_empty());
        let parsed = Cli::try_parse_pi_from(args).expect("parse daemon status --json");
        assert!(matches!(
            parsed.command,
            Some(CliCommand::Daemon {
                command: DaemonCommand::Status { json: true }
            })
        ));

        let (approve_args, approve_ext) = split_extension_flags(vec![
            "approve".to_owned(),
            "appr-99".to_owned(),
            "--json".to_owned(),
        ]);
        assert!(approve_ext.is_empty());
        let parsed_approve =
            Cli::try_parse_pi_from(approve_args).expect("parse approve subcommand");
        assert!(matches!(
            parsed_approve.command,
            Some(CliCommand::Approve {
                ref approval_id,
                json: true
            }) if approval_id == "appr-99"
        ));

        let parsed_flag_prompt =
            Cli::try_parse_pi_from(vec!["--approve".to_owned(), "explain this repo".to_owned()])
                .expect("parse --approve trust flag with prompt");
        assert!(parsed_flag_prompt.approve);
        assert!(parsed_flag_prompt.command.is_none());
    }
}
