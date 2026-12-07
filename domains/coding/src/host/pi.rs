use std::path::Path;
use std::sync::Arc;

use pi::plugin::PresentationMode;
use pi::session::{PluginContextBinding, PluginUiBridge};
use pi::{AgentHarness, MultiSessionManager};
use pi_js_plugin::JsPluginHost;
use pi_settings::SettingsManager;
use tokio::sync::mpsc;

use crate::{Config, ProductSessionFactory, ProjectTrustPromptRequest, ProjectTrustService};

/// Headless Pi application host shared by presentation adapters.
pub struct Pi {
    harness: AgentHarness,
    agent_dir: std::path::PathBuf,
    project_trust: ProjectTrustService,
    trust_requests: mpsc::UnboundedReceiver<ProjectTrustPromptRequest>,
}

pub struct PiBuilder {
    config: Config,
    presentation_mode: PresentationMode,
    interactive_project_trust: bool,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
    plugin_ui_bridge: Option<Arc<dyn PluginUiBridge>>,
    mcp_oauth_host: Option<Arc<dyn pi_plugin_mcp::McpOAuthHost>>,
}

impl Pi {
    pub fn builder(config: Config) -> PiBuilder {
        PiBuilder {
            config,
            presentation_mode: PresentationMode::Print,
            interactive_project_trust: false,
            js_plugin_host: None,
            plugin_ui_bridge: None,
            mcp_oauth_host: None,
        }
    }

    pub fn harness(&self) -> &AgentHarness {
        &self.harness
    }

    pub fn sessions(&self) -> &MultiSessionManager {
        self.harness.sessions()
    }

    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    pub fn project_trust(&self) -> &ProjectTrustService {
        &self.project_trust
    }

    pub async fn next_project_trust_prompt(&mut self) -> Option<ProjectTrustPromptRequest> {
        self.trust_requests.recv().await
    }
}

impl PiBuilder {
    pub fn presentation_mode(mut self, mode: PresentationMode) -> Self {
        self.presentation_mode = mode;
        self
    }

    pub fn interactive_project_trust(mut self, interactive: bool) -> Self {
        self.interactive_project_trust = interactive;
        self
    }

    pub fn mcp_oauth_host(mut self, host: Arc<dyn pi_plugin_mcp::McpOAuthHost>) -> Self {
        self.mcp_oauth_host = Some(host);
        self
    }

    pub fn js_plugin_host(mut self, host: Arc<dyn JsPluginHost>) -> Self {
        self.js_plugin_host = Some(host);
        self
    }

    pub fn plugin_ui_bridge(mut self, bridge: Arc<dyn PluginUiBridge>) -> Self {
        self.plugin_ui_bridge = Some(bridge);
        self
    }

    pub fn build(self) -> Result<Pi, String> {
        let settings = SettingsManager::new(&self.config.agent_dir);
        let default_trust = settings
            .load(&self.config.settings_context(false))
            .default_project_trust();
        let (project_trust, trust_requests) = ProjectTrustService::new(
            &self.config.agent_dir,
            self.config.trust_override,
            self.interactive_project_trust,
            default_trust,
        )
        .map_err(|error| error.to_string())?;
        let agent_dir = self.config.agent_dir.clone();
        let mut factory = ProductSessionFactory::new(self.config, project_trust.clone(), settings)
            .with_plugin_context(self.presentation_mode, PluginContextBinding::new());
        if let Some(host) = self.mcp_oauth_host {
            factory = factory.with_mcp_oauth_host(host);
        }
        if let Some(host) = self.js_plugin_host {
            factory = factory.with_js_plugin_host(host);
        }
        if let Some(bridge) = self.plugin_ui_bridge {
            factory = factory.with_plugin_ui_bridge(bridge);
        }
        Ok(Pi {
            harness: AgentHarness::from_factory(factory),
            agent_dir,
            project_trust,
            trust_requests,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(cwd: &Path, agent_dir: &Path) -> Config {
        std::fs::create_dir_all(agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("memory.json"),
            r#"{"version": 1, "enabled": false}"#,
        )
        .unwrap();
        let mut config = Config::new(cwd.to_path_buf(), agent_dir.to_path_buf());
        config.discover_extensions = false;
        config
    }

    #[tokio::test]
    async fn host_creates_independent_unsaved_sessions() {
        use pi_workspace::CreateSessionOptionsWorkspaceExt;
        let directory = tempfile::tempdir().unwrap();
        let agent_dir = directory.path().join("agent");
        let host = Pi::builder(config(directory.path(), &agent_dir))
            .presentation_mode(PresentationMode::Rpc)
            .build()
            .unwrap();
        let first_path = directory.path().join("first.jsonl");
        let first = host
            .sessions()
            .create_session(
                crate::jsonl_session_options(&first_path)
                    .with_cwd(directory.path())
                    .unwrap(),
            )
            .await
            .unwrap();
        let second_path = directory.path().join("second.jsonl");
        let second = host
            .sessions()
            .create_session(
                crate::jsonl_session_options(&second_path)
                    .with_cwd(directory.path())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_ne!(first.id(), second.id());
        assert!(!first_path.exists());
        assert!(!second_path.exists());
        first.reload().await.unwrap();
        assert!(!first_path.exists());
        host.sessions().shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn host_exposes_project_trust_before_loading_project_skills() {
        use pi_workspace::CreateSessionOptionsWorkspaceExt;
        let directory = tempfile::tempdir().unwrap();
        let skill = directory.path().join(".pi/skills/desktop-probe");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: desktop-probe\ndescription: Test resource\n---\nProbe",
        )
        .unwrap();
        let agent_dir = directory.path().join("agent");
        let mut host = Pi::builder(config(directory.path(), &agent_dir))
            .presentation_mode(PresentationMode::Rpc)
            .interactive_project_trust(true)
            .build()
            .unwrap();
        let sessions = host.sessions().clone();
        let cwd = directory.path().to_path_buf();
        let session = tokio::spawn(async move {
            sessions
                .create_session(
                    crate::jsonl_session_options(cwd.join("task.jsonl"))
                        .with_cwd(&cwd)
                        .unwrap(),
                )
                .await
        });
        let prompt = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            host.next_project_trust_prompt(),
        )
        .await
        .unwrap()
        .unwrap();
        let deny = prompt
            .options
            .iter()
            .position(|option| option.label == "Do not trust")
            .unwrap();
        prompt.response.send(Some(deny)).unwrap();
        let handle = session.await.unwrap().unwrap();

        assert!(
            !handle
                .current()
                .catalog()
                .command_specs()
                .iter()
                .any(|command| command.name.contains("desktop-probe"))
        );
        assert!(!handle.session_file().unwrap().exists());
        host.sessions().shutdown().await.unwrap();
    }
}
