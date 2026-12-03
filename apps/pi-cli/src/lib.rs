#![warn(unreachable_pub)]

mod auth;
mod clipboard;
mod config;
mod doctor;
mod input;
mod markdown;
mod mcp_commands;
mod mcp_oauth;
mod output;
mod package_commands;
mod plugin_commands;
mod rpc_signals;
mod text_selection;
mod tui;

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::Arc;

use config::{AppConfig, Cli, CliCommand, OutputMode};
use pi_coding::{
    ProductSessionFactory, ProjectTrustEvaluation, ProjectTrustPromptRequest, ProjectTrustService,
};
use pi_js_package_manager::PackageManager as JsPackageManager;
use pi_js_plugin::{JsPluginHost, JsProjectTrustDecision, JsProjectTrustRequest};
use pi_plugin::PresentationMode;
use pi_session::{
    ExactSessionIdResolution, JsonlSessionRepo, MultiSessionManager, PiSession,
    PluginContextBinding, SessionInput, SessionStore,
};
use pi_settings::{SettingsContext, SettingsManager};
use tokio::sync::mpsc;

pub(crate) struct ResolvedProjectTrust {
    service: ProjectTrustService,
    requests: mpsc::UnboundedReceiver<ProjectTrustPromptRequest>,
    trusted: bool,
}

pub(crate) struct InteractiveRequestReceivers {
    project_trust: mpsc::UnboundedReceiver<ProjectTrustPromptRequest>,
    plugin_surface: tui::extensions::SurfaceReceiver,
    rpc_connection: Option<pi_rpc::ui::RpcConnection>,
}

impl ResolvedProjectTrust {
    pub(crate) fn trusted(&self) -> bool {
        self.trusted
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CLIMode {
    Tui {
        initial_prompt: Option<SessionInput>,
    },
    Print {
        input: SessionInput,
    },
    Json {
        input: SessionInput,
    },
    Rpc,
    Acp,
}

impl CLIMode {
    fn requested_presentation(cli: &Cli, stdin_is_terminal: bool) -> PresentationMode {
        if cli.acp || cli.mode == Some(OutputMode::Rpc) {
            PresentationMode::Rpc
        } else if cli.json || cli.mode == Some(OutputMode::Json) {
            PresentationMode::Json
        } else if cli.print || cli.mode == Some(OutputMode::Text) || !stdin_is_terminal {
            PresentationMode::Print
        } else {
            PresentationMode::Tui
        }
    }

    fn resolve(
        cli: &Cli,
        input: Option<SessionInput>,
        stdin_is_terminal: bool,
    ) -> Result<Self, String> {
        if cli.acp {
            return Ok(Self::Acp);
        }
        if cli.mode == Some(OutputMode::Rpc) {
            if cli.prompt.iter().any(|argument| argument.starts_with('@')) {
                return Err("@file arguments are not supported in RPC mode".to_string());
            }
            return Ok(Self::Rpc);
        }
        if Self::requested_presentation(cli, stdin_is_terminal) == PresentationMode::Json {
            let error = if cli.json {
                "--json requires a prompt or stdin"
            } else {
                "JSON mode requires a prompt or stdin"
            };
            return input
                .map(|input| Self::Json { input })
                .ok_or_else(|| error.to_string());
        }
        if Self::requested_presentation(cli, stdin_is_terminal) == PresentationMode::Print {
            let error = if cli.print || !stdin_is_terminal {
                "--print requires a prompt or stdin"
            } else {
                "text mode requires a prompt or stdin"
            };
            return input
                .map(|input| Self::Print { input })
                .ok_or_else(|| error.to_string());
        }
        Ok(Self::Tui {
            initial_prompt: input,
        })
    }

    #[cfg(test)]
    fn is_interactive(&self) -> bool {
        matches!(self, Self::Tui { .. })
    }

    fn presentation_mode(&self) -> PresentationMode {
        match self {
            Self::Tui { .. } => PresentationMode::Tui,
            Self::Print { .. } => PresentationMode::Print,
            Self::Json { .. } => PresentationMode::Json,
            Self::Rpc | Self::Acp => PresentationMode::Rpc,
        }
    }
}

/// Runs the product using the process argument vector and only native Rust plugins.
pub async fn run_from_env() -> Result<(), String> {
    completed_with_exit_code(run_from_env_with_exit_code().await?)
}

/// Runs the native CLI and preserves command-specific process exit codes.
pub async fn run_from_env_with_exit_code() -> Result<i32, String> {
    run_with_exit_code(Cli::parse_pi(), None, BTreeMap::new()).await
}

/// Runs the product as a Node-hosted application. `arguments` excludes the
/// executable name, matching `process.argv.slice(2)`.
pub async fn run_with_js_host(
    arguments: Vec<String>,
    js_host: Arc<dyn JsPluginHost>,
) -> Result<(), String> {
    completed_with_exit_code(run_with_js_host_and_exit_code(arguments, js_host).await?)
}

/// Node-hosted CLI entry point preserving readiness command exit codes.
pub async fn run_with_js_host_and_exit_code(
    arguments: Vec<String>,
    js_host: Arc<dyn JsPluginHost>,
) -> Result<i32, String> {
    let (arguments, extension_flag_values) = split_extension_flags(arguments);
    let cli = match Cli::try_parse_pi_from(arguments) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            print!("{error}");
            return Ok(0);
        }
        Err(error) => return Err(error.to_string()),
    };
    run_with_exit_code(cli, Some(js_host), extension_flag_values).await
}

fn completed_with_exit_code(code: i32) -> Result<(), String> {
    match code {
        0 => Ok(()),
        1 => Err("authentication is not ready".into()),
        2 => Err("authentication configuration is invalid".into()),
        code => Err(format!("command exited with status {code}")),
    }
}

