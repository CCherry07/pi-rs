use std::path::Path;

use pi_coding::{ProjectTrustEvaluation, ProjectTrustPromptRequest, ProjectTrustService};
use pi_js_package_manager::PackageManager as JsPackageManager;
use pi_js_plugin::{JsPluginHost, JsProjectTrustDecision, JsProjectTrustRequest};
use pi_settings::{SettingsContext, SettingsManager};
use tokio::sync::mpsc;

use super::{AppConfig, Cli};
use crate::modes::CliMode;
use crate::tui;

pub(crate) struct ResolvedProjectTrust {
    pub(crate) service: ProjectTrustService,
    pub(crate) requests: mpsc::UnboundedReceiver<ProjectTrustPromptRequest>,
    trusted: bool,
}

impl ResolvedProjectTrust {
    pub(crate) fn trusted(&self) -> bool {
        self.trusted
    }
}

/// Evaluates project trust without prompting or starting a session (used by `mcp` and `doctor`).
pub(crate) fn evaluate_noninteractive_project_trust(
    agent_dir: &Path,
    cwd: &Path,
    trust_override: Option<bool>,
    settings: &SettingsManager,
) -> Result<(ProjectTrustService, bool), String> {
    let default_trust = settings
        .load(&SettingsContext::new(cwd, false))
        .default_project_trust();
    let (service, _requests) =
        ProjectTrustService::new(agent_dir, trust_override, false, default_trust)
            .map_err(|error| error.to_string())?;
    let trusted = match service.evaluate(cwd).map_err(|error| error.to_string())? {
        ProjectTrustEvaluation::Known(trusted) => trusted,
        ProjectTrustEvaluation::Ask(_) => false,
    };
    Ok((service, trusted))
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
        .load(&config.settings_context(false))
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
        let js_packages = JsPackageManager::with_settings_context(
            config.javascript_resolve_request(false),
            settings.clone(),
            config.settings_context(false),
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
                        mode: CliMode::requested_presentation(cli, interactive),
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

#[cfg(test)]
mod tests {
    use std::fs;

    use pi_plugin::PresentationMode;
    use pi_settings::SettingsManager;

    use super::{evaluate_noninteractive_project_trust, resolve_project_trust_with_js_host};
    use crate::cli::{Cli, resolve_app_config};

    fn cli(arguments: &[&str]) -> Cli {
        Cli::try_parse_pi_from(
            arguments
                .iter()
                .map(|argument| (*argument).to_string())
                .collect(),
        )
        .unwrap()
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
        let config = resolve_app_config(&cli_args).unwrap();
        let settings = SettingsManager::new(&agent_dir);

        // 1. Yes without remember -> trusted=true, does not write trust.json.
        let host_yes = MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome {
            decision: Some(pi_js_plugin::JsProjectTrustDecision::Yes),
            remember: false,
            errors: Vec::new(),
        });
        let resolved = resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_yes),
        )
        .await
        .unwrap();
        assert!(resolved.trusted());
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
        let resolved = resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_no_remember),
        )
        .await
        .unwrap();
        assert!(!resolved.trusted());
        assert!(agent_dir.join("trust.json").exists());

        // 3. Undecided (decision=None) falls through to persisted store (false).
        let host_undecided =
            MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome::default());
        let resolved = resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_undecided),
        )
        .await
        .unwrap();
        assert!(!resolved.trusted());

        // Save trusted=true via remember=true, then verify undecided reads true from trust.json.
        let host_yes_remember = MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome {
            decision: Some(pi_js_plugin::JsProjectTrustDecision::Yes),
            remember: true,
            errors: Vec::new(),
        });
        let resolved = resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_yes_remember),
        )
        .await
        .unwrap();
        assert!(resolved.trusted());

        let resolved = resolve_project_trust_with_js_host(
            &cli_args,
            &config,
            false,
            &settings,
            Some(&host_undecided),
        )
        .await
        .unwrap();
        assert!(resolved.trusted());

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
        let trusted_config = resolve_app_config(&cli_trusted).unwrap();
        let host_skipped =
            MockProjectTrustHost::new(pi_js_plugin::JsProjectTrustOutcome::default());
        let resolved = resolve_project_trust_with_js_host(
            &cli_trusted,
            &trusted_config,
            false,
            &settings,
            Some(&host_skipped),
        )
        .await
        .unwrap();
        assert!(resolved.trusted());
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
        let empty_config = resolve_app_config(&cli_empty).unwrap();
        let resolved = resolve_project_trust_with_js_host(
            &cli_empty,
            &empty_config,
            false,
            &settings,
            Some(&host_skipped),
        )
        .await
        .unwrap();
        assert!(resolved.trusted());
        assert!(host_skipped.requests.lock().unwrap().is_empty());

        // 6. Non-interactive helper respects saved trust and explicit overrides.
        let (_service, noninteractive_trusted) =
            evaluate_noninteractive_project_trust(&agent_dir, &cwd, None, &settings).unwrap();
        assert!(noninteractive_trusted);
        let (_service, overridden_false) =
            evaluate_noninteractive_project_trust(&agent_dir, &cwd, Some(false), &settings)
                .unwrap();
        assert!(!overridden_false);
    }
}
