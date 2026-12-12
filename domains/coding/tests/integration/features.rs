use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use crate::{json_value, raw_json};
use pi_coding::{Config, Features, Pi};
use pi_core::PluginId;
use pi_plugin::BeforeAgentStartEvent;
use pi_session::{AgentSession, PiSession};
use serde_json::json;

mod command;

const CORE_TOOLS: &[&str] = &["read", "write", "edit", "bash"];
const MEMORY_TOOLS: &[&str] = &[
    "memory",
    "memory_search",
    "session_search",
    "skill_view",
    "skills_list",
    "skill_manage",
];
const SUBAGENT_TOOLS: &[&str] = &[
    "spawn_agent",
    "send_message",
    "followup_task",
    "wait_agent",
    "interrupt_agent",
    "list_agents",
];
const SKILL_NAME: &str = "sdk-feature-skill";

fn feature_values(features: &Features) -> [bool; 7] {
    [
        features.hashline,
        features.memory,
        features.subagents,
        features.schedule,
        features.skills,
        features.prompt_templates,
        features.session_transfer,
    ]
}

fn write_features(path: &Path, features: Features) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({"features": {
            "hashline": features.hashline,
            "memory": features.memory,
            "subagents": features.subagents,
            "schedule": features.schedule,
            "skills": features.skills,
            "promptTemplates": features.prompt_templates,
            "sessionTransfer": features.session_transfer,
        }})
        .to_string(),
    )
    .unwrap();
}

fn write_skill(agent_dir: &Path, name: &str) {
    let directory = agent_dir.join("skills").join(name);
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: SDK feature selection fixture\n---\nRun the fixture checks.\n"),
    )
    .unwrap();
}

fn fixture_config(root: &Path) -> Config {
    let cwd = root.join("project");
    let agent_dir = root.join("agent");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(agent_dir.join("prompts")).unwrap();
    write_skill(&agent_dir, SKILL_NAME);
    fs::write(
        agent_dir.join("prompts/sdk-feature-prompt.md"),
        "---\ndescription: SDK prompt template fixture\n---\nCheck $ARGUMENTS.\n",
    )
    .unwrap();
    // Keep the memory provider enabled, but do not start autonomous model work.
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"provider":"hermes","providers":{"hermes":{"reviewEnabled":false,"curator":{"enabled":false}}}}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"features-fixture":{"baseUrl":"https://features.invalid/v1","api":"openai-completions","apiKey":"fixture-key","models":[{"id":"fixture-model"}]}}}"#,
    )
    .unwrap();
    // These feature lifecycle cases explicitly opt in. Production defaults
    // intentionally expose only Pi core tools, not Rust feature extensions.
    write_features(&agent_dir.join("settings.json"), Features::all());
    let mut config = Config::new(cwd, agent_dir);
    config.provider = "features-fixture".to_string();
    config.model = Some("fixture-model".to_string());
    config.trust_override = Some(true);
    config.discover_extensions = false;
    config.load_mcp_config = false;
    config
}

async fn create_session(config: Config) -> (Pi, PiSession) {
    let cwd = config.cwd.clone();
    let path = config.session_path.clone();
    let pi = Pi::builder(config).build().unwrap();
    let overlay = pi_session::SessionGenerationOverlay::new().with_plugin(|| Arc::new(PromptProbe));
    let session = pi
        .sessions()
        .create_session(pi_session::CreateSessionOptions {
            generation_overlay: overlay,
            ..pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(path),
                cwd,
            )
            .unwrap()
        })
        .await
        .unwrap();
    assert!(!session.current().history().is_materialized());
    (pi, session)
}

