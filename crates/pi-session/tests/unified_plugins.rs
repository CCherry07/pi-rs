use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pi_agent::AgentOptions;
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, Plugin, PluginError,
    PluginId, PrepareContext, PrepareError, RegisterContext, SessionHook, SessionInfoChangedEvent,
    SessionPluginContext, SessionShutdownEvent, SessionStartEvent,
};
use pi_runtime::PiRuntime;
use pi_session::{
    AgentSessionOptions, MultiSessionManager, PreparedSessionGeneration, SessionError,
    SessionGenerationFactory, SessionGenerationRequest,
};
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};
use serde::Deserialize;

#[derive(Default)]
struct Observations {
    prepared: AtomicUsize,
    prepared_trust: Mutex<Vec<bool>>,
    active_trust: Mutex<Vec<bool>>,
    events: Mutex<Vec<(usize, &'static str)>>,
}

#[derive(Clone, Default, Deserialize)]
struct Options {
    enabled: Option<bool>,
    #[serde(skip)]
    observations: Arc<Observations>,
}

struct UnifiedPlugin {
    instance: usize,
    project_trusted: bool,
    observations: Arc<Observations>,
    started: AtomicUsize,
}

impl UnifiedPlugin {
    fn record(&self, event: &'static str) {
        self.observations
            .events
            .lock()
            .unwrap()
            .push((self.instance, event));
    }
}

#[pi_plugin::plugin]
impl Plugin for UnifiedPlugin {
    type Options = Options;

    fn prepare(context: &PrepareContext, options: Options) -> Result<Option<Self>, PrepareError> {
        let instance = options.observations.prepared.fetch_add(1, Ordering::SeqCst) + 1;
        let project_trusted = context
            .env()
            .metadata::<bool>("test.project-trusted")
            .map_err(|error| PrepareError::Initialization(error.to_string()))?
            .unwrap_or(false);
        let agent_dir = context
            .env()
            .metadata::<PathBuf>("test.agent-dir")
            .map_err(|error| PrepareError::Initialization(error.to_string()))?
            .ok_or_else(|| PrepareError::Initialization("missing agent dir".into()))?;
        options
            .observations
            .prepared_trust
            .lock()
            .unwrap()
            .push(project_trusted);
        let file: Options = serde_json::from_slice(
            &std::fs::read(agent_dir.join("config.json"))
                .map_err(|error| PrepareError::Initialization(error.to_string()))?,
        )
        .map_err(|error| PrepareError::InvalidOptions(error.to_string()))?;
        if !options.enabled.or(file.enabled).unwrap_or(true) {
            return Ok(None);
        }
        Ok(Some(Self {
            instance,
            project_trusted,
            observations: options.observations,
            started: AtomicUsize::new(0),
        }))
    }

    fn id(&self) -> PluginId {
        PluginId::new("unified-fixture")
    }

    fn register(&self, _: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        self.record("register");
        Ok(())
    }

    async fn session_start(
        &self,
        _: &SessionPluginContext,
        _: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.record("start");
        Ok(())
    }

    async fn before_agent_start(
        &self,
        _: AgentPluginContext,
        _: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        assert_eq!(
            self.started.load(Ordering::SeqCst),
            1,
            "Session and Agent must use the same instance"
        );
        self.record("agent");
        self.observations
            .active_trust
            .lock()
            .unwrap()
            .push(self.project_trusted);
        Ok(BeforeAgentStartPatch::default())
    }

    async fn session_shutdown(
        &self,
        _: &SessionPluginContext,
        _: &SessionShutdownEvent,
    ) -> Result<(), PluginError> {
        self.record("shutdown");
        Ok(())
    }

    async fn session_info_changed(
        &self,
        _: &SessionPluginContext,
        _: &SessionInfoChangedEvent,
    ) -> Result<(), PluginError> {
        Err(PluginError::Failure("observer fixture".into()))
    }
}

struct Factory {
    agent_dir: PathBuf,
    project_trusted: Arc<AtomicBool>,
    options: Options,
}

#[async_trait::async_trait]
impl SessionGenerationFactory for Factory {
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        let env = pi_core::Environment::builder()
            .metadata("test.agent-dir", &self.agent_dir)
            .map_err(|error| SessionError::Runtime(error.to_string()))?
            .metadata(
                "test.project-trusted",
                &self.project_trusted.load(Ordering::SeqCst),
            )
            .map_err(|error| SessionError::Runtime(error.to_string()))?
            .build();
        let runtime = request
            .generation_overlay
            .apply_to(PiRuntime::builder())
            .env(env)
            .prepare_plugin::<UnifiedPlugin>(self.options.clone())
            .provider(ScriptedProviderPlugin::scripted([
                ScriptedTurn::Text("one".into()),
                ScriptedTurn::Text("two".into()),
            ]))
            .agent_options(AgentOptions {
                provider_id: "scripted".into(),
                model_id: "test".into(),
                ..AgentOptions::default()
            })
            .build()?;
        Ok(PreparedSessionGeneration::new(
            runtime,
            AgentSessionOptions::default(),
        ))
    }
}

