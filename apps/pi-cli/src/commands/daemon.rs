use std::fs;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use pi_coding::{CodingHostContext, WorkspaceSpec, attach_coding_environment};
use pi_core::Environment;
use pi_daemon::{
    DaemonEngine, DaemonEngineOptions, DaemonError, DaemonIpcClient, DaemonSessionHost,
    DaemonSessionRunner, DaemonStore, DreamOutcomeStatus, DreamingConfig, EXIT_FATAL_STORAGE,
    EXIT_INVALID_INPUT, GlobalTimerTicker, LOCAL_WEBHOOK_CHANNEL_ID, LocalWebhookChannelPlugin,
    LocalWebhookOptions, OwnerPermissionMode, PairingService, PermissionConfig, PermissionRuleSet,
    PrivateDaemonDir, SupervisorOptions, WorkerExit, exit_code_for_daemon_error,
    run_supervisor_with_options,
};
use pi_plugin::channel::{ChannelPlugin, ChannelPluginDriver, ChannelPluginFactory, ThreadKey};
use pi_plugin::{AbortHandle, PrepareContext, PrepareError};
use pi_plugin_feishu::{FEISHU_CHANNEL_ID, FeishuCardMode, FeishuChannelPlugin, FeishuOptions};
use pi_plugin_manager::loader::{NativePluginLoader, NativePluginLoaderOptions};
use pi_settings::{SettingsContext, SettingsManager};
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
            permission_mode,
            json,
        } => {
            let parsed_mode = parse_optional_permission_mode(permission_mode.as_deref())?;
            run_start(
                cli,
                *webhook_addr,
                webhook_secret.as_deref(),
                *idle_ttl_ms,
                parsed_mode,
                *json,
            )
            .await
        }
        DaemonCommand::Run {
            no_supervisor,
            webhook_addr,
            webhook_secret,
            idle_ttl_ms,
            permission_mode,
        } => {
            let parsed_mode = parse_optional_permission_mode(permission_mode.as_deref())?;
            run_foreground(
                cli,
                *no_supervisor,
                *webhook_addr,
                webhook_secret.as_deref(),
                *idle_ttl_ms,
                parsed_mode,
            )
            .await
        }
        DaemonCommand::Status { json } => run_status(cli, *json).await,
        DaemonCommand::Stop { json } => run_stop(cli, *json).await,
        DaemonCommand::Reload { json } => run_reload(cli, *json).await,
        DaemonCommand::Pair {
            channel_id,
            list,
            json,
        } => run_pair(cli, channel_id.as_deref(), *list, *json).await,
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
        DaemonCommand::Dream { force, json } => run_dream(cli, *force, *json).await,
    }
}