fn assert_feature_registrations(session: &AgentSession, features: &Features) {
    let catalog = session.catalog();
    let tools = catalog
        .tool_specs()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<BTreeSet<_>>();
    let active = session
        .snapshot()
        .agent
        .active_tools
        .into_iter()
        .collect::<BTreeSet<_>>();
    let commands = catalog
        .command_specs()
        .into_iter()
        .map(|command| command.name)
        .collect::<BTreeSet<_>>();
    for (names, enabled) in [
        (CORE_TOOLS, true),
        (&["hashline_edit"][..], features.hashline),
        (MEMORY_TOOLS, features.memory),
        (SUBAGENT_TOOLS, features.subagents),
        (&["schedule"][..], features.schedule),
    ] {
        for name in names {
            assert_eq!(tools.contains(*name), enabled, "registered tool {name}");
            assert_eq!(active.contains(*name), enabled, "active tool {name}");
        }
    }
    for name in [
        "grep",
        "find",
        "ls",
        "powershell",
        "codemode",
        "tool_search",
    ] {
        assert!(tools.contains(name), "registered inactive tool {name}");
        assert!(!active.contains(name), "inactive tool {name}");
    }
    for (names, enabled) in [
        (
            &[
                "memory-consolidate",
                "memory-index-sessions",
                "memory-insights",
                "memory-interview",
                "learn-memory-tool",
                "memory-preview-context",
                "refine",
                "memory-skills",
                "memory-sync-markdown",
            ][..],
            features.memory,
        ),
        (
            &["subagents:interrupt", "subagents:followup"][..],
            features.subagents,
        ),
        (&["schedule"][..], features.schedule),
        (&["skill:sdk-feature-skill"][..], features.skills),
        (&["sdk-feature-prompt"][..], features.prompt_templates),
        (
            &["export", "import", "share"][..],
            features.session_transfer,
        ),
    ] {
        for name in names {
            assert_eq!(commands.contains(*name), enabled, "command {name}");
        }
    }
    let feature_plugins = [
        ("prompt-templates", features.prompt_templates),
        ("skills", features.skills),
        ("memory-hermes", features.memory),
        ("subagents", features.subagents),
        ("session-transfer", features.session_transfer),
        ("schedule", features.schedule),
    ];
    let plugins = catalog.plugin_order();
    let actual = plugins
        .iter()
        .map(|id| id.as_str())
        .filter(|name| feature_plugins.iter().any(|(feature, _)| feature == name))
        .collect::<Vec<_>>();
    let expected = feature_plugins
        .into_iter()
        .filter_map(|(name, enabled)| enabled.then_some(name))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected, "feature agent plugin registration order");
}

