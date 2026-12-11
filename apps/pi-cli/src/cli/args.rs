use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::OnceLock;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "pi", version, about = "Pi coding agent for the terminal")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<CliCommand>,

    /// Initial prompt. With --print, runs once and exits.
    #[arg(value_name = "PROMPT", trailing_var_arg = true)]
    pub(crate) prompt: Vec<String>,

    /// Run one prompt and print only the final assistant text.
    #[arg(short = 'p', long)]
    pub(crate) print: bool,

    /// Emit newline-delimited product events.
    #[arg(long)]
    pub(crate) json: bool,

    /// Output/control mode compatible with Pi: text, json, or rpc.
    #[arg(long, value_enum)]
    pub(crate) mode: Option<OutputMode>,

    /// Serve Agent Client Protocol stable v1 over stdin/stdout.
    #[arg(
        long,
        conflicts_with_all = ["print", "json", "mode", "session", "session_id", "prompt"]
    )]
    pub(crate) acp: bool,

    /// Ask the ACP client for permission before each tool call (including MCP tools).
    #[arg(long, requires = "acp")]
    pub(crate) acp_permissions: bool,

    /// Maximum seconds to wait for each ACP tool permission response.
    #[arg(long, requires = "acp_permissions", default_value_t = 300,
        value_parser = clap::value_parser!(u64).range(1..=86400))]
    pub(crate) acp_permission_timeout: u64,

    /// Use the terminal alternate screen. This is the default.
    #[arg(long)]
    pub(crate) fullscreen: bool,

    /// Use main-screen mode instead of the default alternate screen.
    #[arg(long)]
    pub(crate) no_fullscreen: bool,

    /// Working directory override (defaults to current directory, or preset cwd when --workspace is set).
    #[arg(long, global = true)]
    pub(crate) cwd: Option<PathBuf>,

    /// Load a named multi-root workspace from <agent-dir>/workspaces.json.
    #[arg(long, value_name = "NAME")]
    pub(crate) workspace: Option<String>,

    /// Add an extra directory root to the active workspace. May be repeated.
    #[arg(long = "add-dir", value_name = "DIR")]
    pub(crate) additional_dirs: Vec<PathBuf>,

    /// Open an exact JSONL session path; creates it when absent.
    #[arg(long)]
    pub(crate) session: Option<PathBuf>,

    /// Keep this session in memory without writing conversation history.
    #[arg(long, conflicts_with = "acp")]
    pub(crate) no_session: bool,

    /// Directory for new sessions and session-ID lookup, including ACP sessions.
    #[arg(long)]
    pub(crate) session_dir: Option<String>,

    /// Use an exact project session ID, creating it when missing.
    #[arg(long, conflicts_with = "session")]
    pub(crate) session_id: Option<String>,

    /// Set the session display name.
    #[arg(short = 'n', long)]
    pub(crate) name: Option<String>,

    /// Initial model override. When omitted, models.json owns catalog selection.
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Initial reasoning level override.
    #[arg(long, value_enum)]
    pub(crate) thinking: Option<ThinkingLevelArg>,

    #[arg(
        long,
        env = "OPENAI_BASE_URL",
        default_value = "https://api.openai.com/v1"
    )]
    pub(crate) base_url: String,

    /// API key override. The default OpenAI-compatible provider also reads OPENAI_API_KEY.
    #[arg(long, hide_env_values = true)]
    pub(crate) api_key: Option<String>,

    /// Provider override paired with --model. Defaults to openai-compatible
    /// only when the registered model catalog cannot select a model.
    #[arg(long)]
    pub(crate) provider: Option<String>,

    /// Root for global skills and sessions (default: PI_AGENT_DIR or ~/.pi/agent).
    #[arg(long, env = "PI_AGENT_DIR", global = true)]
    pub(crate) agent_dir: Option<PathBuf>,

    /// Load a native plugin from a dynamic library or pi-plugin.toml. May be repeated.
    #[arg(long = "plugin", value_name = "PATH")]
    pub(crate) native_plugins: Vec<PathBuf>,

    /// Load a local, npm, or git JavaScript/TypeScript extension source. May be repeated.
    #[arg(short = 'e', long = "extension", value_name = "SOURCE")]
    pub(crate) extensions: Vec<String>,

    /// Disable automatic JavaScript/TypeScript extension discovery and built-in extensions.
    #[arg(long)]
    pub(crate) no_extensions: bool,

    /// Disable configured MCP servers for this run.
    #[arg(long)]
    pub(crate) no_mcp: bool,

    /// Disable every tool for this run.
    #[arg(long)]
    pub(crate) no_tools: bool,

    /// Comma-separated allowlist of tool names to enable for this run.
    #[arg(
        short = 't',
        long = "tools",
        value_name = "TOOLS",
        value_delimiter = ','
    )]
    pub(crate) tools: Option<Vec<String>>,

    /// Disable startup network operations.
    #[arg(long)]
    pub(crate) offline: bool,

    /// Load skills from a Markdown file or directory. May be repeated.
    #[arg(long = "skill", value_name = "PATH")]
    pub(crate) skills: Vec<String>,

    /// Disable automatic skill discovery and loading.
    #[arg(long)]
    pub(crate) no_skills: bool,

    /// Load prompt templates from a Markdown file or directory. May be repeated.
    #[arg(long = "prompt-template", value_name = "PATH")]
    pub(crate) prompt_templates: Vec<String>,

    /// Disable automatic prompt template discovery and loading.
    #[arg(long)]
    pub(crate) no_prompt_templates: bool,

    /// Trust project-local settings and resources without prompting.
    #[arg(short = 'a', long, conflicts_with = "no_approve", global = true)]
    pub(crate) approve: bool,

    /// Do not trust project-local settings or resources.
    #[arg(long, conflicts_with = "approve", global = true)]
    pub(crate) no_approve: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputMode {
    Text,
    Json,
    Rpc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ThinkingLevelArg {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl From<ThinkingLevelArg> for pi_core::ThinkingLevel {
    fn from(value: ThinkingLevelArg) -> Self {
        match value {
            ThinkingLevelArg::Off => Self::Off,
            ThinkingLevelArg::Minimal => Self::Minimal,
            ThinkingLevelArg::Low => Self::Low,
            ThinkingLevelArg::Medium => Self::Medium,
            ThinkingLevelArg::High => Self::High,
            ThinkingLevelArg::Xhigh => Self::XHigh,
            ThinkingLevelArg::Max => Self::Max,
        }
    }
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum CliCommand {
    /// Configure and inspect MCP servers without starting a session.
    #[command(disable_help_flag = true)]
    Mcp {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
    /// Inspect runtime health, native ABI compatibility, storage, auth readiness, and recent error spans.
    Doctor {
        /// Render the diagnostic report as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Maintain the Hermes-managed skill library.
    Curator {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Create, package, publish, install and manage native plugins.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// Install and configure a JavaScript extension package.
    Install {
        source: String,
        /// Store the package in the current project's .pi directory.
        #[arg(short = 'l', long = "local")]
        local: bool,
    },
    /// Remove a configured JavaScript extension package.
    #[command(alias = "uninstall")]
    Remove {
        source: String,
        /// Remove the package from the current project's .pi directory.
        #[arg(short = 'l', long = "local")]
        local: bool,
    },
    /// List configured JavaScript extension packages.
    List,
    /// Update configured JavaScript extension packages.
    Update {
        /// Update the configured package matching this source.
        source: Option<String>,
        /// Update every configured extension package.
        #[arg(long)]
        extensions: bool,
        /// Update one configured extension package.
        #[arg(long = "extension", value_name = "SOURCE")]
        extension: Option<String>,
        /// Request a pi-rs self-update (not yet implemented).
        #[arg(long = "self")]
        self_update: bool,
        /// Request a model catalog refresh (not handled by the JS package manager).
        #[arg(long)]
        models: bool,
        /// Request all update targets (not yet implemented).
        #[arg(long)]
        all: bool,
        /// Force a self-update check. Has no effect on extension updates.
        #[arg(long)]
        force: bool,
    },
    /// Manage the single-owner Always-On background daemon (`daemon.sock`).
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Approve a deferred unattended daemon tool call and resume its sleeping session.
    Approve {
        /// Identifier of the pending approval (`PendingApproval.approval_id`).
        approval_id: String,
        /// Also persist the suggested safe rule into global `settings.json` `permissions.allow`.
        #[arg(long, alias = "remember")]
        session: bool,
        /// Render the approval resolution as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Reject a deferred unattended daemon tool call and resume its sleeping session.
    Reject {
        /// Identifier of the pending approval (`PendingApproval.approval_id`).
        approval_id: String,
        /// Optional rejection reason forwarded to the resumed session.
        #[arg(long)]
        reason: Option<String>,
        /// Dismiss the approval as rejected without waking the sleeping session.
        #[arg(long)]
        silent: bool,
        /// Render the rejection resolution as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Attach a lightweight console to a background daemon session or take over its worktree locally.
    Attach {
        /// Session ID, ID prefix, `latest`, or `<channel>:<conversation>[:<thread>]`. Omit to pick interactively.
        #[arg(value_name = "SESSION_OR_THREAD")]
        target: Option<String>,
        /// Release the daemon session lease and resume the session locally in-process inside its worktree.
        #[arg(long)]
        takeover: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Spawn a detached background `pi daemon run` supervisor and wait for `daemon.sock` readiness.
    Start {
        /// Optional loopback bind address for the built-in `local-webhook` channel (e.g. `127.0.0.1:0`).
        #[arg(long, env = "PI_DAEMON_WEBHOOK_ADDR")]
        webhook_addr: Option<std::net::SocketAddr>,
        /// Optional Bearer token enabling the built-in `local-webhook` channel.
        #[arg(long, env = "PI_DAEMON_WEBHOOK_SECRET", hide_env_values = true)]
        webhook_secret: Option<String>,
        /// Override in-memory session idle eviction TTL in milliseconds (default: 300000 = 5m).
        #[arg(long, env = "PI_DAEMON_IDLE_TTL_MS")]
        idle_ttl_ms: Option<u64>,
        /// Owner permission mode (`default`, `accept-edits`, `auto`, `plan`, `dont-ask`, or `bypass`). Defaults to `settings.json` `permissions.defaultMode` or `auto`.
        #[arg(long, env = "PI_DAEMON_PERMISSION_MODE")]
        permission_mode: Option<String>,
        /// Render startup status as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the daemon supervisor and `daemon.sock` IPC loop in the foreground.
    Run {
        /// Disable crash-restart supervision and run a single worker attempt directly.
        #[arg(long)]
        no_supervisor: bool,
        /// Optional loopback bind address for the built-in `local-webhook` channel (e.g. `127.0.0.1:0`).
        #[arg(long, env = "PI_DAEMON_WEBHOOK_ADDR")]
        webhook_addr: Option<std::net::SocketAddr>,
        /// Optional Bearer token enabling the built-in `local-webhook` channel.
        #[arg(long, env = "PI_DAEMON_WEBHOOK_SECRET", hide_env_values = true)]
        webhook_secret: Option<String>,
        /// Override in-memory session idle eviction TTL in milliseconds (default: 300000 = 5m).
        #[arg(long, env = "PI_DAEMON_IDLE_TTL_MS")]
        idle_ttl_ms: Option<u64>,
        /// Owner permission mode (`default`, `accept-edits`, `auto`, `plan`, `dont-ask`, or `bypass`). Defaults to `settings.json` `permissions.defaultMode` or `auto`.
        #[arg(long, env = "PI_DAEMON_PERMISSION_MODE")]
        permission_mode: Option<String>,
    },
    /// Query health, queue depths, active channels, pending approvals, and cached sessions over `daemon.sock`.
    Status {
        /// Render status as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Gracefully drain and stop the running daemon over `daemon.sock`.
    Stop {
        /// Render stop confirmation as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Atomically reload `ChannelPlugin` generations over `daemon.sock` without dropping active sessions.
    Reload {
        /// Render reload report as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Issue a 6-digit owner pairing code, list pairings, or allowlist a shared Oncall group.
    Pair {
        /// Channel identifier (e.g. `feishu`, `local-webhook`). Omit with `--list` to inspect pairings.
        channel_id: Option<String>,
        /// List existing owner pairings and allowlisted Oncall groups without issuing a code.
        #[arg(long)]
        list: bool,
        /// Allowlist a group conversation ID for shared read-only Guest Oncall access.
        #[arg(long, value_name = "CONVERSATION_ID", requires = "workspace")]
        oncall_group: Option<String>,
        /// Workspace preset name bound to `--oncall-group`.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,
        /// Render pairing output as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Adopt an existing local Pi v4 session onto an external touchpoint thread.
    Handoff {
        /// Session ID or `.jsonl` file path to adopt.
        session: String,
        /// Target thread (`<channel>:<conversation>[:<thread>]`).
        #[arg(long = "to", alias = "thread", value_name = "THREAD")]
        to: Option<String>,
        /// Positional target thread (`<channel>:<conversation>[:<thread>]`) when `--to` is omitted.
        target_thread: Option<String>,
        /// Render handoff report as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List or prune daemon-managed isolated Git worktrees.
    Worktree {
        #[command(subcommand)]
        command: Option<DaemonWorktreeCommand>,
        /// Render worktree list as machine-readable JSON when no subcommand is given.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum DaemonWorktreeCommand {
    /// List active daemon-managed Git worktrees.
    List {
        /// Render worktrees as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove clean idle daemon-managed Git worktrees while preserving dirty or unmerged branches.
    Prune {
        /// Minimum idle age in hours before pruning clean worktrees (default: 24).
        #[arg(long, default_value_t = 24)]
        max_idle_hours: u64,
        /// Exact minimum idle age in milliseconds (overrides `--max-idle-hours` when set).
        #[arg(long)]
        max_idle_ms: Option<i64>,
        /// Render pruned worktrees as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum AuthCommand {
    /// Check the selected provider, model, or configured default without sending a model request.
    Check {
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        json: bool,
        /// Include the resolved credential in the output.
        #[arg(long)]
        credentials: bool,
        /// Inspect stored OAuth credentials without refreshing them.
        #[arg(long)]
        no_refresh: bool,
    },
    /// Store an API key or an existing OAuth access token.
    Login {
        /// Provider ID. Omit it to select from built-in and models.json providers.
        provider: Option<String>,
        /// Store an API key. When omitted, the secret is prompted without echo.
        #[arg(long, conflicts_with = "oauth_token")]
        api_key: bool,
        /// Run the provider's browser/device OAuth flow.
        #[arg(long, conflicts_with_all = ["api_key", "oauth_token", "token"])]
        oauth: bool,
        /// Store an existing OAuth access token. Currently supported by anthropic.
        #[arg(long, conflicts_with_all = ["api_key", "oauth"])]
        oauth_token: bool,
        /// Secret value. Prefer the hidden prompt to avoid shell history and process listings.
        #[arg(long, hide = true)]
        token: Option<String>,
        /// OAuth refresh token, retained for future automatic refresh support.
        #[arg(long, hide = true, requires = "oauth_token")]
        refresh_token: Option<String>,
        /// OAuth expiry as Unix epoch milliseconds.
        #[arg(long, requires = "oauth_token")]
        expires: Option<f64>,
    },
    /// Remove a stored provider credential.
    Logout { provider: String },
    /// Show configured credential types without printing secrets.
    Status { provider: Option<String> },
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum PluginCommand {
    /// Create a native plugin crate and release workflow.
    New {
        path: PathBuf,
        /// Plugin/crate name (defaults to the destination directory name).
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "plugin")]
        kind: pi_plugin_manager::authoring::PluginKind,
        /// Local pi-rs checkout or pi-plugin crate.
        #[arg(long, conflicts_with = "sdk_rev")]
        sdk: Option<PathBuf>,
        /// Exact SDK commit; defaults to the commit used to build this host.
        #[arg(long)]
        sdk_rev: Option<String>,
    },
    /// Build and verify a native plugin for this host's target.
    Package {
        #[arg(long, default_value = "Cargo.toml")]
        manifest_path: PathBuf,
        #[arg(short, long, default_value = "dist")]
        output: PathBuf,
        /// Cargo compilation cache, separate from the release output.
        #[arg(long)]
        target_dir: Option<PathBuf>,
        /// Require the existing Cargo.lock without updating dependency resolution.
        #[arg(long)]
        locked: bool,
        /// Build with the dev profile (release is the default).
        #[arg(long)]
        debug: bool,
    },
    /// Verify all checksums and this host's native binary compatibility.
    Verify {
        #[arg(default_value = "dist")]
        path: PathBuf,
        /// Only check bundle structure and checksums; do not load native code.
        #[arg(long)]
        integrity_only: bool,
    },
    /// Merge release bundles produced on separate native runners.
    Merge {
        #[arg(required = true, num_args = 1..)]
        bundles: Vec<PathBuf>,
        #[arg(short, long, default_value = "release")]
        output: PathBuf,
    },
    /// Publish a verified release through an authenticated GitHub CLI.
    Publish {
        #[command(subcommand)]
        destination: PluginPublishCommand,
    },
    /// Print a static registry JSON fragment for a verified local bundle.
    RegistryEntry {
        #[arg(default_value = "dist")]
        bundle: PathBuf,
        #[arg(long)]
        manifest_url: String,
    },
    /// Resolve, verify, and install a native plugin package.
    Install {
        /// Local package path, release manifest URL, GitHub release, or registry source.
        source: String,
        /// Install into the current project's .pi directory.
        #[arg(short = 'l', long = "local")]
        local: bool,
        /// Semver requirement applied to the requested plugin.
        #[arg(long)]
        version: Option<String>,
        /// Static registry index URL; also read from PI_PLUGIN_REGISTRY.
        #[arg(long, env = "PI_PLUGIN_REGISTRY")]
        registry: Option<String>,
    },
    /// List plugins recorded in plugins.lock.
    List {
        /// List the current project's plugins instead of global plugins.
        #[arg(short = 'l', long = "local")]
        local: bool,
    },
    /// Reconcile plugins.json into plugins.lock and the local package store.
    Sync {
        /// Reconcile the current project's plugins instead of global plugins.
        #[arg(short = 'l', long = "local")]
        local: bool,
        /// Static registry index URL; also read from PI_PLUGIN_REGISTRY.
        #[arg(long, env = "PI_PLUGIN_REGISTRY")]
        registry: Option<String>,
    },
    /// Remove an installed plugin.
    Remove {
        id: String,
        /// Remove from the current project's .pi directory.
        #[arg(short = 'l', long = "local")]
        local: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum PluginPublishCommand {
    Github {
        #[arg(long, default_value = "dist")]
        bundle: PathBuf,
        #[arg(long)]
        repo: String,
        /// Existing vX.Y.Z tag matching the plugin version.
        #[arg(long)]
        tag: String,
        /// Leave the release as a draft after uploading.
        #[arg(long)]
        draft: bool,
    },
}

impl Cli {
    pub(crate) fn acp_options(&self, sessions_dir: PathBuf) -> pi_acp::AcpOptions {
        let options = pi_acp::AcpOptions::new(std::sync::Arc::new(
            pi_session_jsonl::JsonlSessionRepo::new(sessions_dir),
        ));
        if self.acp_permissions {
            options.request_tool_permissions(std::time::Duration::from_secs(
                self.acp_permission_timeout,
            ))
        } else {
            options
        }
    }

    pub(crate) fn parse_pi() -> Self {
        Self::parse_from(std::env::args_os().map(normalize_pi_arg))
    }

    pub(crate) fn try_parse_pi_from(arguments: Vec<String>) -> Result<Self, clap::Error> {
        Self::try_parse_from(
            std::iter::once(OsString::from("pi"))
                .chain(arguments.into_iter().map(OsString::from))
                .map(normalize_pi_arg),
        )
    }

    pub(crate) fn fullscreen_enabled(&self) -> bool {
        self.fullscreen || !self.no_fullscreen
    }
}

fn normalize_pi_arg(argument: OsString) -> OsString {
    if argument == "-na" {
        OsString::from("--no-approve")
    } else if argument == "-ne" {
        OsString::from("--no-extensions")
    } else if argument == "-np" {
        OsString::from("--no-prompt-templates")
    } else if argument == "-ns" {
        OsString::from("--no-skills")
    } else if argument == "-nt" {
        OsString::from("--no-tools")
    } else {
        argument
    }
}

struct BuiltinFlagSchema {
    subcommands: BTreeSet<String>,
    long_options: BTreeSet<String>,
    long_value_options: BTreeSet<String>,
    short_value_options: BTreeSet<String>,
}

impl BuiltinFlagSchema {
    fn global() -> &'static Self {
        static SCHEMA: OnceLock<BuiltinFlagSchema> = OnceLock::new();
        SCHEMA.get_or_init(Self::from_clap)
    }

    fn from_clap() -> Self {
        let command = Cli::command();
        let mut subcommands = BTreeSet::new();
        for sub in command.get_subcommands() {
            subcommands.insert(sub.get_name().to_string());
            for alias in sub.get_all_aliases() {
                subcommands.insert(alias.to_string());
            }
        }
        let mut long_options = BTreeSet::from(["help".to_string(), "version".to_string()]);
        let mut long_value_options = BTreeSet::new();
        let mut short_value_options = BTreeSet::new();
        for arg in command.get_arguments() {
            let takes_values = arg.get_action().takes_values();
            if let Some(long) = arg.get_long() {
                long_options.insert(long.to_string());
                if takes_values {
                    long_value_options.insert(long.to_string());
                }
            }
            for alias in arg.get_all_aliases().into_iter().flatten() {
                long_options.insert(alias.to_string());
                if takes_values {
                    long_value_options.insert(alias.to_string());
                }
            }
            if takes_values {
                if let Some(short) = arg.get_short() {
                    short_value_options.insert(format!("-{short}"));
                }
                for alias in arg.get_all_short_aliases().into_iter().flatten() {
                    short_value_options.insert(format!("-{alias}"));
                }
            }
        }
        Self {
            subcommands,
            long_options,
            long_value_options,
            short_value_options,
        }
    }
}

/// Extracts unknown `--extension-flag` arguments registered by JS/TS extensions while
/// preserving every built-in option, value-bearing flag, and subcommand derived from [`Cli`].
pub(crate) fn split_extension_flags(
    arguments: Vec<String>,
) -> (Vec<String>, BTreeMap<String, serde_json::Value>) {
    let schema = BuiltinFlagSchema::global();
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
            consumes_next = !has_value && schema.long_value_options.contains(name);
            return None;
        }
        if schema.short_value_options.contains(argument.as_str()) {
            consumes_next = true;
            return None;
        }
        if argument.starts_with('-') {
            return None;
        }
        // MCP, doctor, and daemon control commands carry their own `--json` flag that belongs to
        // the subcommand parser, not top-level prompt output mode.
        let json_bearing_subcommand = matches!(
            argument.as_str(),
            "mcp" | "doctor" | "daemon" | "approve" | "reject"
        ) && !arguments[..index]
            .iter()
            .any(|arg| matches!(arg.as_str(), "-p" | "--print" | "--json"));
        Some(json_bearing_subcommand || (!forces_prompt && schema.subcommands.contains(argument)))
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
            consumes_next = schema.short_value_options.contains(argument.as_str());
            if !argument.starts_with('-') {
                positional_only = true;
            }
            cli_arguments.push(argument);
            continue;
        };
        let (name, explicit) = long
            .split_once('=')
            .map_or((long, None), |(name, value)| (name, Some(value)));
        if schema.long_options.contains(name) {
            consumes_next = explicit.is_none() && schema.long_value_options.contains(name);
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::PathBuf;

    use clap::{CommandFactory, Parser};
    use serde_json::json;

    use super::{
        AuthCommand, Cli, CliCommand, OutputMode, PluginCommand, normalize_pi_arg,
        split_extension_flags,
    };

    #[test]
    fn help_never_renders_the_api_key_value() {
        let help = Cli::command().render_long_help().to_string();
        if let Ok(secret) = std::env::var("OPENAI_API_KEY")
            && !secret.is_empty()
        {
            assert!(!help.contains(&secret));
        }
        assert!(help.contains("OPENAI_API_KEY"));
    }

    #[test]
    fn no_session_is_a_builtin_rpc_option() {
        let cli = Cli::try_parse_from(["pi", "--mode", "rpc", "--no-session"])
            .expect("Pi model discovery uses an ephemeral RPC session");
        assert!(cli.no_session);
        assert_eq!(cli.mode, Some(OutputMode::Rpc));
        let cli =
            Cli::try_parse_from(["pi", "--no-session", "--session", "existing.jsonl"]).unwrap();
        assert!(cli.no_session);
        assert_eq!(
            cli.session.as_deref(),
            Some(std::path::Path::new("existing.jsonl"))
        );
        let cli = Cli::try_parse_from(["pi", "--no-session", "--session-id", "probe-id"]).unwrap();
        assert_eq!(cli.session_id.as_deref(), Some("probe-id"));
    }

    #[test]
    fn fullscreen_is_default_and_can_be_disabled_explicitly() {
        assert!(Cli::try_parse_from(["pi"]).unwrap().fullscreen_enabled());
        assert!(
            Cli::try_parse_from(["pi", "--fullscreen"])
                .unwrap()
                .fullscreen_enabled()
        );
        assert!(
            !Cli::try_parse_from(["pi", "--no-fullscreen"])
                .unwrap()
                .fullscreen_enabled()
        );
    }

    #[test]
    fn mcp_preserves_management_arguments_without_becoming_a_prompt() {
        let help = Cli::try_parse_from(["pi", "mcp", "--help"]).unwrap();
        assert!(
            matches!(help.command, Some(CliCommand::Mcp { arguments }) if arguments == ["--help"])
        );
        let add = Cli::try_parse_from([
            "pi", "mcp", "add", "files", "--env", "A=1", "--", "npx", "-y", "server",
        ])
        .unwrap();
        assert!(matches!(
            add.command,
            Some(CliCommand::Mcp { arguments })
                if arguments == ["add", "files", "--env", "A=1", "--", "npx", "-y", "server"]
        ));
        assert!(add.prompt.is_empty());
        let list = Cli::try_parse_from(["pi", "mcp", "list", "--json"]).unwrap();
        assert!(matches!(
            list.command,
            Some(CliCommand::Mcp { arguments }) if arguments == ["list", "--json"]
        ));
    }

    #[test]
    fn curator_preserves_maintenance_flags_as_subcommand_arguments() {
        let scoped =
            Cli::try_parse_from(["pi", "curator", "run", "--scope", "project", "--dry-run"])
                .unwrap();
        assert!(
            matches!(scoped.command, Some(CliCommand::Curator { arguments }) if arguments == ["run", "--scope", "project", "--dry-run"])
        );
        let cli =
            Cli::try_parse_from(["pi", "curator", "run", "--dry-run", "--consolidate"]).unwrap();
        assert!(
            matches!(cli.command, Some(CliCommand::Curator { arguments })
            if arguments == ["run", "--dry-run", "--consolidate"])
        );
        let cli =
            Cli::try_parse_from(["pi", "curator", "rollback", "--id", "snapshot-123"]).unwrap();
        assert!(
            matches!(cli.command, Some(CliCommand::Curator { arguments })
            if arguments == ["rollback", "--id", "snapshot-123"])
        );
    }

    #[test]
    fn acp_is_a_dedicated_stdio_mode() {
        assert!(Cli::try_parse_from(["pi", "--acp"]).unwrap().acp);
        assert!(Cli::try_parse_from(["pi", "--acp", "--print", "hello"]).is_err());
        assert!(Cli::try_parse_from(["pi", "--acp", "--mode", "rpc"]).is_err());
        assert!(Cli::try_parse_from(["pi", "--acp", "--session", "old.jsonl"]).is_err());
        assert!(Cli::try_parse_from(["pi", "--acp", "hello"]).is_err());
    }

    #[test]
    fn acp_permission_flags_reach_the_server_and_require_acp_mode() {
        let plain = Cli::try_parse_from(["pi", "--acp"]).unwrap();
        assert_eq!(
            plain
                .acp_options(PathBuf::from("sessions"))
                .tool_permission_timeout,
            None
        );
        let enabled = Cli::try_parse_from([
            "pi",
            "--acp",
            "--acp-permissions",
            "--acp-permission-timeout",
            "42",
        ])
        .unwrap();
        assert_eq!(
            enabled
                .acp_options(PathBuf::from("sessions"))
                .tool_permission_timeout,
            Some(std::time::Duration::from_secs(42))
        );
        assert!(Cli::try_parse_from(["pi", "--acp-permissions"]).is_err());
        assert!(Cli::try_parse_from(["pi", "--acp", "--acp-permission-timeout", "42"]).is_err());
        assert!(
            Cli::try_parse_from([
                "pi",
                "--acp",
                "--acp-permissions",
                "--acp-permission-timeout",
                "0"
            ])
            .is_err()
        );
    }

    #[test]
    fn botmux_session_identity_and_name_flags_match_pi() {
        let parsed = Cli::try_parse_from([
            "pi",
            "--session-id",
            "018f4f7c-example",
            "--name",
            "BotMux task",
        ])
        .unwrap();
        assert_eq!(parsed.session_id.as_deref(), Some("018f4f7c-example"));
        assert_eq!(parsed.name.as_deref(), Some("BotMux task"));
        assert_eq!(
            Cli::try_parse_from(["pi", "-n", "short"])
                .unwrap()
                .name
                .as_deref(),
            Some("short")
        );
        assert!(
            Cli::try_parse_from(["pi", "--session", "old.jsonl", "--session-id", "new-id"])
                .is_err()
        );
    }

    #[test]
    fn explicit_trust_flags_are_mutually_exclusive() {
        assert!(Cli::try_parse_from(["pi", "--approve", "--no-approve"]).is_err());
        assert!(Cli::try_parse_from(["pi", "-a"]).unwrap().approve);
        assert!(
            Cli::try_parse_from(["pi", "--no-approve"])
                .unwrap()
                .no_approve
        );
        assert_eq!(normalize_pi_arg(OsString::from("-na")), "--no-approve");
    }

    #[test]
    fn native_plugin_paths_preserve_cli_order() {
        let cli = Cli::try_parse_from([
            "pi",
            "--plugin",
            "first/pi-plugin.toml",
            "--plugin",
            "second/plugin.dylib",
        ])
        .unwrap();
        assert_eq!(
            cli.native_plugins,
            [
                PathBuf::from("first/pi-plugin.toml"),
                PathBuf::from("second/plugin.dylib")
            ]
        );
    }

    #[test]
    fn native_author_commands_parse_without_becoming_prompts() {
        let new = Cli::try_parse_from([
            "pi", "plugin", "new", "hello", "--kind", "provider", "--sdk", "/sdk",
        ])
        .unwrap();
        assert!(matches!(
            new.command,
            Some(CliCommand::Plugin {
                command: PluginCommand::New {
                    kind: pi_plugin_manager::authoring::PluginKind::Provider,
                    ..
                }
            })
        ));
        assert!(new.prompt.is_empty());
        for args in [
            vec![
                "pi",
                "plugin",
                "package",
                "--locked",
                "--output",
                "dist-next",
            ],
            vec!["pi", "plugin", "verify", "dist", "--integrity-only"],
            vec![
                "pi", "plugin", "merge", "mac", "linux", "--output", "release",
            ],
            vec![
                "pi",
                "plugin",
                "publish",
                "github",
                "--repo",
                "owner/repo",
                "--tag",
                "v1.0.0",
                "--draft",
            ],
            vec![
                "pi",
                "plugin",
                "registry-entry",
                "dist",
                "--manifest-url",
                "https://example.com/release.json",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.command, Some(CliCommand::Plugin { .. })));
            assert!(cli.prompt.is_empty());
        }
        assert!(
            Cli::try_parse_from(["pi", "plugin", "new", "hello", "--kind", "unknown"]).is_err()
        );
        assert!(
            Cli::try_parse_from([
                "pi",
                "plugin",
                "new",
                "hello",
                "--sdk",
                "/sdk",
                "--sdk-rev",
                "abc"
            ])
            .is_err()
        );
    }

    #[test]
    fn javascript_extension_paths_and_discovery_flags_match_pi_cli_shape() {
        let cli = Cli::try_parse_from([
            "pi",
            "-e",
            "first.ts",
            "--extension",
            "npm:example-extension@1.0.0",
            "--no-extensions",
        ])
        .unwrap();

        assert_eq!(
            cli.extensions,
            [
                "first.ts".to_string(),
                "npm:example-extension@1.0.0".to_string()
            ]
        );
        assert!(cli.no_extensions);
        assert_eq!(normalize_pi_arg(OsString::from("-ne")), "--no-extensions");
    }

    #[test]
    fn auth_check_accepts_sikemux_probe() {
        let result = Cli::try_parse_from(["pi", "auth", "check", "--json"]);
        assert!(result.is_ok(), "Sikemux auth probe must parse: {result:?}");
    }

    #[test]
    fn auth_commands_parse_without_becoming_prompts() {
        let login = Cli::try_parse_from([
            "pi",
            "auth",
            "login",
            "anthropic",
            "--oauth-token",
            "--refresh-token",
            "refresh",
            "--expires",
            "123",
        ])
        .unwrap();
        assert!(matches!(
            login.command,
            Some(CliCommand::Auth {
                command: AuthCommand::Login {
                    ref provider,
                    oauth: false,
                    oauth_token: true,
                    ref refresh_token,
                    expires: Some(123.0),
                    ..
                }
            }) if provider.as_deref() == Some("anthropic") && refresh_token.as_deref() == Some("refresh")
        ));
        assert!(login.prompt.is_empty());

        let logout = Cli::try_parse_from(["pi", "auth", "logout", "xai"]).unwrap();
        assert!(matches!(
            logout.command,
            Some(CliCommand::Auth {
                command: AuthCommand::Logout { ref provider }
            }) if provider == "xai"
        ));
    }

    #[test]
    fn native_plugin_package_commands_parse_without_becoming_prompts() {
        let cli = Cli::try_parse_from([
            "pi",
            "plugin",
            "install",
            "registry:frontend-check@^1",
            "--registry",
            "https://plugins.example/index.json",
            "--local",
            "--approve",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(CliCommand::Plugin {
                command: PluginCommand::Install {
                    local: true,
                    registry: Some(ref registry),
                    ..
                }
            }) if registry == "https://plugins.example/index.json"
        ));
        assert!(cli.approve);
        assert!(cli.prompt.is_empty());
    }

    #[test]
    fn javascript_package_commands_match_pi_cli_shape() {
        let install =
            Cli::try_parse_from(["pi", "install", "npm:example@^1", "--local", "--approve"])
                .unwrap();
        assert!(matches!(
            install.command,
            Some(CliCommand::Install {
                ref source,
                local: true
            }) if source == "npm:example@^1"
        ));
        assert!(install.prompt.is_empty());

        let remove = Cli::try_parse_from(["pi", "uninstall", "npm:example"]).unwrap();
        assert!(matches!(remove.command, Some(CliCommand::Remove { .. })));

        let update = Cli::try_parse_from([
            "pi",
            "update",
            "--extension",
            "git:github.com/example/pi-extension",
        ])
        .unwrap();
        assert!(matches!(
            update.command,
            Some(CliCommand::Update {
                extension: Some(ref source),
                ..
            }) if source == "git:github.com/example/pi-extension"
        ));

        let list = Cli::try_parse_from(["pi", "list", "--no-approve"]).unwrap();
        assert!(matches!(list.command, Some(CliCommand::List)));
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
                Some(CliCommand::Mcp { .. })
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
    fn node_adapter_preserves_tools_allowlist_and_doctor_subcommand() {
        for tools_args in [
            vec!["--fixture-enabled", "--tools", "read,grep", "inspect"],
            vec!["--fixture-enabled", "--tools=read,grep", "inspect"],
            vec!["--fixture-enabled", "-t", "read,grep", "inspect"],
        ] {
            let input = tools_args.into_iter().map(String::from).collect();
            let (arguments, values) = split_extension_flags(input);
            assert_eq!(
                values,
                BTreeMap::from([("fixture-enabled".into(), json!(true))])
            );
            let parsed = Cli::try_parse_pi_from(arguments).unwrap();
            assert_eq!(
                parsed.tools,
                Some(vec!["read".to_string(), "grep".to_string()])
            );
            assert_eq!(parsed.prompt, ["inspect"]);
        }

        for doctor_args in [
            vec!["doctor", "--json"],
            vec!["--cwd", ".", "doctor", "--json"],
        ] {
            let input = doctor_args
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            let (arguments, values) = split_extension_flags(input.clone());
            assert_eq!(arguments, input);
            assert!(values.is_empty());
            assert!(matches!(
                Cli::try_parse_pi_from(arguments).unwrap().command,
                Some(CliCommand::Doctor { json: true })
            ));
        }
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
    fn prompt_template_flags_and_np_alias_parse_and_survive_extension_flag_splitting() {
        let input = [
            "--mode",
            "rpc",
            "-np",
            "--prompt-template",
            "install",
            "--prompt-template=templates with spaces/review.md",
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
        assert!(cli.no_prompt_templates);
        assert_eq!(
            cli.prompt_templates,
            ["install", "templates with spaces/review.md"]
        );
        assert!(cli.prompt.is_empty());

        let long_flag = Cli::try_parse_pi_from(vec!["--no-prompt-templates".into()]).unwrap();
        assert!(long_flag.no_prompt_templates);
        assert!(Cli::try_parse_pi_from(vec!["--prompt-template".into()]).is_err());
    }

    #[test]
    fn skill_flags_and_ns_alias_parse_and_survive_extension_flag_splitting() {
        let input = [
            "--mode",
            "rpc",
            "-ns",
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
        assert!(cli.no_skills);
        assert_eq!(cli.skills, ["install", "library with spaces/SKILL.md"]);
        assert!(cli.prompt.is_empty());

        let long_flag = Cli::try_parse_pi_from(vec!["--no-skills".into()]).unwrap();
        assert!(long_flag.no_skills);
    }
}