pub(crate) async fn run_approve(
    cli: &Cli,
    approval_id: &str,
    session_wide: bool,
    json_output: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let (resolution, wake_receipt_id) = client
        .approve_with_scope(approval_id, Some("cli:owner".to_owned()), session_wide)
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        let payload = json!({
            "approval": resolution.approval,
            "grant": resolution.grant,
            "wakeReceiptId": wake_receipt_id,
            "sessionWide": session_wide,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
    } else if session_wide {
        if let Some(rule) = resolution
            .approval
            .resolution_note
            .as_deref()
            .and_then(|note| note.strip_prefix("remembered rule: "))
        {
            println!(
                "Approved {} for tool `{}` on session {} (remembered `{rule}` in settings.json; session woken).",
                resolution.approval.approval_id,
                resolution.approval.tool_name,
                resolution.approval.session_id
            );
        } else {
            println!(
                "Approved {} for tool `{}` on session {} (session-wide tool grant minted; session woken).",
                resolution.approval.approval_id,
                resolution.approval.tool_name,
                resolution.approval.session_id
            );
        }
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
    silent: bool,
    json_output: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let (resolution, wake_receipt_id) = client
        .reject_with_wake(
            approval_id,
            reason.map(str::to_owned),
            Some("cli:owner".to_owned()),
            !silent,
        )
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        let payload = json!({
            "approval": resolution.approval,
            "wakeReceiptId": wake_receipt_id,
            "silent": silent,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
    } else if silent {
        println!(
            "Dismissed {} for tool `{}` on session {} silently (session not woken).",
            resolution.approval.approval_id,
            resolution.approval.tool_name,
            resolution.approval.session_id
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
    permission_mode: Option<OwnerPermissionMode>,
    json_output: bool,
) -> Result<i32, String> {
    let config = resolve_app_config(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&config.agent_dir);

    // Validate `<agent_dir>` (`/` / `$HOME` / `..` / ancestor symlinks / `0700` permissions),
    // verify `daemon.lock` is unheld, and open/harden `<agent_dir>/daemon/daemon.log` (`0600`)
    // before probing sockets, creating files, or spawning any subprocess.
    let dir = match PrivateDaemonDir::open(&config.agent_dir) {
        Ok(dir) => dir,
        Err(DaemonError::AlreadyRunning { lock_path }) => {
            if let Ok(existing) = client.status().await {
                return Err(format!(
                    "daemon is already running (pid {}, socket {})",
                    existing.pid,
                    existing.socket_path.display()
                ));
            }
            return Err(format!(
                "daemon is already running (lock held at {})",
                lock_path.display()
            ));
        }
        Err(other) => return Err(other.to_string()),
    };
    let log_path = dir.log_path();
    let log_file = dir
        .open_private_append_file(&log_path)
        .map_err(|err| err.to_string())?;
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
    if let Some(mode) = permission_mode {
        cmd.arg("--permission-mode").arg(mode.as_str());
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

    // Release `daemon.lock` immediately before spawning the child supervisor while keeping
    // the hardened `0600` `daemon.log` append file descriptors open for child stdout/stderr.
    drop(dir);

    let mut child = cmd.spawn().map_err(|err| {
        format!(
            "failed spawning background daemon ({}): {err}",
            exe.display()
        )
    })?;

    let expect_webhook = webhook_secret.is_some_and(|s| !s.trim().is_empty());
    let deadline = Instant::now() + STARTUP_WAIT_TIMEOUT;

    loop {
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
            if exit_status.code() == Some(EXIT_INVALID_INPUT) {
                eprintln!(
                    "pi: daemon halted on invalid configuration ({}):\n{}",
                    log_path.display(),
                    log_tail
                );
                return Ok(EXIT_INVALID_INPUT);
            }
            return Err(format!(
                "background daemon exited prematurely with {exit_status} (log {}):\n{log_tail}",
                log_path.display()
            ));
        }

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

        if Instant::now() >= deadline {
            let _ = child.kill();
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
            if log_tail.trim().is_empty() {
                return Err(format!(
                    "timed out waiting for daemon.sock readiness (check {})",
                    log_path.display()
                ));
            }
            return Err(format!(
                "timed out waiting for daemon.sock readiness (log {}):\n{log_tail}",
                log_path.display()
            ));
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const CHANNELS_CONFIG_FILE_NAME: &str = "channels.json";
const MAX_CHANNELS_CONFIG_BYTES: u64 = 1024 * 1024;

fn default_feishu_attachment_dir(agent_dir: &Path) -> PathBuf {
    agent_dir
        .join("daemon")
        .join("attachments")
        .join(FEISHU_CHANNEL_ID)
}

fn redact_secret(message: &str, secret: Option<&str>) -> String {
    match secret.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sec) => message.replace(sec, "<redacted>"),
        None => message.to_owned(),
    }
}

fn parse_feishu_card_mode_env(raw: &str) -> Result<FeishuCardMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(FeishuCardMode::Auto),
        "cardkit" => Ok(FeishuCardMode::CardKit),
        "patch" => Ok(FeishuCardMode::Patch),
        other => Err(format!(
            "invalid FEISHU_CARD_MODE `{other}`: expected `auto`, `cardkit`, or `patch`"
        )),
    }
}

fn open_private_channels_file(path: &Path) -> Result<fs::File, String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    opts.open(path)
        .map_err(|err| format!("failed opening {}: {err}", path.display()))
}

fn validate_feishu_options_with_env<F>(options: &FeishuOptions, get_env: &F) -> Result<(), String>
where
    F: Fn(&str) -> Option<String>,
{
    if options.channel_id.trim().is_empty() {
        return Err("Feishu channelId must not be empty".to_owned());
    }
    if options.app_id.trim().is_empty() {
        return Err("Feishu appId must not be empty".to_owned());
    }
    options.resolve_base_url().map_err(|err| err.to_string())?;
    if let Some(raw_var) = options.app_secret_env.as_deref() {
        let var_name = raw_var.trim();
        if var_name.is_empty() {
            return Err("Feishu appSecretEnv must not be empty".to_owned());
        }
        let value = get_env(var_name)
            .ok_or_else(|| format!("Feishu appSecretEnv `{var_name}` is not set"))?;
        if value.trim().is_empty() {
            return Err(format!("Feishu appSecretEnv `{var_name}` is empty"));
        }
    } else if let Some(raw_secret) = options.app_secret.as_deref() {
        if raw_secret.trim().is_empty() {
            return Err("Feishu appSecret must not be empty".to_owned());
        }
    } else {
        return Err("Feishu requires either appSecretEnv or appSecret".to_owned());
    }
    Ok(())
}

fn parse_optional_permission_mode(
    raw: Option<&str>,
) -> Result<Option<OwnerPermissionMode>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(value) => value.parse::<OwnerPermissionMode>().map(Some),
        None => Ok(None),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct DaemonSectionConfig {
    permission_mode: Option<OwnerPermissionMode>,
    dreaming: DreamingConfig,
}

fn validate_dreaming_config(cfg: &DreamingConfig) -> Result<(), String> {
    if cfg.interval_ms < 0 {
        return Err("`dreaming.intervalMs` must be >= 0".to_owned());
    }
    if cfg.min_idle_ms < 0 {
        return Err("`dreaming.minIdleMs` must be >= 0".to_owned());
    }
    if cfg.stale_checkpoint_ttl_ms < 0 {
        return Err("`dreaming.staleCheckpointTtlMs` must be >= 0".to_owned());
    }
    if cfg.max_transcript_excerpt_bytes == 0 {
        return Err("`dreaming.maxTranscriptExcerptBytes` must be > 0".to_owned());
    }
    Ok(())
}

#[derive(Debug, Default)]
struct LoadedChannelsConfig {
    feishu: Option<FeishuOptions>,
    daemon_permission_mode: Option<OwnerPermissionMode>,
    dreaming: DreamingConfig,
}

fn load_channels_config(agent_dir: &Path) -> Result<LoadedChannelsConfig, String> {
    load_channels_config_with_env(agent_dir, |key| std::env::var(key).ok())
}

#[cfg(test)]
fn load_feishu_channel_options_with_env<F>(
    agent_dir: &Path,
    get_env: F,
) -> Result<Option<FeishuOptions>, String>
where
    F: Fn(&str) -> Option<String>,
{
    load_channels_config_with_env(agent_dir, get_env).map(|cfg| cfg.feishu)
}

fn load_channels_config_with_env<F>(
    agent_dir: &Path,
    get_env: F,
) -> Result<LoadedChannelsConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    let path = agent_dir.join(CHANNELS_CONFIG_FILE_NAME);
    let env_secret = get_env("FEISHU_APP_SECRET")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let mut daemon_permission_mode = None;
    let mut daemon_dreaming = DreamingConfig::default();

    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to load {}: symbolic links are not allowed for channel credentials",
                    path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "refusing to load {}: expected a regular file",
                    path.display()
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return Err(format!(
                        "refusing to load {}: permissions {:04o} allow group/other access; fix with `chmod 600 {}`",
                        path.display(),
                        mode,
                        path.display()
                    ));
                }
            }

            let file = open_private_channels_file(&path)?;
            let opened_meta = file
                .metadata()
                .map_err(|err| format!("failed inspecting opened {}: {err}", path.display()))?;
            if !opened_meta.is_file() {
                return Err(format!(
                    "refusing to load {}: expected a regular file",
                    path.display()
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = opened_meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return Err(format!(
                        "refusing to load {}: permissions {:04o} allow group/other access; fix with `chmod 600 {}`",
                        path.display(),
                        mode,
                        path.display()
                    ));
                }
            }
            if opened_meta.len() > MAX_CHANNELS_CONFIG_BYTES {
                return Err(format!(
                    "refusing to load {}: file size exceeds {} bytes",
                    path.display(),
                    MAX_CHANNELS_CONFIG_BYTES
                ));
            }

            let mut raw = String::new();
            file.take(MAX_CHANNELS_CONFIG_BYTES + 1)
                .read_to_string(&mut raw)
                .map_err(|err| format!("failed reading {}: {err}", path.display()))?;
            if raw.len() as u64 > MAX_CHANNELS_CONFIG_BYTES {
                return Err(format!(
                    "refusing to load {}: file size exceeds {} bytes",
                    path.display(),
                    MAX_CHANNELS_CONFIG_BYTES
                ));
            }

            let root: serde_json::Value = serde_json::from_str(&raw).map_err(|err| {
                // Never echo raw channels.json contents or secret bytes in syntax errors.
                format!(
                    "failed parsing {} as JSON at line {}, column {}",
                    path.display(),
                    err.line(),
                    err.column()
                )
            })?;
            let Some(root_obj) = root.as_object() else {
                return Err(format!(
                    "{} must contain a top-level JSON object",
                    path.display()
                ));
            };

            if let Some(daemon_val) = root_obj.get("daemon")
                && !daemon_val.is_null()
            {
                let daemon_cfg: DaemonSectionConfig = serde_json::from_value(daemon_val.clone())
                    .map_err(|err| {
                        format!(
                            "invalid `daemon` configuration in {}: {err}",
                            path.display()
                        )
                    })?;
                validate_dreaming_config(&daemon_cfg.dreaming).map_err(|err| {
                    format!(
                        "invalid `daemon` configuration in {}: {err}",
                        path.display()
                    )
                })?;
                daemon_permission_mode = daemon_cfg.permission_mode;
                daemon_dreaming = daemon_cfg.dreaming;
            }

            if let Some(feishu_val) = root_obj.get(FEISHU_CHANNEL_ID)
                && !feishu_val.is_null()
            {
                let inline_secret = feishu_val
                    .as_object()
                    .and_then(|obj| obj.get("appSecret"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);

                let mut options: FeishuOptions = serde_json::from_value(feishu_val.clone())
                    .map_err(|err| {
                        let msg = redact_secret(&err.to_string(), inline_secret.as_deref());
                        let msg = redact_secret(&msg, env_secret.as_deref());
                        format!(
                            "invalid `feishu` configuration in {}: {msg}",
                            path.display()
                        )
                    })?;

                if !options.enabled {
                    return Ok(LoadedChannelsConfig {
                        feishu: None,
                        daemon_permission_mode,
                        dreaming: daemon_dreaming,
                    });
                }

                if options
                    .attachment_dir
                    .as_ref()
                    .is_none_or(|dir| dir.as_os_str().is_empty())
                {
                    options.attachment_dir = Some(default_feishu_attachment_dir(agent_dir));
                }

                validate_feishu_options_with_env(&options, &get_env).map_err(|err| {
                    let msg = redact_secret(&err, inline_secret.as_deref());
                    let msg = redact_secret(&msg, env_secret.as_deref());
                    format!(
                        "invalid `feishu` configuration in {}: {msg}",
                        path.display()
                    )
                })?;

                return Ok(LoadedChannelsConfig {
                    feishu: Some(options),
                    daemon_permission_mode,
                    dreaming: daemon_dreaming,
                });
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("failed inspecting {}: {err}", path.display()));
        }
    }

    let Some(app_id) = get_env("FEISHU_APP_ID")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    else {
        return Ok(LoadedChannelsConfig {
            feishu: None,
            daemon_permission_mode,
            dreaming: daemon_dreaming,
        });
    };

    if env_secret.is_none() {
        return Err("FEISHU_APP_ID is set but FEISHU_APP_SECRET is missing".to_owned());
    }

    let domain = get_env("FEISHU_DOMAIN")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| FEISHU_CHANNEL_ID.to_owned());
    let card_mode = match get_env("FEISHU_CARD_MODE")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        Some(raw) => parse_feishu_card_mode_env(&raw)?,
        None => FeishuCardMode::default(),
    };

    let options = FeishuOptions {
        enabled: true,
        domain,
        app_id,
        app_secret: None,
        app_secret_env: Some("FEISHU_APP_SECRET".to_owned()),
        card_mode,
        attachment_dir: Some(default_feishu_attachment_dir(agent_dir)),
        ..FeishuOptions::default()
    };

    validate_feishu_options_with_env(&options, &get_env).map_err(|err| {
        let msg = redact_secret(&err, env_secret.as_deref());
        format!("invalid Feishu environment configuration: {msg}")
    })?;

    Ok(LoadedChannelsConfig {
        feishu: Some(options),
        daemon_permission_mode,
        dreaming: daemon_dreaming,
    })
}