async fn run_with_exit_code(
    cli: Cli,
    js_host: Option<Arc<dyn JsPluginHost>>,
    extension_flag_values: BTreeMap<String, serde_json::Value>,
) -> Result<i32, String> {
    if let Some(CliCommand::Doctor { json }) = &cli.command {
        return doctor::run(&cli, *json).await;
    }
    if let Some(CliCommand::Auth {
        command: command @ config::AuthCommand::Check { .. },
    }) = &cli.command
    {
        return auth::check(&config::resolve_app_config(&cli)?, command).await;
    }
    if let Some(CliCommand::Mcp { arguments }) = &cli.command {
        let config = config::resolve_app_config(&cli)?;
        let settings = SettingsManager::new(&config.agent_dir);
        let default_trust = settings
            .load(&SettingsContext::new(&config.cwd, false))
            .default_project_trust();
        let (project_trust, _requests) = ProjectTrustService::new(
            &config.agent_dir,
            config.trust_override,
            false,
            default_trust,
        )
        .map_err(|error| error.to_string())?;
        let trusted = match project_trust
            .evaluate(&config.cwd)
            .map_err(|error| error.to_string())?
        {
            ProjectTrustEvaluation::Known(trusted) => trusted,
            ProjectTrustEvaluation::Ask(_) => false,
        };
        return mcp_commands::run(
            arguments,
            &mcp_commands::McpCommandContext {
                cwd: config.cwd,
                agent_dir: config.agent_dir,
                project_trusted: trusted,
            },
        )
        .await;
    }
    let signals = (cli.mode == Some(OutputMode::Rpc))
        .then(rpc_signals::RpcSignals::new)
        .transpose()?;
    run(cli, js_host, extension_flag_values, signals.as_ref()).await?;
    Ok(signals
        .as_ref()
        .map_or(0, rpc_signals::RpcSignals::exit_code))
}

