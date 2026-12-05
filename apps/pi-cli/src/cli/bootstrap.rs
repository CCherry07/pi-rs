use std::path::PathBuf;

use pi_js_package_manager::PackageManager as JsPackageManager;
use pi_session::{ExactSessionIdResolution, JsonlSessionRepo, SessionStore};
use pi_settings::SettingsManager;

use super::Cli;

pub(crate) type AppConfig = pi_coding::Config;

pub(crate) struct PreparedSessionLaunch {
    pub(crate) startup_name: Option<String>,
    pub(crate) create_session_id: Option<String>,
    pub(crate) resumed_store: Option<SessionStore>,
}

pub(crate) fn resolve_app_config(cli: &Cli) -> Result<AppConfig, String> {
    let agent_dir = cli
        .agent_dir
        .clone()
        .or_else(pi_coding::default_agent_dir)
        .ok_or_else(|| "cannot determine agent directory; pass --agent-dir".to_string())?;
    let workspace_preset = cli
        .workspace
        .as_deref()
        .map(str::trim)
        .map(|name| {
            (!name.is_empty())
                .then(|| name.to_string())
                .ok_or_else(|| "--workspace requires a non-empty preset name".to_string())
        })
        .transpose()?;
    let cwd = match (&cli.cwd, &workspace_preset) {
        (Some(explicit_cwd), _) => std::fs::canonicalize(explicit_cwd)
            .map_err(|error| format!("cannot access cwd {}: {error}", explicit_cwd.display()))?,
        (None, Some(preset_name)) => {
            pi_coding::resolve_workspace_preset_cwd(&agent_dir, preset_name)?
        }
        (None, None) => {
            std::fs::canonicalize(".").map_err(|error| format!("cannot access cwd .: {error}"))?
        }
    };
    let mut additional_dirs = Vec::with_capacity(cli.additional_dirs.len());
    for dir in &cli.additional_dirs {
        let candidate = if dir.is_absolute() {
            dir.clone()
        } else {
            cwd.join(dir)
        };
        let resolved = std::fs::canonicalize(&candidate)
            .map_err(|error| format!("cannot access --add-dir {}: {error}", dir.display()))?;
        if !resolved.is_dir() {
            return Err(format!("--add-dir is not a directory: {}", dir.display()));
        }
        additional_dirs.push(resolved);
    }
    let mut config = AppConfig::new(cwd, agent_dir);
    config.workspace_preset = workspace_preset;
    config.additional_dirs = additional_dirs;
    if let Some(session_path) = &cli.session {
        config.session_path.clone_from(session_path);
    }
    config.apply_session_dir_setting(cli.session_dir.as_deref(), cli.session.is_some());
    config.model = cli.model.clone().filter(|model| !model.trim().is_empty());
    config.thinking = cli.thinking.map(Into::into);
    config.base_url.clone_from(&cli.base_url);
    config.requested_provider = cli
        .provider
        .clone()
        .filter(|provider| !provider.trim().is_empty());
    config.provider = config
        .requested_provider
        .clone()
        .unwrap_or_else(|| "openai-compatible".to_string());
    config.api_key = cli
        .api_key
        .clone()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| {
            (config.provider == "openai-compatible")
                .then(|| std::env::var("OPENAI_API_KEY").ok())
                .flatten()
                .filter(|key| !key.trim().is_empty())
        });
    config.trust_override = cli
        .approve
        .then_some(true)
        .or(cli.no_approve.then_some(false));
    config.native_plugins.clone_from(&cli.native_plugins);
    config.extensions.clone_from(&cli.extensions);
    config.discover_extensions = !cli.no_extensions;
    // MCP is a built-in extension in the Pi product. Explicit -e sources remain
    // independent when automatic/built-in extensions are disabled.
    config.load_mcp_config = !cli.no_mcp && !cli.no_extensions;
    config.disable_tools = cli.no_tools;
    config.selected_tools = cli.tools.as_ref().map(|tools| {
        tools
            .iter()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect()
    });
    config.offline = cli.offline
        || std::env::var("PI_OFFLINE").is_ok_and(|value| {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        });
    config.set_skill_paths(cli.skills.iter().cloned());
    Ok(config)
}

pub(crate) fn prepare_session_launch(
    cli: &Cli,
    config: &mut AppConfig,
) -> Result<PreparedSessionLaunch, String> {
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
    Ok(PreparedSessionLaunch {
        startup_name,
        create_session_id,
        resumed_store,
    })
}