#[derive(Clone)]
struct ChannelDiscoveryConfig {
    cwd: PathBuf,
    agent_dir: PathBuf,
    project_trusted: bool,
    explicit_native_plugins: Vec<PathBuf>,
    webhook_addr: Option<SocketAddr>,
    webhook_secret: Option<String>,
    permission_mode_override: Option<OwnerPermissionMode>,
    shared_permission_config: Arc<RwLock<PermissionConfig>>,
    shared_dreaming_config: Arc<RwLock<DreamingConfig>>,
    tracked_webhooks: Arc<Mutex<Vec<Weak<LocalWebhookChannelPlugin>>>>,
}

impl ChannelDiscoveryConfig {
    fn build_factories(&self, ctx: &PrepareContext) -> Result<Vec<ChannelPluginFactory>, String> {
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

        // Load and prepare Feishu + daemon config BEFORE touching live handles so invalid
        // `channels.json` or env configuration fails atomically without disturbing live state.
        let loaded_channels = load_channels_config(&self.agent_dir)?;
        if let Some(feishu_options) = loaded_channels.feishu
            && let Some(feishu_plugin) =
                <FeishuChannelPlugin as ChannelPlugin>::prepare(ctx, feishu_options)
                    .map_err(|err| err.to_string())?
        {
            factories.push(ChannelPluginFactory::pinned(Arc::new(feishu_plugin)));
        }

        if let Some(ref secret) = self.webhook_secret
            && !secret.trim().is_empty()
        {
            let mut opts = LocalWebhookOptions::loopback(secret.trim());
            if let Some(addr) = self.webhook_addr {
                opts = opts.with_bind_addr(addr);
            }
            let webhook =
                Arc::new(LocalWebhookChannelPlugin::new(opts).map_err(|e| e.to_string())?);
            {
                let mut tracked = self
                    .tracked_webhooks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                tracked.retain(|weak| weak.strong_count() > 0);
                tracked.push(Arc::downgrade(&webhook));
            }
            factories.push(ChannelPluginFactory::pinned(webhook));
        }

        // Load global `settings.json` `permissions` (mode + declarative deny/ask/allow rules)
        // BEFORE mutating live handles so invalid `permissions.defaultMode` fails reload atomically.
        let settings_snapshot =
            SettingsManager::new(&self.agent_dir).load(&SettingsContext::new(&self.cwd, false));
        let global_perms = &settings_snapshot.global().permissions;
        let settings_default_mode = match global_perms.default_mode.as_deref() {
            Some(raw) => Some(raw.parse::<OwnerPermissionMode>()?),
            None => None,
        };
        let effective_permission_mode = self
            .permission_mode_override
            .or(loaded_channels.daemon_permission_mode)
            .or(settings_default_mode)
            .unwrap_or_default();
        let next_permission_config = PermissionConfig::new(
            effective_permission_mode,
            PermissionRuleSet {
                deny: global_perms.deny.clone(),
                ask: global_perms.ask.clone(),
                allow: global_perms.allow.clone(),
            },
        );
        *self
            .shared_permission_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next_permission_config;
        *self
            .shared_dreaming_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = loaded_channels.dreaming;

        Ok(factories)
    }
}