// Observe the real ordered preparation hooks, then cancel before any provider I/O.
struct PromptProbe;
#[pi_plugin::plugin]
impl pi_plugin::Plugin for PromptProbe {
    fn id(&self) -> PluginId {
        PluginId::new("feature-prompt-probe")
    }
    async fn before_agent_start(
        &self,
        context: pi_plugin::AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<pi_plugin::BeforeAgentStartPatch, pi_plugin::PluginError> {
        context.session.append_entry(
            "feature-prompt-probe",
            Some(raw_json(&json!(event.system_prompt))),
        )?;
        context.session.abort()?;
        Ok(Default::default())
    }
}

async fn projected_prompt(session: &AgentSession) -> String {
    session
        .prompt("Inspect assembled prompt without provider I/O")
        .await
        .unwrap();
    assert!(session.catalog().plugin_diagnostics().is_empty());
    session
        .history()
        .branch_entries()
        .unwrap()
        .iter()
        .rev()
        .find_map(|entry| match &*entry.entry {
            pi_session::SessionEntry::Custom(custom)
                if custom.custom_type == "feature-prompt-probe" =>
            {
                json_value(custom.data.as_ref()?)
                    .as_str()
                    .map(str::to_owned)
            }
            _ => None,
        })
        .expect("prompt probe must run")
}

#[test]
fn features_default_and_all_enable_every_feature_and_none_disables_every_feature() {
    assert_eq!(feature_values(&Features::default()), [true; 7]);
    assert_eq!(feature_values(&Features::all()), [true; 7]);
    assert_eq!(feature_values(&Features::none()), [false; 7]);
    let root = tempfile::tempdir().unwrap();
    assert_eq!(
        feature_values(&fixture_config(root.path()).features),
        [true; 7]
    );
}

#[tokio::test]
async fn explicitly_enabled_features_retain_registrations_and_skill_prompt() {
    let root = tempfile::tempdir().unwrap();
    let (pi, session) = create_session(fixture_config(root.path())).await;
    assert_feature_registrations(&session.current(), &Features::all());
    let initial_prompt = session
        .current()
        .plugin_context(pi_plugin::PluginContextScope::Command)
        .access_for_adapter()
        .unwrap()
        .system_prompt()
        .unwrap();
    assert!(initial_prompt.contains("<skills>\n"));
    assert!(initial_prompt.contains(SKILL_NAME));
    assert!(
        projected_prompt(&session.current())
            .await
            .contains(SKILL_NAME)
    );
    assert!(session.current().history().is_materialized());
    session.reload().await.unwrap();
    assert_feature_registrations(&session.current(), &Features::all());
    assert!(session.current().history().is_materialized());
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn no_features_remove_feature_plugins_tools_commands_and_skill_prompt() {
    let root = tempfile::tempdir().unwrap();
    let mut config = fixture_config(root.path());
    config.features = Features::none();
    let (pi, session) = create_session(config).await;
    assert_feature_registrations(&session.current(), &Features::none());
    assert_eq!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<Vec<_>>(),
        ["budget", "features", "workspace"]
    );
    assert!(
        !projected_prompt(&session.current())
            .await
            .contains(SKILL_NAME)
    );
    assert!(!pi.agent_dir().join("pi-hermes-memory").exists());
    assert!(session.current().history().is_materialized());
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn each_feature_can_be_enabled_without_enabling_the_others() {
    let selections = [
        Features {
            memory: true,
            ..Features::none()
        },
        Features {
            subagents: true,
            ..Features::none()
        },
        Features {
            schedule: true,
            ..Features::none()
        },
        Features {
            skills: true,
            ..Features::none()
        },
        Features {
            prompt_templates: true,
            ..Features::none()
        },
        Features {
            session_transfer: true,
            ..Features::none()
        },
    ];
    for features in selections {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture_config(root.path());
        config.features = features;
        let (pi, session) = create_session(config).await;
        assert_feature_registrations(&session.current(), &features);
        assert_eq!(
            session
                .current()
                .plugin_context(pi_plugin::PluginContextScope::Command)
                .access_for_adapter()
                .unwrap()
                .system_prompt()
                .unwrap()
                .contains("<skills>\n"),
            features.skills,
            "initial skills section with selection {features:?}",
        );
        assert_eq!(
            projected_prompt(&session.current())
                .await
                .contains(SKILL_NAME),
            features.skills,
            "skills prompt with selection {features:?}",
        );
        pi.sessions().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn disabled_memory_skips_invalid_configuration_on_create_and_reload() {
    for invalid in ["not json", r#"{"version":1,"provider":"missing-provider"}"#] {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture_config(root.path());
        fs::write(config.agent_dir.join("memory.json"), invalid).unwrap();
        config.features.memory = false;
        let enabled_config = Config {
            features: Features::all(),
            ..config.clone()
        };
        let (pi, session) = create_session(config.clone()).await;
        assert_feature_registrations(&session.current(), &config.features);
        session.reload().await.unwrap();
        assert_feature_registrations(&session.current(), &config.features);
        assert!(!pi.agent_dir().join("pi-hermes-memory").exists());
        pi.sessions().shutdown().await.unwrap();

        let enabled = Pi::builder(enabled_config).build().unwrap();
        let error = match enabled
            .sessions()
            .create_session(
                pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                    pi_coding::jsonl_session_options(&config.session_path),
                    &config.cwd,
                )
                .unwrap(),
            )
            .await
        {
            Ok(_) => panic!("enabled memory accepted invalid configuration {invalid}"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("memory"), "{error}");
        enabled.sessions().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn memory_profile_reload_keeps_tools_skills_and_frozen_context_together() {
    let root = tempfile::tempdir().unwrap();
    let mut config = fixture_config(root.path());
    config.features = Features {
        memory: true,
        skills: true,
        ..Features::none()
    };
    let enabled_features = config.features;
    let profile_path = config.agent_dir.join("memory.json");
    let profile = fs::read(&profile_path).unwrap();
    let memory_dir = config.agent_dir.join("pi-hermes-memory");
    write_skill(&memory_dir, "memory-managed-skill");
    let memory_path = memory_dir.join("MEMORY.md");
    fs::write(&memory_path, "Prefers concise responses.").unwrap();
    let (pi, session) = create_session(config).await;
    assert_feature_registrations(&session.current(), &enabled_features);
    let prompt = projected_prompt(&session.current()).await;
    assert!(prompt.contains("Prefers concise responses."));
    assert!(prompt.contains("memory-managed-skill"));

    let original = session.current();
    fs::write(&memory_path, "Prefers source-backed responses.").unwrap();
    for invalid in [
        "not json",
        r#"{"provider":"local"}"#,
        r#"{"providers":{"hermes":{"sessionRoots":[""]}}}"#,
    ] {
        fs::write(&profile_path, invalid).unwrap();
        assert!(session.reload().await.is_err());
        assert!(Arc::ptr_eq(&original, &session.current()));
        assert!(!original.is_closed());
        assert_feature_registrations(&session.current(), &enabled_features);
        assert_eq!(projected_prompt(&session.current()).await, prompt);
    }

    fs::write(&profile_path, r#"{"enabled":false}"#).unwrap();
    session.reload().await.unwrap();
    assert!(original.is_closed());
    assert_feature_registrations(
        &session.current(),
        &Features {
            memory: false,
            ..enabled_features
        },
    );
    let disabled_prompt = projected_prompt(&session.current()).await;
    assert!(!disabled_prompt.contains("Prefers concise responses."));
    assert!(!disabled_prompt.contains("Prefers source-backed responses."));
    assert!(!disabled_prompt.contains("memory-managed-skill"));
    assert_eq!(
        fs::read_to_string(&memory_path).unwrap(),
        "Prefers source-backed responses."
    );

    fs::write(&profile_path, profile).unwrap();
    session.reload().await.unwrap();
    assert_feature_registrations(&session.current(), &enabled_features);
    let refreshed = projected_prompt(&session.current()).await;
    assert!(refreshed.contains("Prefers source-backed responses."));
    assert!(refreshed.contains("memory-managed-skill"));
    assert!(!refreshed.contains("Prefers concise responses."));
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn reload_preserves_feature_selection_while_refreshing_enabled_resources() {
    for skills in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture_config(root.path());
        config.features = Features {
            skills,
            ..Features::none()
        };
        let features = config.features;
        let (pi, session) = create_session(config).await;
        let original = session.current();
        write_skill(pi.agent_dir(), "sdk-feature-added");
        fs::write(
            pi.agent_dir().join("prompts/sdk-feature-added.md"),
            "This template must remain disabled.",
        )
        .unwrap();
        fs::write(pi.agent_dir().join("memory.json"), "not json").unwrap();
        // Settings cannot widen the SDK host's allowed features.
        write_features(&pi.agent_dir().join("settings.json"), Features::all());

        session.reload().await.unwrap();

        let reloaded = session.current();
        assert!(!Arc::ptr_eq(&original, &reloaded));
        assert!(original.is_closed());
        assert_feature_registrations(&reloaded, &features);
        let commands = reloaded.catalog().command_specs();
        assert_eq!(
            commands
                .iter()
                .any(|spec| spec.name == "skill:sdk-feature-added"),
            skills,
        );
        assert!(!commands.iter().any(|spec| spec.name == "sdk-feature-added"));
        assert!(!reloaded.history().is_materialized());
        assert_eq!(
            projected_prompt(&reloaded)
                .await
                .contains("sdk-feature-added"),
            skills
        );
        assert!(reloaded.history().is_materialized());
        assert!(!pi.agent_dir().join("pi-hermes-memory").exists());
        pi.sessions().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn settings_features_apply_project_trust_and_the_host_ceiling() {
    for trusted in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture_config(root.path());
        config.trust_override = Some(trusted);
        config.features.memory = false;
        config.features.session_transfer = false;
        fs::write(config.agent_dir.join("memory.json"), "not json").unwrap();
        write_features(
            &config.agent_dir.join("settings.json"),
            Features {
                memory: true,
                ..Features::none()
            },
        );
        fs::create_dir_all(config.cwd.join(".pi")).unwrap();
        fs::write(
            config.cwd.join(".pi/settings.json"),
            json!({"features": {
                "subagents": true, "skills": true, "sessionTransfer": true
            }})
            .to_string(),
        )
        .unwrap();

        let (pi, session) = create_session(config).await;
        let expected = Features {
            subagents: trusted,
            skills: trusted,
            ..Features::none()
        };
        assert_feature_registrations(&session.current(), &expected);
        assert_eq!(
            projected_prompt(&session.current())
                .await
                .contains(SKILL_NAME),
            trusted
        );
        session.reload().await.unwrap();
        assert_feature_registrations(&session.current(), &expected);
        assert!(!pi.agent_dir().join("pi-hermes-memory").exists());
        pi.sessions().shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn settings_features_can_be_reenabled_without_mutating_other_sessions_or_data() {
    let root = tempfile::tempdir().unwrap();
    let config = fixture_config(root.path());
    let settings_path = config.agent_dir.join("settings.json");
    let memory_path = config.agent_dir.join("memory.json");
    let memory_config = fs::read(&memory_path).unwrap();
    let cwd = config.cwd.clone();
    write_features(&settings_path, Features::none());
    // Disabled memory must not even parse its provider configuration.
    fs::write(&memory_path, "not json").unwrap();
    let (pi, session) = create_session(config).await;
    let other = pi
        .sessions()
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(pi.agent_dir().join("sessions/other.jsonl")),
                &cwd,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_feature_registrations(&session.current(), &Features::none());
    assert!(!pi.agent_dir().join("pi-hermes-memory").exists());
    fs::write(&memory_path, &memory_config).unwrap();

    for enabled in [true, false, true] {
        let previous = session.current();
        let previous_plugins = previous.catalog().plugin_order();
        let expected = if enabled {
            Features::all()
        } else {
            Features::none()
        };
        // Rust feature extensions require an explicit opt-in even after reload.
        write_features(&settings_path, expected);
        assert_eq!(session.current().catalog().plugin_order(), previous_plugins);
        session.reload().await.unwrap();
        assert!(!Arc::ptr_eq(&previous, &session.current()));
        assert!(previous.is_closed());
        assert_feature_registrations(&session.current(), &expected);
        assert_feature_registrations(&other.current(), &Features::none());
        assert_eq!(
            projected_prompt(&session.current())
                .await
                .contains(SKILL_NAME),
            enabled
        );
        assert!(session.current().history().is_materialized());
        assert_eq!(fs::read(&memory_path).unwrap(), memory_config);
        assert!(
            pi.agent_dir()
                .join("skills")
                .join(SKILL_NAME)
                .join("SKILL.md")
                .exists()
        );
    }
    // New sessions use the current settings too, rather than the first generation's selection.
    let fresh = pi
        .sessions()
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(pi.agent_dir().join("sessions/fresh.jsonl")),
                &cwd,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_feature_registrations(&fresh.current(), &Features::all());
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_feature_activation_preserves_the_previous_generation() {
    let root = tempfile::tempdir().unwrap();
    let config = fixture_config(root.path());
    let path = config.agent_dir.join("settings.json");
    let memory_path = config.agent_dir.join("memory.json");
    let memory_config = fs::read(&memory_path).unwrap();
    let original_features = Features {
        memory: false,
        ..Features::all()
    };
    write_features(&path, original_features);
    fs::write(&memory_path, "not json").unwrap();
    let (pi, session) = create_session(config).await;
    let original = session.current();
    let requested = Features {
        memory: true,
        ..Features::none()
    };
    write_features(&path, requested);

    let error = session.reload().await.unwrap_err();
    assert!(error.to_string().contains("memory"), "{error}");
    assert!(Arc::ptr_eq(&original, &session.current()));
    assert!(!original.is_closed());
    assert_feature_registrations(&session.current(), &original_features);
    assert!(!pi.agent_dir().join("pi-hermes-memory").exists());

    fs::write(&memory_path, memory_config).unwrap();
    session.reload().await.unwrap();
    assert_feature_registrations(&session.current(), &requested);
    assert!(original.is_closed());
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn default_tools_and_features_recompute_independently_across_reload_and_project_trust() {
    let root = tempfile::tempdir().unwrap();
    let mut config = fixture_config(root.path());
    // Start with default untrusted evaluation (`Ask` in print mode resolves to false).
    config.trust_override = None;
    let global_settings_path = config.agent_dir.join("settings.json");
    let project_settings_path = config.cwd.join(".pi/settings.json");
    let memory_path = config.agent_dir.join("memory.json");
    let valid_memory = fs::read(&memory_path).unwrap();

    fs::write(
        &global_settings_path,
        json!({
            "defaultTools": ["grep"],
            "features": {
                "hashline": false,
                "memory": false,
                "subagents": false,
                "schedule": false,
                "skills": false,
                "promptTemplates": false,
                "sessionTransfer": false
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(project_settings_path.parent().unwrap()).unwrap();
    fs::write(
        &project_settings_path,
        json!({
            "defaultTools": ["grep", "find", "spawn_agent"],
            "features": {
                "hashline": true,
                "subagents": true,
                "memory": true
            }
        })
        .to_string(),
    )
    .unwrap();

    let (pi, session) = create_session(config.clone()).await;
    // Untrusted project settings are ignored: only global `grep` is active (no `bash` added back,
    // and `spawn_agent` is unavailable while subagents are off).
    assert_eq!(session.current().snapshot().agent.active_tools, ["grep"]);
    assert!(
        !session
            .current()
            .catalog()
            .tool_specs()
            .iter()
            .any(|spec| spec.name == "spawn_agent")
    );

    // Trust the project, break `memory.json`, and verify a failed reload rolls back cleanly
    // without poisoning the session scope's committed `defaultTools` baseline (`["grep"]`).
    pi.project_trust().save_decision(&config.cwd, true).unwrap();
    fs::write(&memory_path, "not json").unwrap();
    assert!(session.reload().await.is_err());
    assert_eq!(session.current().snapshot().agent.active_tools, ["grep"]);

    // Restore valid `memory.json`: reload must still detect `find` as newly added to `defaultTools`
    // alongside newly enabled `hashline`, `subagents`, and `memory` tools, without adding `bash`.
    fs::write(&memory_path, &valid_memory).unwrap();
    session.reload().await.unwrap();
    assert_eq!(
        session.current().snapshot().agent.active_tools,
        [
            "grep",
            "find",
            "hashline_edit",
            "spawn_agent",
            "send_message",
            "followup_task",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
            "memory",
            "memory_search",
            "session_search",
            "skill_view",
            "skills_list",
            "skill_manage",
        ]
    );

    // `defaultTools: []` in a fresh session retains enabled feature tools and zero base tools.
    fs::write(
        &project_settings_path,
        json!({
            "defaultTools": [],
            "features": {
                "hashline": true,
                "subagents": true,
                "memory": false
            }
        })
        .to_string(),
    )
    .unwrap();
    let empty_base = pi
        .sessions()
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(pi.agent_dir().join("sessions/empty-base.jsonl")),
                &config.cwd,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        empty_base.current().snapshot().agent.active_tools,
        [
            "hashline_edit",
            "spawn_agent",
            "send_message",
            "followup_task",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
        ]
    );
    pi.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn sections_and_transient_overlays_compose_across_hermes_subagents_mcp_and_multi_root_workspace()
 {
    use axum::response::IntoResponse;
    use pi_core::Message;
    use std::sync::Mutex;

    let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let router = axum::Router::new()
        .route(
            "/mcp",
            axum::routing::post(|axum::Json(request): axum::Json<serde_json::Value>| async move {
                let id = &request["id"];
                if id.is_null() {
                    return axum::http::StatusCode::ACCEPTED.into_response();
                }
                let result = match request["method"].as_str().unwrap() {
                    "server/discover" => {
                        return axum::Json(json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": -32601, "message": "Use initialize"}
                        }))
                        .into_response();
                    }
                    "initialize" => json!({
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "compose-fixture", "version": "1"},
                        "instructions": "Never injected namespace guidance."
                    }),
                    "tools/list" => json!({"tools": [
                        {"name": "lookup", "description": "Lookup docs", "inputSchema": {"type": "object"}}
                    ]}),
                    method => panic!("unexpected MCP method {method}"),
                };
                axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
            }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post({
                let requests = Arc::clone(&requests);
                move |axum::Json(request): axum::Json<serde_json::Value>| {
                    let requests = Arc::clone(&requests);
                    async move {
                        let user_texts = request["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|m| m["role"].as_str() == Some("user"))
                            .filter_map(|m| m["content"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        let has_tool_result = request["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|m| m["role"].as_str() == Some("tool"));
                        requests.lock().unwrap().push(request);
                        let (delta, finish_reason) =
                            if user_texts.contains("DELEGATE_SCOUT_TURN") && !has_tool_result {
                                (
                                    json!({"role": "assistant", "tool_calls": [{
                                        "index": 0,
                                        "id": "spawn-scout-1",
                                        "type": "function",
                                        "function": {
                                            "name": "spawn_agent",
                                            "arguments": json!({
                                                "agent": "isolated-scout",
                                                "task": "CHILD_SCOUT_TASK"
                                            }).to_string()
                                        }
                                    }]}),
                                    "tool_calls",
                                )
                            } else {
                                (
                                    json!({"role": "assistant", "content": "ok"}),
                                    "stop",
                                )
                            };
                        let chunk = json!({
                            "id": "compose", "object": "chat.completion.chunk", "model": "fixture-model",
                            "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
                        });
                        let end = json!({
                            "id": "compose", "object": "chat.completion.chunk", "model": "fixture-model",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}]
                        });
                        (
                            [("content-type", "text/event-stream")],
                            format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
                        )
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let root = tempfile::tempdir().unwrap();
    let mut config = fixture_config(root.path());
    config.cwd = fs::canonicalize(&config.cwd).unwrap();
    let extra_root = root.path().join("extra-repo");
    fs::create_dir_all(&extra_root).unwrap();
    let extra_root = fs::canonicalize(&extra_root).unwrap();
    fs::write(config.cwd.join("AGENTS.md"), "PROJECT_CONTEXT_SENTINEL").unwrap();
    fs::write(config.cwd.join("HERMES.md"), "IGNORED_HERMES_CONTEXT").unwrap();
    fs::create_dir_all(config.agent_dir.join("pi-hermes-memory")).unwrap();
    fs::write(
        config.agent_dir.join("pi-hermes-memory/MEMORY.md"),
        "DURABLE_HERMES_FACT",
    )
    .unwrap();
    fs::create_dir_all(config.agent_dir.join("agents")).unwrap();
    fs::write(
        config.agent_dir.join("agents/isolated-scout.md"),
        "---\nname: isolated-scout\ndescription: Isolated recon fixture\ntools: read, bash, tool_search\nsystemPromptMode: replace\ninheritProjectContext: false\ninheritSkills: true\n---\nYou are an isolated recon subagent fixture.\n",
    )
    .unwrap();
    fs::write(
        config.agent_dir.join("mcp.json"),
        json!({"mcpServers": {"docs": {
            "url": format!("{base}/mcp"),
            "description": "Reference collection",
            "exposure": "deferred"
        }}})
        .to_string(),
    )
    .unwrap();
    fs::write(
        config.agent_dir.join("models.json"),
        json!({"providers": {"features-fixture": {
            "baseUrl": format!("{base}/v1"),
            "api": "openai-completions",
            "apiKey": "fixture-key",
            "models": [{"id": "fixture-model", "contextWindow": 100000, "maxTokens": 1024}]
        }}})
        .to_string(),
    )
    .unwrap();
    config.load_mcp_config = true;
    let workspace = pi_coding::WorkspaceSpec::new(
        vec![
            pi_coding::WorkspaceRoot::external("primary", "project", &config.cwd),
            pi_coding::WorkspaceRoot::external("extra", "extra-repo", &extra_root),
        ],
        pi_coding::WorkspaceRootId::new("primary"),
        &config.cwd,
    )
    .unwrap()
    .snapshot();
    config.workspace = Some(workspace.clone());

    struct MidChainForceOverride(Arc<std::sync::atomic::AtomicBool>);
    #[pi_plugin::plugin]
    impl pi_plugin::Plugin for MidChainForceOverride {
        fn id(&self) -> PluginId {
            PluginId::new("mid-chain-force-override")
        }
        async fn before_agent_start(
            &self,
            _: pi_plugin::AgentPluginContext,
            _: BeforeAgentStartEvent,
        ) -> Result<pi_plugin::BeforeAgentStartPatch, pi_plugin::PluginError> {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(pi_plugin::BeforeAgentStartPatch {
                    system_prompt: Some("EXACT_FORCED_OVERRIDE".into()),
                    ..Default::default()
                })
            } else {
                Ok(pi_plugin::BeforeAgentStartPatch::default())
            }
        }
    }

    let force_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let session_path = config.agent_dir.join("sessions/compose.jsonl");
    let single_root_config = {
        let mut copy = config.clone();
        copy.workspace = None;
        copy
    };
    let pi = Pi::builder(config).build().unwrap();
    let mut create_opts = pi_coding::CreateSessionOptionsWorkspaceExt::with_workspace(
        pi_coding::jsonl_session_options(&session_path),
        workspace.spec(),
    )
    .unwrap();
    create_opts.generation_overlay = pi_session::SessionGenerationOverlay::new().with_plugin({
        let force_flag = Arc::clone(&force_flag);
        move || Arc::new(MidChainForceOverride(Arc::clone(&force_flag)))
    });
    let session = pi.sessions().create_session(create_opts).await.unwrap();
    super::mcp_test_support::wait_for_tools(&session, &["mcp__docs__lookup"]).await;

    let extract_system = |req: &serde_json::Value| -> String {
        req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| matches!(m["role"].as_str(), Some("system" | "developer")))
            .filter_map(|m| m["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Turn 1: parent session gets structured sections + transient Hermes memory; `.jsonl` omits Hermes memory.
    session.current().prompt("Turn one").await.unwrap();
    let turn1_prompt = extract_system(&requests.lock().unwrap()[0]);
    assert!(turn1_prompt.contains("<subagents>\nAgent collaboration: spawn_agent"));
    assert!(
        turn1_prompt.contains("<mcp_servers>\nMCP servers whose tools are not declared to you.")
    );
    assert!(turn1_prompt.contains("<workspace>\nWorking directory:"));
    assert!(turn1_prompt.contains("PROJECT_CONTEXT_SENTINEL"));
    assert!(!turn1_prompt.contains("IGNORED_HERMES_CONTEXT"));
    assert!(turn1_prompt.contains("DURABLE_HERMES_FACT"));
    assert!(!turn1_prompt.contains("Never injected namespace guidance."));

    let raw_jsonl = fs::read_to_string(&session_path).unwrap();
    assert!(!raw_jsonl.contains("DURABLE_HERMES_FACT"));
    let snapshot_msgs = session.current().snapshot().agent.messages;
    let head_system = snapshot_msgs
        .iter()
        .find_map(|m| match m {
            Message::System(s) => Some(s),
            _ => None,
        })
        .expect("leading SystemMessage persisted");
    for section_name in ["subagents", "mcp_servers", "workspace"] {
        assert!(
            head_system
                .sections
                .iter()
                .any(|(name, val)| name == section_name && val.is_some()),
            "missing persisted section {section_name}"
        );
    }

    // Turn 2: deselecting `spawn_agent` emits a `("subagents", None)` removal delta.
    let without_spawn = session
        .current()
        .snapshot()
        .agent
        .active_tools
        .iter()
        .filter(|name| name.as_str() != "spawn_agent")
        .cloned()
        .collect::<Vec<_>>();
    session.current().set_active_tools(without_spawn).unwrap();
    requests.lock().unwrap().clear();
    session.current().prompt("Turn two").await.unwrap();
    let turn2_prompt = extract_system(&requests.lock().unwrap()[0]);
    assert!(!turn2_prompt.contains("Agent collaboration: spawn_agent"));
    assert!(turn2_prompt.contains("<mcp_servers>"));
    assert!(turn2_prompt.contains("<workspace>"));
    assert!(turn2_prompt.contains("DURABLE_HERMES_FACT"));
    let latest_system = session
        .current()
        .snapshot()
        .agent
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::System(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        latest_system
            .sections
            .contains(&("subagents".to_string(), None))
    );

    // Turn 3: re-activate `spawn_agent` and spawn `isolated-scout` child subagent.
    let mut with_spawn = session.current().snapshot().agent.active_tools.to_vec();
    with_spawn.push("spawn_agent".into());
    session.current().set_active_tools(with_spawn).unwrap();
    requests.lock().unwrap().clear();
    session
        .current()
        .prompt("DELEGATE_SCOUT_TURN")
        .await
        .unwrap();
    let child_prompt = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(found) = requests.lock().unwrap().iter().find_map(|req| {
                let is_child = req["messages"].as_array()?.iter().any(|m| {
                    m["role"].as_str() == Some("user")
                        && m["content"]
                            .as_str()
                            .is_some_and(|c| c.contains("CHILD_SCOUT_TASK"))
                });
                is_child.then(|| extract_system(req))
            }) {
                return found;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("child subagent request observed");

    assert!(child_prompt.contains("You are an isolated recon subagent fixture."));
    assert!(child_prompt.contains("<skills>"));
    assert!(child_prompt.contains(SKILL_NAME));
    assert!(child_prompt.contains("<cwd>"));
    assert!(child_prompt.contains("<mcp_servers>"));
    assert!(child_prompt.contains("<workspace>"));
    assert!(child_prompt.contains("DURABLE_HERMES_FACT"));
    assert!(child_prompt.contains("Collaboration identity: your exact agent id is"));
    assert!(!child_prompt.contains("PROJECT_CONTEXT_SENTINEL"));
    assert!(!child_prompt.contains("IGNORED_HERMES_CONTEXT"));
    assert!(!child_prompt.contains("<subagents>"));

    // Verify child subagent journal persisted zero unspecialized parent SystemMessage entries.
    fn collect_jsonl_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_jsonl_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    out.push(path);
                }
            }
        }
    }
    let mut all_jsonl = Vec::new();
    collect_jsonl_files(&single_root_config.agent_dir, &mut all_jsonl);
    let child_jsonl = all_jsonl
        .into_iter()
        .filter(|path| path != &session_path)
        .find_map(|path| {
            let text = fs::read_to_string(&path).ok()?;
            text.contains("CHILD_SCOUT_TASK").then_some(text)
        })
        .expect("child subagent journal must exist on disk");
    assert!(
        !child_jsonl.contains("You are a coding assistant running inside pi"),
        "child journal must not persist unspecialized parent preamble"
    );
    assert!(
        !child_jsonl.contains("\"sections\":{"),
        "child journal must suppress parent SystemMessage.sections persistence"
    );

    // Turn 4: explicit mid-chain forced prompt (running after Hermes/Subagents/MCP and before WorkspacePlugin)
    // must deliver `"EXACT_FORCED_OVERRIDE"` verbatim while keeping `"workspace"` intact in transcript sections.
    force_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    requests.lock().unwrap().clear();
    session.current().prompt("Turn four forced").await.unwrap();
    let turn4_prompt = extract_system(&requests.lock().unwrap()[0]);
    assert_eq!(turn4_prompt, "EXACT_FORCED_OVERRIDE");
    assert!(
        !fs::read_to_string(&session_path)
            .unwrap()
            .contains("EXACT_FORCED_OVERRIDE")
    );
    assert!(
        !session
            .current()
            .snapshot()
            .agent
            .messages
            .iter()
            .any(|m| matches!(
                m,
                Message::System(s) if s.sections.contains(&("workspace".to_string(), None))
            )),
        "explicit mid-chain force must not drop downstream WorkspacePlugin from transcript_sections"
    );
    force_flag.store(false, std::sync::atomic::Ordering::SeqCst);

    pi.sessions().shutdown().await.unwrap();

    // Turn 5: reopening the saved session with a single-root workspace config (removing the second root)
    // must emit a `("workspace", None)` removal delta and omit `<workspace>` from outgoing requests.
    let mut saved_lines: Vec<serde_json::Value> = fs::read_to_string(&session_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    if let Some(meta) = saved_lines[0]
        .get_mut("metadata")
        .and_then(|m| m.as_object_mut())
    {
        meta.remove("pi-rs.workspace");
    }
    let rewritten = saved_lines
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&session_path, rewritten).unwrap();

    let pi_single = Pi::builder(single_root_config).build().unwrap();
    let resumed_single = pi_single
        .sessions()
        .open_session(&session_path, Default::default())
        .await
        .unwrap();
    super::mcp_test_support::wait_for_tools(&resumed_single, &["mcp__docs__lookup"]).await;
    requests.lock().unwrap().clear();
    resumed_single
        .current()
        .prompt("Turn five single root")
        .await
        .unwrap();
    let turn5_prompt = extract_system(&requests.lock().unwrap()[0]);
    assert!(!turn5_prompt.contains("<workspace>"));
    assert!(
        resumed_single
            .current()
            .snapshot()
            .agent
            .messages
            .iter()
            .rev()
            .any(|m| matches!(
                m,
                Message::System(s) if s.sections.contains(&("workspace".to_string(), None))
            )),
        "emptying workspace section must emit (\"workspace\", None) removal delta"
    );

    pi_single.sessions().shutdown().await.unwrap();
    server.abort();
}