async fn run(
    mut cli: Cli,
    js_host: Option<Arc<dyn JsPluginHost>>,
    extension_flag_values: BTreeMap<String, serde_json::Value>,
    rpc_signals: Option<&rpc_signals::RpcSignals>,
) -> Result<(), String> {
    let mut config = config::resolve_app_config(&cli)?;
    config.extension_flag_values = extension_flag_values;
    let settings = SettingsManager::new(&config.agent_dir);
    let startup_settings = settings.load(&SettingsContext::new(&config.cwd, false));
    config.apply_session_dir_setting(
        startup_settings.global().session_dir.as_deref(),
        cli.session.is_some() || cli.session_dir.is_some(),
    );
    let curator_command = if let Some(CliCommand::Curator { arguments }) = &cli.command {
        let trust = resolve_project_trust(&cli, &config, false, &settings).await?;
        let agent_dir = config.agent_dir.clone();
        let cwd = config.cwd.clone();
        let args = arguments.clone();
        let output = tokio::task::spawn_blocking(move || {
            pi_coding::curator::execute_local(&agent_dir, &cwd, trust.trusted(), &args)
        })
        .await
        .map_err(|e| e.to_string())??;
        if let Some(output) = output {
            println!("{output}");
            return Ok(());
        }
        let command = format!("/curator {}", arguments.join(" "));
        cli.print = true;
        Some(command)
    } else {
        None
    };
    // Plugin tooling is independent of model credentials and must work offline.
    if let Some(CliCommand::Plugin { command }) = &cli.command {
        return plugin_commands::run(&cli, &config, command, &settings).await;
    }
    if let Some(CliCommand::Auth { command }) = &cli.command {
        return auth::run(&config.agent_dir, command).await;
    }
    if let Some(
        command @ (CliCommand::Install { .. }
        | CliCommand::Remove { .. }
        | CliCommand::List
        | CliCommand::Update { .. }),
    ) = &cli.command
    {
        return package_commands::run(&cli, &config, command, &settings).await;
    }
    let startup_name = cli
        .name
        .as_deref()
        .map(str::trim)
        .map(|name| {
            (!name.is_empty())
                .then(|| name.to_string())
                .ok_or_else(|| "--name requires a non-empty value".to_string())
        })
        .transpose()?;
    let mut create_session_id = cli.no_session.then(|| cli.session_id.clone()).flatten();
    if let Some(session_id) = &cli.session_id
        && !cli.no_session
    {
        let sessions_root = config
            .session_path
            .parent()
            .map_or_else(|| config.agent_dir.join("sessions"), PathBuf::from);
        match JsonlSessionRepo::new(sessions_root)
            .resolve_exact_id(&config.cwd, session_id)
            .map_err(|error| error.to_string())?
        {
            ExactSessionIdResolution::Existing(metadata) => {
                config.session_path = metadata.path;
            }
            ExactSessionIdResolution::New { id, path, .. } => {
                config.session_path = path;
                create_session_id = Some(id);
            }
        }
    }
    let session_exists = !cli.acp && !cli.no_session && config.session_path.exists();
    let resumed_store = if session_exists {
        let store =
            SessionStore::open_handle(&config.session_path).map_err(|error| error.to_string())?;
        let header = store.header();
        config.cwd = std::fs::canonicalize(&header.cwd).map_err(|error| {
            format!(
                "cannot access resumed session cwd {}: {error}",
                header.cwd.display()
            )
        })?;
        Some(store)
    } else {
        None
    };
    let stdin_is_terminal = std::io::stdin().is_terminal();
    let interactive =
        CLIMode::requested_presentation(&cli, stdin_is_terminal) == PresentationMode::Tui;
    let trust = resolve_project_trust_with_js_host(
        &cli,
        &config,
        interactive,
        &settings,
        js_host.as_deref(),
    )
    .await?;
    let input = if let Some(command) = &curator_command {
        Some(pi_session::SessionInput::new(command.clone()))
    } else if cli.acp || cli.mode == Some(OutputMode::Rpc) {
        None
    } else {
        let auto_resize = settings
            .load(&SettingsContext::new(&config.cwd, trust.trusted()))
            .effective()
            .images
            .auto_resize;
        let arguments = cli.prompt.clone();
        // Startup @files are relative to the invocation's --cwd, even when a
        // resumed session restores a different working directory.
        let cwd = cli.cwd.clone();
        tokio::task::spawn_blocking(move || {
            resolve_input(&arguments, &cwd, stdin_is_terminal, auto_resize)
        })
        .await
        .map_err(|error| format!("input processing task failed: {error}"))??
    };
    let cli_mode = CLIMode::resolve(&cli, input, stdin_is_terminal)?;
    if matches!(cli_mode, CLIMode::Acp)
        && javascript_host_required(&config, trust.trusted(), &settings)
    {
        return Err(
            "ACP sessions currently support native Rust plugins and client-provided MCP servers, but not JavaScript/TypeScript extensions. Pass --no-extensions and remove explicit -e/--extension sources for this run."
                .to_string(),
        );
    }
    ensure_javascript_host_available(&config, trust.trusted(), js_host.is_some(), &settings)?;
    let cwd = config.cwd.clone();
    let agent_dir = config.agent_dir.clone();
    let session_path = config.session_path.clone();
    let plugin_context_binding = PluginContextBinding::new();
    // ACP owns transient per-session MCP configuration, even when its list is empty.
    // Preserve the CLI's --no-mcp / --no-extensions ceiling in every other mode.
    config.load_mcp_config &= !matches!(cli_mode, CLIMode::Acp);
    let (plugin_ui, mut plugin_surface_requests) = tui::extensions::PluginUiService::channel();
    let ui_settings = settings.load(&SettingsContext::new(&config.cwd, trust.trusted()));
    plugin_surface_requests.theme = ui_settings.effective().theme.clone();
    plugin_surface_requests.external_editor = ui_settings.effective().external_editor.clone();
    plugin_surface_requests.show_images = ui_settings.effective().terminal.show_images;
    let rpc_connection = matches!(cli_mode, CLIMode::Rpc).then(pi_rpc::ui::RpcConnection::stdio);
    let rpc_ui = rpc_connection
        .as_ref()
        .map(|connection| connection.ui_bridge());
    let plugin_ui: Arc<dyn pi_session::PluginUiBridge> = match &rpc_connection {
        Some(connection) => connection.ui_bridge(),
        None => Arc::new(plugin_ui),
    };
    let mut factory = ProductSessionFactory::new(config, trust.service.clone(), settings)
        .with_plugin_context(cli_mode.presentation_mode(), plugin_context_binding.clone())
        .with_plugin_ui_bridge(plugin_ui);
    if matches!(cli_mode, CLIMode::Tui { .. }) {
        factory = factory.with_mcp_oauth_host(Arc::new(mcp_oauth::NativeMcpOAuthHost::default()));
    }
    if let Some(bridge) = rpc_ui.clone() {
        factory = factory.with_session_binding(move |session| {
            // Managed child generations have their own observers; only the RPC
            // frontend's user session publishes directly on this connection.
            if session.catalog().execution_origin() == pi_plugin::SessionExecutionOrigin::User {
                bridge.bind_session(session);
            }
        });
    }
    if let Some(js_host) = js_host {
        factory = factory.with_js_plugin_host(js_host);
    }
    let sessions = MultiSessionManager::new(factory);
    if matches!(cli_mode, CLIMode::Acp) {
        let sessions_dir = session_path
            .parent()
            .map_or_else(|| agent_dir.join("sessions"), std::path::Path::to_path_buf);
        // Keep the receiver alive so per-session trust resolution retains its
        // normal non-interactive request channel semantics.
        let _trust_requests = trust.requests;
        let result = tokio::select! {
            result = pi_acp::serve_stdio(
                sessions.clone(),
                cli.acp_options(sessions_dir).mcp_oauth_store(
                    pi_plugin_mcp::McpOAuthCredentialStore::new(agent_dir.join("mcp-auth.json"))
                ),
            ) => result.map_err(|error| error.to_string()),
            () = plugin_context_binding.wait_for_shutdown() => Ok(()),
        };
        let shutdown = sessions.shutdown().await.map_err(|error| error.to_string());
        return finish_run(result, shutdown);
    }
    let startup = async {
        if let Some(store) = resumed_store {
            sessions
                .open_session(pi_session::SessionSource::Store(store), Default::default())
                .await
        } else {
            sessions
                .create_session(pi_session::CreateSessionOptions {
                    session_id: create_session_id,
                    in_memory: cli.no_session,
                    ..pi_session::CreateSessionOptions::new(&cwd, &session_path)
                })
                .await
        }
        .map_err(|error| error.to_string())
    };
    let session = if matches!(
        cli_mode.presentation_mode(),
        pi_plugin::PresentationMode::Tui
    ) {
        tui::extensions::during_startup(
            startup,
            &mut plugin_surface_requests,
            cli.fullscreen_enabled(),
        )
        .await
    } else {
        startup.await
    };
    if session.is_err()
        && let Some(ui) = &rpc_ui
    {
        let _ = ui.flush().await;
    }
    let session = session?;
    let result = async {
        if curator_command.is_some()
            && !session
                .current()
                .catalog()
                .command_specs()
                .iter()
                .any(|s| s.name == "curator")
        {
            return Err(
                "Curator consolidation requires the Hermes memory provider to be enabled.".into(),
            );
        }
        if let Some(name) = startup_name {
            session
                .current()
                .set_name(Some(name))
                .await
                .map_err(|error| error.to_string())?;
        }
        run_cli_with_shutdown(
            cli_mode,
            session,
            cli.fullscreen_enabled(),
            trust.service,
            InteractiveRequestReceivers {
                project_trust: trust.requests,
                plugin_surface: plugin_surface_requests,
                rpc_connection,
            },
            agent_dir,
            CliShutdown {
                binding: Some(plugin_context_binding),
                rpc_signals,
            },
        )
        .await
    }
    .await;
    if let Some(signals) = rpc_signals {
        signals.begin_shutdown();
    }
    let shutdown = sessions.shutdown().await.map_err(|error| error.to_string());
    let flushed = match rpc_ui {
        Some(_) if rpc_signals.is_some_and(|signals| signals.exit_code() == 143) => Ok(()),
        Some(ui) => ui.flush().await,
        None => Ok(()),
    };
    finish_run(finish_run(result, shutdown), flushed)
}