pub(crate) fn ensure_javascript_host_available(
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

pub(crate) fn javascript_host_required(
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use clap::Parser;
    use pi_settings::SettingsManager;
    use serde_json::json;

    use super::{ensure_javascript_host_available, resolve_app_config};
    use crate::cli::Cli;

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
    fn explicit_skills_resolve_from_startup_cwd() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(directory.path()).unwrap();
        let absolute = cwd.join("external/SKILL.md");
        let cli = Cli::try_parse_from([
            "pi",
            "--cwd",
            cwd.to_str().unwrap(),
            "--agent-dir",
            cwd.to_str().unwrap(),
            "--skill",
            "library with spaces",
            "--skill",
            absolute.to_str().unwrap(),
            "--skill",
            "~/skills",
        ])
        .unwrap();
        let config = resolve_app_config(&cli).unwrap();
        let home_skill = std::env::var_os("HOME").map_or_else(
            || cwd.join("~/skills"),
            |home| PathBuf::from(home).join("skills"),
        );
        assert_eq!(
            config.explicit_skill_paths,
            [cwd.join("library with spaces"), absolute, home_skill]
        );
    }

    #[test]
    fn acp_session_directory_is_independent_of_model_and_skill_root() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("investigation-sessions");
        let agent = directory.path().join("agent-resources");
        let cli = Cli::try_parse_from([
            "pi",
            "--acp",
            "--session-dir",
            sessions.to_str().unwrap(),
            "--agent-dir",
            agent.to_str().unwrap(),
            "--cwd",
            directory.path().to_str().unwrap(),
        ])
        .unwrap();
        let config = resolve_app_config(&cli).unwrap();
        assert_eq!(config.session_path.parent(), Some(sessions.as_path()));
        assert_eq!(config.agent_dir, agent);
        assert!(!sessions.exists());

        let cli = Cli::try_parse_from([
            "pi",
            "--session-dir",
            sessions.to_str().unwrap(),
            "--session",
            "explicit.jsonl",
            "--cwd",
            directory.path().to_str().unwrap(),
        ])
        .unwrap();
        assert_eq!(
            resolve_app_config(&cli).unwrap().session_path,
            PathBuf::from("explicit.jsonl")
        );
    }

    #[test]
    fn resolving_a_new_session_does_not_create_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        let session_path = directory.path().join("agent/sessions/new.jsonl");
        let parsed = cli(&[
            "--cwd",
            directory.path().to_str().unwrap(),
            "--agent-dir",
            directory.path().join("agent").to_str().unwrap(),
            "--session",
            session_path.to_str().unwrap(),
            "--base-url",
            "https://example.test/v1",
        ]);

        resolve_app_config(&parsed).unwrap();

        assert!(!session_path.parent().unwrap().exists());
    }

    #[test]
    fn session_dir_setting_rehomes_only_implicit_new_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "pi",
            "--cwd",
            directory.path().to_str().unwrap(),
            "--agent-dir",
            directory.path().join("agent").to_str().unwrap(),
        ])
        .unwrap();
        let mut config = resolve_app_config(&cli).unwrap();
        let original_name = config.session_path.file_name().unwrap().to_owned();

        config.apply_session_dir_setting(Some("custom-sessions"), false);

        assert_eq!(
            config.session_path,
            PathBuf::from("custom-sessions").join(original_name)
        );

        let explicit = directory.path().join("explicit.jsonl");
        config.session_path = explicit.clone();
        config.apply_session_dir_setting(Some("ignored"), true);
        assert_eq!(config.session_path, explicit);
    }

    #[test]
    fn mcp_disable_flags_preserve_explicit_javascript_extensions() {
        let no_mcp = Cli::try_parse_from(["pi", "--no-mcp", "-e", "explicit.ts"]).unwrap();
        let config = resolve_app_config(&no_mcp).unwrap();
        assert!(!config.load_mcp_config);
        assert!(config.discover_extensions);
        assert_eq!(config.extensions, ["explicit.ts"]);

        let no_extensions =
            Cli::try_parse_from(["pi", "--no-extensions", "-e", "explicit.ts"]).unwrap();
        let config = resolve_app_config(&no_extensions).unwrap();
        assert!(!config.load_mcp_config);
        assert!(!config.discover_extensions);
        assert_eq!(config.extensions, ["explicit.ts"]);
    }

    #[test]
    fn tools_flag_parses_comma_separated_allowlist() {
        let cli = Cli::try_parse_from(["pi", "--tools", "read,grep"]).unwrap();
        let config = resolve_app_config(&cli).unwrap();
        assert_eq!(
            config.selected_tools,
            Some(vec!["read".to_string(), "grep".to_string()])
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
        let config = resolve_app_config(&cli(&[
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

        let disabled = resolve_app_config(&cli(&[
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
    fn workspace_and_add_dir_flags_resolve_preset_cwd_and_extra_roots() {
        let root = tempfile::tempdir().unwrap();
        let root_canonical = fs::canonicalize(root.path()).unwrap();
        let agent_dir = root_canonical.join("agent");
        let service_dir = root_canonical.join("service");
        let extra_dir = root_canonical.join("extra");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(&service_dir).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();
        fs::write(
            agent_dir.join("workspace.json"),
            serde_json::to_vec(&json!({
                "workspaces": {
                    "svc": {
                        "cwd": service_dir,
                        "roots": []
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let parsed = cli(&[
            "--agent-dir",
            agent_dir.to_str().unwrap(),
            "--workspace",
            "svc",
            "--add-dir",
            "../extra",
        ]);
        let config = resolve_app_config(&parsed).unwrap();
        assert_eq!(config.cwd, service_dir);
        assert_eq!(config.workspace_preset.as_deref(), Some("svc"));
        assert_eq!(config.additional_dirs, vec![extra_dir]);
    }
}