#[tokio::test]
async fn one_preparation_and_instance_span_both_hook_families_and_transactional_reload() {
    let directory = tempfile::tempdir().unwrap();
    let profile = tempfile::tempdir().unwrap();
    let config = profile.path().join("config.json");
    std::fs::write(&config, r#"{"enabled":true}"#).unwrap();
    // A workspace-local file must not override the explicitly supplied profile.
    std::fs::write(directory.path().join("config.json"), r#"{"enabled":false}"#).unwrap();
    let observations = Arc::new(Observations::default());
    let project_trusted = Arc::new(AtomicBool::new(false));
    let manager = MultiSessionManager::new(Factory {
        agent_dir: profile.path().to_path_buf(),
        project_trusted: project_trusted.clone(),
        options: Options {
            observations: observations.clone(),
            ..Options::default()
        },
    });
    let session = manager
        .create_session(pi_session::CreateSessionOptions::jsonl(
            directory.path().join("session.jsonl"),
        ))
        .await
        .unwrap();
    session.current().prompt("first").await.unwrap();
    assert_eq!(observations.prepared.load(Ordering::SeqCst), 1);
    assert_eq!(*observations.prepared_trust.lock().unwrap(), [false]);
    assert_eq!(*observations.active_trust.lock().unwrap(), [false]);
    assert_eq!(
        *observations.events.lock().unwrap(),
        [(1, "register"), (1, "start"), (1, "agent")]
    );

    let previous = session.current();
    previous
        .set_name(Some("shared driver".into()))
        .await
        .unwrap();
    // Session hook failures are visible through the read-only product catalog.
    let diagnostics = previous.catalog().plugin_diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].plugin_id.as_str(), "unified-fixture");
    assert_eq!(
        diagnostics[0].generation,
        Some(previous.catalog().generation())
    );
    assert_eq!(diagnostics[0].hook, SessionHook::InfoChanged.into());

    project_trusted.store(true, Ordering::SeqCst);
    std::fs::write(&config, "invalid json").unwrap();
    assert!(session.reload().await.is_err());
    assert!(Arc::ptr_eq(&previous, &session.current()));
    session.current().prompt("still active").await.unwrap();
    assert_eq!(*observations.prepared_trust.lock().unwrap(), [false, true]);
    assert_eq!(*observations.active_trust.lock().unwrap(), [false, false]);
    assert_eq!(
        observations.events.lock().unwrap().last(),
        Some(&(1, "agent"))
    );

    std::fs::write(&config, r#"{"enabled":true}"#).unwrap();
    session.reload().await.unwrap();
    session.current().prompt("replacement").await.unwrap();
    assert_eq!(
        *observations.prepared_trust.lock().unwrap(),
        [false, true, true]
    );
    assert_eq!(
        *observations.active_trust.lock().unwrap(),
        [false, false, true]
    );
    assert_eq!(
        &observations.events.lock().unwrap()[4..],
        &[(3, "register"), (1, "shutdown"), (3, "start"), (3, "agent")]
    );

    std::fs::write(&config, r#"{"enabled":false}"#).unwrap();
    session.reload().await.unwrap();
    session.current().prompt("disabled").await.unwrap();
    assert!(session.current().catalog().plugin_order().is_empty());
    assert_eq!(
        observations.events.lock().unwrap().last(),
        Some(&(3, "shutdown"))
    );
    assert_eq!(observations.prepared.load(Ordering::SeqCst), 4);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_override_can_enable_a_plugin_disabled_in_its_own_config() {
    let directory = tempfile::tempdir().unwrap();
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(profile.path().join("config.json"), r#"{"enabled":false}"#).unwrap();
    let manager = MultiSessionManager::new(Factory {
        agent_dir: profile.path().to_path_buf(),
        project_trusted: Arc::new(AtomicBool::new(false)),
        options: Options {
            enabled: Some(true),
            ..Options::default()
        },
    });
    let session = manager
        .create_session(pi_session::CreateSessionOptions::jsonl(
            directory.path().join("session.jsonl"),
        ))
        .await
        .unwrap();
    assert_eq!(
        session.current().catalog().plugin_order(),
        [PluginId::new("unified-fixture")]
    );
    manager.shutdown().await.unwrap();
}