fn split_extension_flags(
    arguments: Vec<String>,
) -> (Vec<String>, BTreeMap<String, serde_json::Value>) {
    const SUBCOMMANDS: &[&str] = &[
        "mcp",
        "curator",
        "auth",
        "plugin",
        "install",
        "remove",
        "uninstall",
        "list",
        "update",
    ];
    const BUILT_IN_LONG_OPTIONS: &[&str] = &[
        "help",
        "version",
        "print",
        "json",
        "acp",
        "acp-permissions",
        "acp-permission-timeout",
        "mode",
        "fullscreen",
        "no-fullscreen",
        "cwd",
        "session",
        "no-session",
        "session-id",
        "session-dir",
        "name",
        "model",
        "thinking",
        "base-url",
        "api-key",
        "provider",
        "agent-dir",
        "plugin",
        "extension",
        "no-extensions",
        "no-mcp",
        "no-tools",
        "offline",
        "skill",
        "approve",
        "no-approve",
    ];
    const BUILT_IN_VALUE_OPTIONS: &[&str] = &[
        "acp-permission-timeout",
        "mode",
        "cwd",
        "session",
        "session-id",
        "session-dir",
        "name",
        "model",
        "thinking",
        "base-url",
        "api-key",
        "provider",
        "agent-dir",
        "plugin",
        "extension",
        "skill",
    ];
    let forces_prompt = arguments
        .iter()
        .take_while(|argument| argument.as_str() != "--")
        .any(|argument| matches!(argument.as_str(), "-p" | "--print" | "--json"));
    let mut consumes_next = false;
    let subcommand = arguments.iter().enumerate().find_map(|(index, argument)| {
        if consumes_next {
            consumes_next = false;
            return None;
        }
        if argument == "--" {
            return Some(false);
        }
        if let Some(long) = argument.strip_prefix("--") {
            let (name, has_value) = long
                .split_once('=')
                .map_or((long, false), |(name, _)| (name, true));
            consumes_next = !has_value && BUILT_IN_VALUE_OPTIONS.contains(&name);
            return None;
        }
        if matches!(argument.as_str(), "-e" | "-n") {
            consumes_next = true;
            return None;
        }
        if argument.starts_with('-') {
            return None;
        }
        // MCP's own list --json belongs to its command parser, not prompt mode.
        let mcp_command = argument == "mcp"
            && !arguments[..index]
                .iter()
                .any(|arg| matches!(arg.as_str(), "-p" | "--print" | "--json"));
        Some(mcp_command || (!forces_prompt && SUBCOMMANDS.contains(&argument.as_str())))
    });
    if subcommand == Some(true) {
        return (arguments, BTreeMap::new());
    }

    let mut cli_arguments = Vec::with_capacity(arguments.len());
    let mut values = BTreeMap::new();
    let mut positional_only = false;
    let mut consumes_next = false;
    let mut arguments = arguments.into_iter().peekable();
    while let Some(argument) = arguments.next() {
        if consumes_next {
            consumes_next = false;
            cli_arguments.push(argument);
            continue;
        }
        if positional_only || argument == "--" {
            positional_only = true;
            cli_arguments.push(argument);
            continue;
        }
        let Some(long) = argument.strip_prefix("--") else {
            consumes_next = matches!(argument.as_str(), "-e" | "-n");
            if !argument.starts_with('-') {
                positional_only = true;
            }
            cli_arguments.push(argument);
            continue;
        };
        let (name, explicit) = long
            .split_once('=')
            .map_or((long, None), |(name, value)| (name, Some(value)));
        if BUILT_IN_LONG_OPTIONS.contains(&name) {
            consumes_next = explicit.is_none() && BUILT_IN_VALUE_OPTIONS.contains(&name);
            cli_arguments.push(argument);
            continue;
        }
        let value = explicit.map_or_else(
            || {
                arguments
                    .next_if(|next| !next.starts_with('-') && !next.starts_with('@'))
                    .map_or(serde_json::Value::Bool(true), serde_json::Value::String)
            },
            |value| serde_json::Value::String(value.to_string()),
        );
        values.insert(name.to_string(), value);
    }
    (cli_arguments, values)
}

fn ensure_javascript_host_available(
    config: &AppConfig,
    project_trusted: bool,
    host_available: bool,
    settings: &SettingsManager,
) -> Result<(), String> {
    if host_available || !javascript_host_required(config, project_trusted, settings) {
        return Ok(());
    }
    Err(
        "JavaScript/TypeScript extensions are active for this run, but this executable uses the native-only Rust adapter.\n\
From a pi-rs source checkout, run `./scripts/pi-dev ...`; installed users should run the `@pi-rs/cli` npm launcher.\n\
Pass `--no-extensions` to disable configured and automatic extensions; explicit `-e`/`--extension` sources must also be removed."
            .to_string(),
    )
}

fn javascript_host_required(
    config: &AppConfig,
    project_trusted: bool,
    settings: &SettingsManager,
) -> bool {
    JsPackageManager::with_settings(
        config.javascript_resolve_request(project_trusted),
        settings.clone(),
    )
    .requires_javascript_host()
}

struct CliShutdown<'a> {
    binding: Option<PluginContextBinding>,
    rpc_signals: Option<&'a rpc_signals::RpcSignals>,
}