async fn run_foreground(
    cli: &Cli,
    no_supervisor: bool,
    webhook_addr: Option<SocketAddr>,
    webhook_secret: Option<&str>,
    idle_ttl_ms: Option<u64>,
    permission_mode: Option<OwnerPermissionMode>,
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
        move |attempt: usize| {
            let config = config.clone();
            let webhook_secret_owned = webhook_secret_owned.clone();
            let eng_stop = Arc::clone(&eng_stop);
            let sup_sig = sup_sig.clone();
            async move {
                let exit = WorkerExit::from_result(
                    run_single_daemon_worker(
                        config,
                        webhook_addr,
                        webhook_secret_owned,
                        idle_ttl_ms,
                        permission_mode,
                        eng_stop,
                        sup_sig,
                    )
                    .await,
                );
                if let WorkerExit::TransientFailure { ref reason, .. } = exit {
                    eprintln!("pi: daemon worker attempt {attempt} failed: {reason}");
                }
                exit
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
            WorkerExit::InvalidInput { reason } => Err(DaemonError::InvalidInput(reason)),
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
    permission_mode_override: Option<OwnerPermissionMode>,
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

    let tracked_webhooks: Arc<Mutex<Vec<Weak<LocalWebhookChannelPlugin>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let shared_permission_config = Arc::new(RwLock::new(PermissionConfig::new(
        permission_mode_override.unwrap_or_default(),
        PermissionRuleSet::default(),
    )));
    let shared_dreaming_config = Arc::new(RwLock::new(DreamingConfig::default()));
    let discovery = ChannelDiscoveryConfig {
        cwd: config.cwd.clone(),
        agent_dir: config.agent_dir.clone(),
        project_trusted,
        explicit_native_plugins: config.native_plugins.clone(),
        webhook_addr,
        webhook_secret: webhook_secret.clone(),
        permission_mode_override,
        shared_permission_config: Arc::clone(&shared_permission_config),
        shared_dreaming_config: Arc::clone(&shared_dreaming_config),
        tracked_webhooks: Arc::clone(&tracked_webhooks),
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
        .build_factories(&prepare_context)
        .map_err(DaemonError::InvalidInput)?;
    let channel_driver = Arc::new(
        ChannelPluginDriver::prepare(&prepare_context, initial_factories)
            .map_err(|err| DaemonError::InvalidInput(err.to_string()))?,
    );

    let mut runner = DaemonSessionRunner::new(config, store.clone())?
        .with_channel_driver(Arc::clone(&channel_driver))
        .with_shared_permission_config(Arc::clone(&shared_permission_config))
        .with_shared_dreaming_config(Arc::clone(&shared_dreaming_config));
    let rule_persister = runner.rule_persister();
    let mut engine_options = DaemonEngineOptions {
        prepare_context,
        channel_reload_fn: Some(Arc::new({
            let discovery = discovery.clone();
            move |ctx| discovery.build_factories(ctx)
        })),
        webhook_addr_probe: Some(Arc::new({
            let tracked_webhooks = Arc::clone(&tracked_webhooks);
            move || {
                let mut guard = tracked_webhooks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.retain(|weak| weak.strong_count() > 0);
                guard
                    .iter()
                    .rev()
                    .filter_map(Weak::upgrade)
                    .find_map(|plugin| plugin.local_addr())
            }
        })),
        permission_mode_probe: Some(Arc::new({
            let shared_permission_config = Arc::clone(&shared_permission_config);
            move || {
                shared_permission_config
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mode
            }
        })),
        permission_rules_probe: Some(Arc::new({
            let shared_permission_config = Arc::clone(&shared_permission_config);
            move || {
                shared_permission_config
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .rules
                    .counts()
            }
        })),
        rule_persister: Some(rule_persister),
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
        if let Some(mode) = status.permission_mode {
            if let Some(rules) = status.permission_rules
                && rules.total() > 0
            {
                println!(
                    "  Permissions:         {mode} (deny: {}, ask: {}, allow: {})",
                    rules.deny, rules.ask, rules.allow
                );
            } else {
                println!("  Permissions:         {mode}");
            }
        }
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
        if let Some(ref dreaming) = status.dreaming {
            let last_at = format_dreaming_timestamp(dreaming.last_dream_at_ms);
            let notes_count = count_daemon_notes(&agent_dir);
            println!(
                "  Dreaming:            {} (last: {}, notes: {})",
                dreaming.last_status, last_at, notes_count
            );
        }
    }
    Ok(0)
}

fn format_dreaming_timestamp(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "never".to_owned();
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ts_ms)
        .map(|dt| dt.format("%Y-%m-%d %H:%MZ").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

fn count_daemon_notes(agent_dir: &Path) -> usize {
    let notes_dir = agent_dir.join("daemon").join("home").join("notes");
    count_markdown_files_recursive(&notes_dir)
}

fn count_markdown_files_recursive(dir: &Path) -> usize {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0_usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(entry_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if entry_meta.file_type().is_symlink() {
            continue;
        }
        if entry_meta.is_dir() {
            count += count_markdown_files_recursive(&path);
        } else if entry_meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            count += 1;
        }
    }
    count
}

async fn run_dream(cli: &Cli, force: bool, json_output: bool) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let report = client
        .trigger_dream(force)
        .await
        .map_err(|err| format_ipc_error(&agent_dir, err))?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Dreaming {}: reviewed {} session(s), pruned {} stale checkpoint(s){}.",
            report.status.as_str(),
            report.reviewed_sessions,
            report.pruned_checkpoints,
            report
                .session_id
                .as_deref()
                .map(|sid| format!(" (session {sid})"))
                .unwrap_or_default()
        );
        if let Some(ref summary) = report.summary {
            println!("  Summary: {summary}");
        }
    }
    if report.status == DreamOutcomeStatus::Failed {
        Ok(1)
    } else {
        Ok(0)
    }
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
    json_output: bool,
) -> Result<i32, String> {
    let agent_dir = resolve_agent_dir_only(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);

    let effective_list = list || channel_id.is_none();
    let report = client
        .pair(channel_id.map(str::to_owned), effective_list)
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
                session: false,
                json: true
            }) if approval_id == "appr-99"
        ));

        let (approve_sess_args, approve_sess_ext) = split_extension_flags(vec![
            "approve".to_owned(),
            "appr-100".to_owned(),
            "--session".to_owned(),
        ]);
        assert!(approve_sess_ext.is_empty());
        let parsed_approve_sess =
            Cli::try_parse_pi_from(approve_sess_args).expect("parse approve --session");
        assert!(matches!(
            parsed_approve_sess.command,
            Some(CliCommand::Approve {
                ref approval_id,
                session: true,
                json: false
            }) if approval_id == "appr-100"
        ));

        let (daemon_mode_args, daemon_mode_ext) = split_extension_flags(vec![
            "daemon".to_owned(),
            "start".to_owned(),
            "--permission-mode".to_owned(),
            "bypass".to_owned(),
        ]);
        assert!(daemon_mode_ext.is_empty());
        let parsed_daemon_mode =
            Cli::try_parse_pi_from(daemon_mode_args).expect("parse daemon start --permission-mode");
        assert!(matches!(
            parsed_daemon_mode.command,
            Some(CliCommand::Daemon {
                command: DaemonCommand::Start {
                    ref permission_mode,
                    ..
                }
            }) if permission_mode.as_deref() == Some("bypass")
        ));

        let parsed_flag_prompt =
            Cli::try_parse_pi_from(vec!["--approve".to_owned(), "explain this repo".to_owned()])
                .expect("parse --approve trust flag with prompt");
        assert!(parsed_flag_prompt.approve);
        assert!(parsed_flag_prompt.command.is_none());

        let (dream_args, dream_ext) = split_extension_flags(vec![
            "daemon".to_owned(),
            "dream".to_owned(),
            "--force".to_owned(),
            "--json".to_owned(),
        ]);
        assert!(dream_ext.is_empty());
        let parsed_dream = Cli::try_parse_pi_from(dream_args).expect("parse daemon dream");
        assert!(matches!(
            parsed_dream.command,
            Some(CliCommand::Daemon {
                command: DaemonCommand::Dream {
                    force: true,
                    json: true,
                }
            })
        ));
    }

    #[test]
    fn load_feishu_channel_options_enforces_0600_populates_attachment_dir_and_supports_env_fallback()
     {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path();
        let channels_path = agent_dir.join("channels.json");
        let no_env = |_key: &str| -> Option<String> { None };

        // 1. No file + no env -> Ok(None).
        assert!(
            load_feishu_channel_options_with_env(agent_dir, no_env)
                .unwrap()
                .is_none()
        );

        // 2. Env fallback: FEISHU_APP_ID without FEISHU_APP_SECRET fails clearly.
        let missing_secret_err = load_feishu_channel_options_with_env(agent_dir, |key| match key {
            "FEISHU_APP_ID" => Some("cli_env_1".to_owned()),
            _ => None,
        })
        .expect_err("missing FEISHU_APP_SECRET must error");
        assert!(
            missing_secret_err.contains("FEISHU_APP_ID is set but FEISHU_APP_SECRET is missing"),
            "unexpected error: {missing_secret_err}"
        );

        // 3. Env fallback: valid FEISHU_APP_ID + FEISHU_APP_SECRET + FEISHU_DOMAIN + FEISHU_CARD_MODE.
        let env_opts = load_feishu_channel_options_with_env(agent_dir, |key| match key {
            "FEISHU_APP_ID" => Some("cli_env_1".to_owned()),
            "FEISHU_APP_SECRET" => Some("sec_env_1".to_owned()),
            "FEISHU_DOMAIN" => Some("lark".to_owned()),
            "FEISHU_CARD_MODE" => Some("patch".to_owned()),
            _ => None,
        })
        .expect("valid env fallback")
        .expect("feishu options present");
        assert_eq!(env_opts.app_id, "cli_env_1");
        assert_eq!(env_opts.domain, "lark");
        assert_eq!(env_opts.card_mode, FeishuCardMode::Patch);
        assert_eq!(
            env_opts.app_secret_env.as_deref(),
            Some("FEISHU_APP_SECRET")
        );
        assert_eq!(
            env_opts.attachment_dir,
            Some(agent_dir.join("daemon").join("attachments").join("feishu"))
        );

        // 4. Valid 0600 channels.json with sibling channel section + omitted attachmentDir.
        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&json!({
                "slack": { "enabled": false },
                "feishu": {
                    "enabled": true,
                    "domain": "feishu",
                    "appId": "cli_file_1",
                    "appSecret": "sec_file_secret_xyz"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let file_opts = load_feishu_channel_options_with_env(agent_dir, no_env)
            .expect("valid 0600 channels.json")
            .expect("feishu options present");
        assert_eq!(file_opts.app_id, "cli_file_1");
        assert_eq!(
            file_opts.attachment_dir,
            Some(agent_dir.join("daemon").join("attachments").join("feishu"))
        );

        // 5. Explicit `"enabled": false` returns Ok(None) even if FEISHU_APP_ID env is set.
        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&json!({
                "feishu": {
                    "enabled": false,
                    "appId": "cli_disabled"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            load_feishu_channel_options_with_env(agent_dir, |key| match key {
                "FEISHU_APP_ID" => Some("cli_env_should_not_override".to_owned()),
                "FEISHU_APP_SECRET" => Some("sec_env".to_owned()),
                _ => None,
            })
            .expect("disabled feishu should succeed")
            .is_none()
        );

        // 6. channels.json without `"feishu"` key falls back cleanly to env vars.
        fs::write(&channels_path, r#"{"slack": {"enabled": false}}"#).unwrap();
        let fallback_opts = load_feishu_channel_options_with_env(agent_dir, |key| match key {
            "FEISHU_APP_ID" => Some("cli_env_fallback".to_owned()),
            "FEISHU_APP_SECRET" => Some("sec_env_fallback".to_owned()),
            _ => None,
        })
        .expect("env fallback when feishu section absent")
        .expect("feishu options present");
        assert_eq!(fallback_opts.app_id, "cli_env_fallback");

        // 7. Unknown field inside `feishu` fails without leaking `appSecret`.
        let sentinel = "super_secret_never_leak_554433";
        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&json!({
                "feishu": {
                    "appId": "cli_bad",
                    "appSecret": sentinel,
                    "unknownKey": true
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let err = load_feishu_channel_options_with_env(agent_dir, no_env)
            .expect_err("unknown feishu key must fail");
        assert!(!err.contains(sentinel), "error leaked appSecret: {err}");

        // 8. 0644 permissions rejected on Unix without leaking secret.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o644)).unwrap();
            let perm_err = load_feishu_channel_options_with_env(agent_dir, no_env)
                .expect_err("0644 channels.json must be rejected");
            assert!(
                perm_err.contains("chmod 600"),
                "unexpected error: {perm_err}"
            );
            assert!(!perm_err.contains(sentinel));
        }

        // 9. Valid `daemon.permissionMode` in 0600 channels.json parses cleanly, and invalid fails.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&json!({
                "daemon": { "permissionMode": "bypass" },
                "feishu": {
                    "enabled": true,
                    "appId": "cli_mode_1",
                    "appSecret": "sec_mode_1"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let loaded =
            load_channels_config_with_env(agent_dir, no_env).expect("valid daemon section");
        assert_eq!(
            loaded.daemon_permission_mode,
            Some(OwnerPermissionMode::Bypass)
        );
        assert!(loaded.feishu.is_some());

        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&json!({
                "daemon": { "permissionMode": "invalid-tier" }
            }))
            .unwrap(),
        )
        .unwrap();
        let bad_mode = load_channels_config_with_env(agent_dir, no_env)
            .expect_err("invalid daemon.permissionMode must fail");
        assert!(bad_mode.contains("invalid `daemon` configuration"));

        // 10. `daemon.dreaming` section parses, defaults cleanly when omitted, validates bounds,
        //     and hot-reloads via `ChannelDiscoveryConfig::build_factories`.
        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&json!({
                "daemon": {
                    "permissionMode": "plan",
                    "dreaming": {
                        "enabled": false,
                        "intervalMs": 120000,
                        "minIdleMs": 30000,
                        "staleCheckpointTtlMs": 86400000,
                        "maxTranscriptExcerptBytes": 8192
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let loaded_dream =
            load_channels_config_with_env(agent_dir, no_env).expect("valid daemon.dreaming");
        assert!(!loaded_dream.dreaming.enabled);
        assert_eq!(loaded_dream.dreaming.interval_ms, 120_000);
        assert_eq!(loaded_dream.dreaming.min_idle_ms, 30_000);
        assert_eq!(loaded_dream.dreaming.stale_checkpoint_ttl_ms, 86_400_000);
        assert_eq!(loaded_dream.dreaming.max_transcript_excerpt_bytes, 8_192);

        let shared_perm = Arc::new(RwLock::new(PermissionConfig::default()));
        let shared_dream = Arc::new(RwLock::new(DreamingConfig::default()));
        let discovery = ChannelDiscoveryConfig {
            cwd: agent_dir.to_path_buf(),
            agent_dir: agent_dir.to_path_buf(),
            project_trusted: false,
            explicit_native_plugins: Vec::new(),
            webhook_addr: None,
            webhook_secret: None,
            permission_mode_override: None,
            shared_permission_config: Arc::clone(&shared_perm),
            shared_dreaming_config: Arc::clone(&shared_dream),
            tracked_webhooks: Arc::new(Mutex::new(Vec::new())),
        };
        discovery
            .build_factories(&PrepareContext::default())
            .expect("initial build_factories");
        assert!(!shared_dream.read().unwrap().enabled);
        assert_eq!(shared_dream.read().unwrap().interval_ms, 120_000);

        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&json!({
                "daemon": {
                    "dreaming": {
                        "enabled": true,
                        "intervalMs": 3600000
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        discovery
            .build_factories(&PrepareContext::default())
            .expect("hot-reload build_factories");
        assert!(shared_dream.read().unwrap().enabled);
        assert_eq!(shared_dream.read().unwrap().interval_ms, 3_600_000);

        fs::write(
            &channels_path,
            r#"{"daemon":{"dreaming":{"intervalMs":-1}}}"#,
        )
        .unwrap();
        let bad_dream = discovery
            .build_factories(&PrepareContext::default())
            .err()
            .expect("negative intervalMs must fail atomically");
        assert!(bad_dream.contains("invalid `daemon` configuration"));
        assert_eq!(shared_dream.read().unwrap().interval_ms, 3_600_000);
    }
}