async fn run_cli_with_shutdown(
    mode: CLIMode,
    session: PiSession,
    fullscreen: bool,
    project_trust: ProjectTrustService,
    interactive_requests: InteractiveRequestReceivers,
    agent_dir: std::path::PathBuf,
    shutdown: CliShutdown<'_>,
) -> Result<(), String> {
    let CliShutdown {
        binding: shutdown,
        rpc_signals,
    } = shutdown;
    if matches!(mode, CLIMode::Rpc) {
        let rpc = pi_rpc::rpc::run_connection_with_shutdown(
            session.clone(),
            pi_plugin_session_transfer::export::export_html,
            interactive_requests
                .rpc_connection
                .ok_or_else(|| "RPC connection unavailable".to_string())?,
            async {
                match shutdown {
                    Some(binding) => binding.wait_for_shutdown().await,
                    None => std::future::pending().await,
                }
            },
        );
        return tokio::select! {
            result = rpc => result,
            () = async {
                match rpc_signals {
                    Some(signals) => signals.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                session.abort();
                session.current().abort_shell();
                Ok(())
            }
        };
    }
    if let Some(shutdown) = shutdown {
        let abort_session = session.clone();
        tokio::select! {
            result = run_cli(
                mode,
                session,
                fullscreen,
                project_trust,
                interactive_requests,
                agent_dir,
            ) => result,
            () = shutdown.wait_for_shutdown() => {
                abort_session.abort();
                Ok(())
            }
        }
    } else {
        run_cli(
            mode,
            session,
            fullscreen,
            project_trust,
            interactive_requests,
            agent_dir,
        )
        .await
    }
}

async fn run_cli(
    mode: CLIMode,
    session: PiSession,
    fullscreen: bool,
    project_trust: ProjectTrustService,
    interactive_requests: InteractiveRequestReceivers,
    agent_dir: std::path::PathBuf,
) -> Result<(), String> {
    match mode {
        CLIMode::Json { input } => output::run_json(session, input).await,
        CLIMode::Rpc => {
            pi_rpc::rpc::run_connection(
                session,
                pi_plugin_session_transfer::export::export_html,
                interactive_requests
                    .rpc_connection
                    .ok_or_else(|| "RPC connection unavailable".to_string())?,
            )
            .await
        }
        CLIMode::Acp => Err("ACP mode must start before creating a CLI session".to_string()),
        CLIMode::Print { input } => output::run_print(session, input).await,
        CLIMode::Tui { initial_prompt } => {
            tui::run(
                session,
                fullscreen,
                initial_prompt,
                project_trust,
                interactive_requests,
                agent_dir,
            )
            .await
        }
    }
}

fn finish_run(result: Result<(), String>, shutdown: Result<(), String>) -> Result<(), String> {
    match (result, shutdown) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(shutdown_error)) => Err(format!(
            "{error}\nmulti-session shutdown also failed: {shutdown_error}"
        )),
    }
}

pub(crate) async fn resolve_project_trust(
    cli: &Cli,
    config: &AppConfig,
    interactive: bool,
    settings: &SettingsManager,
) -> Result<ResolvedProjectTrust, String> {
    resolve_project_trust_with_js_host(cli, config, interactive, settings, None).await
}

pub(crate) async fn resolve_project_trust_with_js_host(
    cli: &Cli,
    config: &AppConfig,
    interactive: bool,
    settings: &SettingsManager,
    js_host: Option<&dyn JsPluginHost>,
) -> Result<ResolvedProjectTrust, String> {
    let default_trust = settings
        .load(&SettingsContext::new(&config.cwd, false))
        .default_project_trust();
    let (project_trust, trust_requests) = ProjectTrustService::new(
        &config.agent_dir,
        config.trust_override,
        interactive,
        default_trust,
    )
    .map_err(|error| error.to_string())?;
    let mut hook_decision: Option<bool> = None;
    if config.trust_override.is_none()
        && project_trust
            .has_trust_requiring_resources(&config.cwd)
            .map_err(|error| error.to_string())?
        && let Some(host) = js_host
    {
        let js_packages = JsPackageManager::with_settings(
            config.javascript_resolve_request(false),
            settings.clone(),
        );
        if js_packages.requires_javascript_host() {
            let js_resolution = js_packages
                .resolve()
                .await
                .map_err(|error| error.to_string())?;
            let extension_paths = js_resolution
                .extension_paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>();
            if !extension_paths.is_empty() {
                let outcome = host
                    .evaluate_project_trust(JsProjectTrustRequest {
                        agent_dir: config.agent_dir.display().to_string(),
                        cwd: config.cwd.display().to_string(),
                        extension_paths,
                        mode: CLIMode::requested_presentation(cli, interactive),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                for error in outcome.errors {
                    eprintln!(
                        "Extension project_trust error ({}): {}",
                        error.path, error.message
                    );
                }
                if let Some(decision) = outcome.decision {
                    let trusted = matches!(decision, JsProjectTrustDecision::Yes);
                    if outcome.remember {
                        project_trust
                            .save_decision(&config.cwd, trusted)
                            .map_err(|error| error.to_string())?;
                    }
                    hook_decision = Some(trusted);
                }
            }
        }
    }
    let trusted = match hook_decision {
        Some(trusted) => trusted,
        None => match project_trust
            .evaluate(&config.cwd)
            .map_err(|error| error.to_string())?
        {
            ProjectTrustEvaluation::Known(trusted) => trusted,
            ProjectTrustEvaluation::Ask(options) => {
                let selected =
                    tui::select_project_trust(cli.fullscreen_enabled(), &config.cwd, &options)
                        .await?;
                selected
                    .and_then(|index| options.get(index))
                    .map(|option| project_trust.apply_option(&config.cwd, option))
                    .transpose()
                    .map_err(|error| error.to_string())?
                    .unwrap_or(false)
            }
        },
    };
    project_trust
        .remember(&config.cwd, trusted)
        .map_err(|error| error.to_string())?;
    Ok(ResolvedProjectTrust {
        service: project_trust,
        requests: trust_requests,
        trusted,
    })
}

fn resolve_input(
    arguments: &[String],
    cwd: &std::path::Path,
    stdin_is_terminal: bool,
    auto_resize: bool,
) -> Result<Option<SessionInput>, String> {
    let stdin = if stdin_is_terminal {
        None
    } else {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| error.to_string())?;
        Some(text)
    };
    input::prepare_input(
        arguments,
        stdin.as_deref(),
        cwd,
        &pi_media::image::ImagePolicy {
            auto_resize,
            ..pi_media::image::ImagePolicy::default()
        },
    )
}

#[doc(hidden)]
pub mod bench_support {
    pub use crate::tui::bench_support::*;
}

#[cfg(test)]
mod tests {
    use pi_session::SessionInput;
    use std::collections::BTreeMap;
    use std::fs;

    use pi_settings::SettingsManager;
    use serde_json::json;

    use super::{
        CLIMode, Cli, PresentationMode, ensure_javascript_host_available, finish_run,
        resolve_input, split_extension_flags,
    };

    fn cli(arguments: &[&str]) -> Cli {
        Cli::try_parse_pi_from(
            arguments
                .iter()
                .map(|argument| (*argument).to_string())
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn mcp_arguments_reach_the_management_parser_through_the_node_entrypoint() {
        for arguments in [
            vec![
                "mcp",
                "add",
                "docs",
                "--url",
                "https://example.invalid/mcp",
                "--exposure",
                "hidden",
            ],
            vec!["--cwd", ".", "mcp", "list", "--json"],
            vec![
                "mcp",
                "add",
                "docs",
                "--",
                "node",
                "server.js",
                "--port",
                "123",
            ],
        ] {
            let input = arguments.into_iter().map(String::from).collect::<Vec<_>>();
            let (arguments, flags) = split_extension_flags(input.clone());
            assert_eq!(arguments, input);
            assert!(flags.is_empty());
            assert!(matches!(
                Cli::try_parse_pi_from(arguments).unwrap().command,
                Some(crate::config::CliCommand::Mcp { .. })
            ));
        }
    }

    #[test]
    fn node_adapter_extracts_extension_flags_without_stealing_builtin_options_or_prompts() {
        let (arguments, values) = split_extension_flags(vec![
            "--fixture-enabled".to_string(),
            "--print".to_string(),
            "--fixture-mode=safe".to_string(),
            "hello".to_string(),
        ]);
        assert_eq!(arguments, vec!["--print", "hello"]);
        assert_eq!(values.get("fixture-mode"), Some(&json!("safe")));
        assert_eq!(values.get("fixture-enabled"), Some(&json!(true)));

        let (rpc, values) = split_extension_flags(vec![
            "--mode".to_string(),
            "rpc".to_string(),
            "--fixture-enabled".to_string(),
        ]);
        assert_eq!(rpc, vec!["--mode", "rpc"]);
        assert_eq!(values.get("fixture-enabled"), Some(&json!(true)));

        let (no_mcp, values) = split_extension_flags(vec![
            "--no-mcp".to_string(),
            "--fixture-enabled".to_string(),
        ]);
        assert_eq!(no_mcp, vec!["--no-mcp"]);
        assert_eq!(values.get("fixture-enabled"), Some(&json!(true)));

        let (arguments, values) = split_extension_flags(vec![
            "--fixture-mode".to_string(),
            "safe".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ]);
        assert_eq!(arguments, vec!["--print", "hello"]);
        assert_eq!(values.get("fixture-mode"), Some(&json!("safe")));

        let (prompt_named_like_subcommand, values) = split_extension_flags(vec![
            "--fixture-enabled".to_string(),
            "--print".to_string(),
            "list".to_string(),
        ]);
        assert_eq!(prompt_named_like_subcommand, vec!["--print", "list"]);
        assert_eq!(values.get("fixture-enabled"), Some(&json!(true)));

        let (package_command, values) = split_extension_flags(vec![
            "--cwd".to_string(),
            ".".to_string(),
            "install".to_string(),
            "source".to_string(),
            "--local".to_string(),
        ]);
        assert_eq!(
            package_command,
            vec!["--cwd", ".", "install", "source", "--local"]
        );
        assert!(values.is_empty());

        let (escaped, values) =
            split_extension_flags(vec!["--".to_string(), "--literal-prompt".to_string()]);
        assert_eq!(escaped, vec!["--", "--literal-prompt"]);
        assert!(values.is_empty());

        let (botmux, values) = split_extension_flags(vec![
            "--session-id".to_string(),
            "botmux-id".to_string(),
            "--name".to_string(),
            "BotMux task".to_string(),
            "prompt".to_string(),
        ]);
        assert_eq!(
            botmux,
            [
                "--session-id",
                "botmux-id",
                "--name",
                "BotMux task",
                "prompt"
            ]
        );
        assert!(values.is_empty());
    }

    #[test]
    fn node_adapter_preserves_no_session_before_native_session_resolution() {
        let input = [
            "--mode",
            "rpc",
            "--no-session",
            "--session",
            "existing.jsonl",
            "--fixture-enabled",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let (arguments, values) = split_extension_flags(input);
        assert_eq!(
            values,
            BTreeMap::from([("fixture-enabled".into(), json!(true))])
        );
        let cli = Cli::try_parse_pi_from(arguments).unwrap();
        assert!(cli.no_session);
        assert_eq!(
            cli.session.as_deref(),
            Some(std::path::Path::new("existing.jsonl"))
        );
    }

    #[test]
    fn node_adapter_preserves_explicit_skill_paths_for_native_parsing() {
        let input = [
            "--mode",
            "rpc",
            "--skill",
            "install",
            "--skill=library with spaces/SKILL.md",
            "--fixture-enabled",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let (arguments, values) = split_extension_flags(input);
        assert_eq!(
            values,
            BTreeMap::from([("fixture-enabled".into(), json!(true))])
        );
        let cli = Cli::try_parse_pi_from(arguments).unwrap();
        assert_eq!(cli.skills, ["install", "library with spaces/SKILL.md"]);
        assert!(cli.prompt.is_empty());
        assert!(Cli::try_parse_pi_from(vec!["--skill".into()]).is_err());
    }

    #[test]
    fn node_adapter_preserves_acp_permission_options_for_native_parsing() {
        for timeout in [
            vec!["--acp-permission-timeout", "17"],
            vec!["--acp-permission-timeout=17"],
        ] {
            let arguments = ["--acp", "--acp-permissions"]
                .into_iter()
                .chain(timeout)
                .chain([
                    "--session-dir",
                    "investigation-sessions",
                    "--fixture-enabled",
                    "--no-extensions",
                    "--no-approve",
                ])
                .map(str::to_string)
                .collect();
            let (arguments, values) = split_extension_flags(arguments);
            assert_eq!(
                values,
                BTreeMap::from([("fixture-enabled".into(), json!(true))])
            );
            let cli = Cli::try_parse_pi_from(arguments).unwrap();
            assert!(cli.acp);
            assert!(cli.acp_permissions);
            assert_eq!(cli.acp_permission_timeout, 17);
            assert_eq!(cli.session_dir.as_deref(), Some("investigation-sessions"));
            assert!(cli.no_extensions);
            assert!(cli.no_approve);
        }
    }

    #[test]
    fn expands_botmux_text_file_prompt_with_pi_markup() {
        let directory = tempfile::tempdir().unwrap();
        let prompt_path = directory.path().join("long prompt.md");
        fs::write(&prompt_path, "\u{feff}# Task\n\nDo the work.").unwrap();
        let mut parsed = cli(&["@long prompt.md"]);
        parsed.cwd = directory.path().to_path_buf();

        assert_eq!(
            resolve_input(&parsed.prompt, &parsed.cwd, true, true)
                .unwrap()
                .as_ref()
                .map(SessionInput::text),
            Some(
                format!(
                    "<file name=\"{}\">\n# Task\n\nDo the work.\n</file>\n",
                    prompt_path.display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn resolves_each_frontend_through_one_mode_boundary() {
        let tui = CLIMode::resolve(&cli(&[]), None, true).unwrap();
        assert_eq!(
            tui,
            CLIMode::Tui {
                initial_prompt: None
            }
        );
        assert!(tui.is_interactive());
        assert_eq!(tui.presentation_mode(), PresentationMode::Tui);

        let print = CLIMode::resolve(&cli(&[]), Some("piped".into()), false).unwrap();
        assert_eq!(
            print,
            CLIMode::Print {
                input: "piped".into()
            }
        );
        assert!(!print.is_interactive());
        assert_eq!(print.presentation_mode(), PresentationMode::Print);

        let json =
            CLIMode::resolve(&cli(&["--print", "--json"]), Some("prompt".into()), true).unwrap();
        assert_eq!(json.presentation_mode(), PresentationMode::Json);

        let rpc = CLIMode::resolve(&cli(&["--mode", "rpc"]), None, true).unwrap();
        assert_eq!(rpc, CLIMode::Rpc);
        assert!(!rpc.is_interactive());
        assert_eq!(rpc.presentation_mode(), PresentationMode::Rpc);

        let acp = CLIMode::resolve(&cli(&["--acp"]), None, false).unwrap();
        assert_eq!(acp, CLIMode::Acp);
        assert!(!acp.is_interactive());
        assert_eq!(acp.presentation_mode(), PresentationMode::Rpc);
    }

    #[test]
    fn noninteractive_frontends_require_input_before_application_startup() {
        assert_eq!(
            CLIMode::resolve(&cli(&["--json"]), None, true),
            Err("--json requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CLIMode::resolve(&cli(&["--print"]), None, true),
            Err("--print requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CLIMode::resolve(&cli(&[]), None, false),
            Err("--print requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CLIMode::resolve(&cli(&["--mode", "json"]), None, true),
            Err("JSON mode requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CLIMode::resolve(&cli(&["--mode", "text"]), None, true),
            Err("text mode requires a prompt or stdin".to_string())
        );
    }

    #[test]
    fn native_adapter_rejects_active_javascript_configuration() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let agent_dir = root.path().join("agent");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            serde_json::to_vec(&json!({"packages": ["npm:todo-extension"]})).unwrap(),
        )
        .unwrap();
        let config = crate::config::resolve_app_config(&cli(&[
            "--cwd",
            cwd.to_str().unwrap(),
            "--agent-dir",
            agent_dir.to_str().unwrap(),
        ]))
        .unwrap();
        let settings = SettingsManager::new(&agent_dir);

        let error = ensure_javascript_host_available(&config, true, false, &settings).unwrap_err();
        assert!(error.contains("native-only Rust adapter"));
        assert!(error.contains("./scripts/pi-dev"));
        assert!(error.contains("--no-extensions"));
        assert!(ensure_javascript_host_available(&config, true, true, &settings).is_ok());

        let disabled = crate::config::resolve_app_config(&cli(&[
            "--cwd",
            cwd.to_str().unwrap(),
            "--agent-dir",
            agent_dir.to_str().unwrap(),
            "--no-extensions",
        ]))
        .unwrap();
        assert!(ensure_javascript_host_available(&disabled, true, false, &settings).is_ok());
    }

    #[test]
    fn frontend_error_stays_primary_when_shutdown_also_fails() {
        assert_eq!(
            finish_run(
                Err("frontend failed".to_string()),
                Err("shutdown failed".to_string())
            ),
            Err("frontend failed\nmulti-session shutdown also failed: shutdown failed".to_string())
        );
        assert_eq!(
            finish_run(Ok(()), Err("shutdown failed".to_string())),
            Err("shutdown failed".to_string())
        );
    }

    struct MockProjectTrustHost {
        outcome: pi_js_plugin::JsProjectTrustOutcome,
        requests: std::sync::Mutex<Vec<pi_js_plugin::JsProjectTrustRequest>>,
    }

    impl MockProjectTrustHost {
        fn new(outcome: pi_js_plugin::JsProjectTrustOutcome) -> Self {
            Self {
                outcome,
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl pi_js_plugin::JsCallbackDispatcher for MockProjectTrustHost {
        async fn invoke(
            &self,
            _invocation: pi_js_plugin::JsInvocation,
            _context: pi_js_plugin::PluginContextHandle,
        ) -> Result<serde_json::Value, pi_js_plugin::JsCallbackError> {
            unreachable!("not used in project_trust tests")
        }
    }

    #[async_trait::async_trait]
    impl pi_js_plugin::JsPluginHost for MockProjectTrustHost {
        async fn prepare_generation(
            &self,
            _request: pi_js_plugin::JsGenerationRequest,
        ) -> Result<pi_js_plugin::JsGenerationManifest, pi_js_plugin::JsCallbackError> {
            unreachable!("not used in project_trust tests")
        }

        async fn evaluate_project_trust(
            &self,
            request: pi_js_plugin::JsProjectTrustRequest,
        ) -> Result<pi_js_plugin::JsProjectTrustOutcome, pi_js_plugin::JsCallbackError> {
            self.requests.lock().unwrap().push(request);
            Ok(self.outcome.clone())
        }
    }

    #[tokio::test]
    async fn project_trust_hook_handles_decisions_persistence_and_fallthrough() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let agent_dir = root.path().join("agent");
        let ext_path = root.path().join("global-ext.ts");
        fs::create_dir_all(cwd.join(".pi/skills")).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(&ext_path, "export default function() {}\n").unwrap();

        let cli_args = cli(&[
            "--cwd",
            cwd.to_str().unwrap(),
            "--agent-dir",
            agent_dir.to_str().unwrap(),
            "-e",
            ext_path.to_str().unwrap(),
        ]);
        let config = crate::config::resolve_app_config(&cli_args).unwrap();
        let settings = SettingsManager::new(&agent_dir);

        // 1. Yes without remember -> trusted=true, does not write trust.json.
        let host_yes = MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome {
            decision: Some(pi_js_plugin::JsProjectTrustDecision::Yes),
            remember: false,
            errors: Vec::new(),
        });
        let resolved = super::resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_yes),
        )
        .await
        .unwrap();
        assert!(resolved.trusted);
        assert!(!agent_dir.join("trust.json").exists());
        assert_eq!(host_yes.requests.lock().unwrap().len(), 1);
        assert_eq!(
            host_yes.requests.lock().unwrap()[0].mode,
            PresentationMode::Print
        );

        // 2. No with remember=true -> trusted=false and persisted in trust.json.
        let host_no_remember = MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome {
            decision: Some(pi_js_plugin::JsProjectTrustDecision::No),
            remember: true,
            errors: Vec::new(),
        });
        let resolved = super::resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_no_remember),
        )
        .await
        .unwrap();
        assert!(!resolved.trusted);
        assert!(agent_dir.join("trust.json").exists());

        // 3. Undecided (decision=None) falls through to persisted store (false) -> updated store (true).
        let host_undecided =
            MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome::default());
        let resolved = super::resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_undecided),
        )
        .await
        .unwrap();
        assert!(!resolved.trusted);

        // Save trusted=true via remember=true, then verify undecided reads true from trust.json.
        let host_yes_remember = MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome {
            decision: Some(pi_js_plugin::JsProjectTrustDecision::Yes),
            remember: true,
            errors: Vec::new(),
        });
        let resolved = super::resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_yes_remember),
        )
        .await
        .unwrap();
        assert!(resolved.trusted);

        let resolved = super::resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_undecided),
        )
        .await
        .unwrap();
        assert!(resolved.trusted);

        // 4. trust_override (--approve) skips invoking the JS host.
        let cli_trusted = cli(&[
            "--cwd",
            cwd.to_str().unwrap(),
            "--agent-dir",
            agent_dir.to_str().unwrap(),
            "-e",
            ext_path.to_str().unwrap(),
            "--approve",
        ]);
        let trusted_config = crate::config::resolve_app_config(&cli_trusted).unwrap();
        let host_skipped =
            MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome::default());
        let resolved = super::resolve_project_trust_with_js_host(
            &cli_trusted,
            &trusted_config,
            false,
            &settings,
            Some(&host_skipped),
        )
        .await
        .unwrap();
        assert!(resolved.trusted);
        assert!(host_skipped.requests.lock().unwrap().is_empty());

        // 5. Empty project without trust-requiring resources skips invoking the JS host.
        let empty_cwd = root.path().join("empty");
        fs::create_dir_all(&empty_cwd).unwrap();
        let cli_empty = cli(&[
            "--cwd",
            empty_cwd.to_str().unwrap(),
            "--agent-dir",
            agent_dir.to_str().unwrap(),
            "-e",
            ext_path.to_str().unwrap(),
        ]);
        let empty_config = crate::config::resolve_app_config(&cli_empty).unwrap();
        let resolved = super::resolve_project_trust_with_js_host(
            &cli_empty,
            &empty_config,
            false,
            &settings,
            Some(&host_skipped),
        )
        .await
        .unwrap();
        assert!(resolved.trusted);
        assert!(host_skipped.requests.lock().unwrap().is_empty());
    }
}
