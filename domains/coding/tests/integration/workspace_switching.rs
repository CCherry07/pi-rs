use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_coding::{
    AGENT_DIR_ENV_KEY, CodingContextExt, Config, CreateSessionOptionsWorkspaceExt, Features,
    PROJECT_TRUSTED_ENV_KEY, Pi, SessionHeaderWorkspaceExt,
};
use pi_plugin::{
    PresentationMode, UiCommand, UiInteraction, UiNode, UiNodeKind, UiSurfaceEvent, UiSurfaceFrame,
    UiSurfaceSnapshot,
};
use pi_session::{PluginUiBridge, PromptOutcome};
use serde_json::json;

use crate::raw_json;

#[derive(Default)]
struct WorkspaceSelectionUi {
    choices: Mutex<VecDeque<Option<&'static str>>>,
    seen_options: Mutex<Vec<Vec<String>>>,
}

impl WorkspaceSelectionUi {
    fn push_choice(&self, label: Option<&'static str>) {
        self.choices.lock().unwrap().push_back(label);
    }
}

fn find_select(node: &UiNode) -> Option<(&str, &[String])> {
    match &node.kind {
        UiNodeKind::Select { options, .. } => Some((&node.id, options)),
        UiNodeKind::Column { children, .. } | UiNodeKind::Row { children, .. } => {
            children.iter().find_map(find_select)
        }
        UiNodeKind::Panel { child, .. } | UiNodeKind::Scroll { child, .. } => find_select(child),
        _ => None,
    }
}

#[async_trait]
impl PluginUiBridge for WorkspaceSelectionUi {
    fn ui_command(&self, _owner: String, _command: UiCommand) -> Result<(), String> {
        Ok(())
    }

    async fn surface_exchange(&self, frame: UiSurfaceFrame) -> Result<UiSurfaceEvent, String> {
        let region = &frame.regions[0];
        let (node_id, options) = find_select(&region.root).expect("workspace selector");
        self.seen_options.lock().unwrap().push(options.to_vec());
        let choice = self
            .choices
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted workspace selection");
        let event = match choice {
            Some(label) => {
                let index = options
                    .iter()
                    .position(|option| option.contains(label))
                    .unwrap_or_else(|| panic!("missing '{label}' in {options:?}"));
                UiInteraction::Submit {
                    value: raw_json(&index),
                }
            }
            None => UiInteraction::Cancel,
        };
        Ok(UiSurfaceEvent::Interaction {
            revision: frame.revision,
            region_id: region.id.clone(),
            node_id: node_id.to_owned(),
            event,
            snapshot: UiSurfaceSnapshot::default(),
        })
    }
}

fn base_config(cwd: &Path, agent_dir: &Path) -> Config {
    fs::create_dir_all(agent_dir).unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"provider":"hermes","providers":{"hermes":{"reviewEnabled":false,"curator":{"enabled":false}}}}"#,
    )
    .unwrap();
    let mut config = Config::new(cwd.to_path_buf(), agent_dir.to_path_buf());
    config.features = Features::none();
    config.discover_extensions = false;
    config.load_mcp_config = false;
    config.offline = true;
    config.trust_override = Some(true);
    config
}

#[tokio::test]
async fn workspaces_json_supports_interactive_and_direct_switching_and_reload_preservation() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let ws_a = root.join("ws-alpha");
    let extra_a = root.join("extra-alpha");
    let ws_b = root.join("ws-beta");
    let shared_b = root.join("shared-beta");
    let ws_c = root.join("ws-gamma");
    let outside = root.join("outside-secret.txt");
    for dir in [&agent_dir, &ws_a, &extra_a, &ws_b, &shared_b, &ws_c] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(&outside, "SECRET").unwrap();
    fs::write(ws_b.join("inside.txt"), "BETA_OK").unwrap();

    let workspaces_path = agent_dir.join("workspaces.json");
    fs::write(
        &workspaces_path,
        json!([
            {
                "name": "alpha",
                "primaryRoot": ws_a,
                "default": true,
                "description": "Alpha project"
            },
            {
                "name": "beta",
                "primaryRoot": ws_b,
                "roots": [
                    { "name": "shared", "path": "../shared-beta" }
                ],
                "confineToRoots": true,
                "description": "Beta multi-root"
            }
        ])
        .to_string(),
    )
    .unwrap();

    let mut config = base_config(&ws_a, &agent_dir);
    config.workspace_preset = Some("alpha".into());
    config.additional_dirs = vec![extra_a.clone()];
    let initial = pi_coding::load_coding_workspace(&config).unwrap();

    let ui = Arc::new(WorkspaceSelectionUi::default());
    let host = Pi::builder(config)
        .presentation_mode(PresentationMode::Tui)
        .plugin_ui_bridge(ui.clone())
        .build()
        .unwrap();

    let initial_session_path = agent_dir.join("sessions/alpha.jsonl");
    let mut create = pi_coding::jsonl_session_options(&initial_session_path)
        .with_workspace(&initial.spec)
        .unwrap();
    if let Some(meta) = initial.session_metadata() {
        create = create.metadata(meta);
    }
    let session = host.sessions().create_session(create).await.unwrap();

    // Command completions advertise configured workspaces from workspaces.json.
    let completions = session
        .current()
        .catalog()
        .command_completions()
        .into_iter()
        .find(|entry| entry.name == "workspace")
        .expect("workspace completions");
    let top_names: Vec<&str> = completions
        .matching("")
        .into_iter()
        .map(|item| item.value.as_str())
        .collect();
    assert!(top_names.contains(&"alpha"));
    assert!(top_names.contains(&"beta"));

    // 1. Bare `/workspace` opens the interactive selector and switches to `beta`.
    ui.push_choice(Some("beta"));
    let outcome = session.current().prompt("/workspace").await.unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));

    let beta_session = session.current();
    assert_eq!(
        beta_session.catalog().env().cwd().as_deref(),
        Some(ws_b.as_path())
    );
    // Switching workspaces allocates the new session file under the target workspace's preset bucket.
    let expected_beta_dir = pi_coding::JsonlSessionRepo::new(agent_dir.join("sessions"))
        .allocate_new_in_bucket(&pi_coding::workspace_session_directory_name("beta"), &ws_b)
        .unwrap()
        .path
        .parent()
        .unwrap()
        .to_path_buf();
    assert_eq!(
        beta_session.history().session_file().unwrap().parent(),
        Some(expected_beta_dir.as_path()),
        "switched session should allocate in target workspace preset's session bucket"
    );
    // Durable header carries Pi v4 cwd + workspace metadata, never runtime-only host facts.
    let beta_header = beta_session.history().header();
    assert_eq!(beta_header.cwd().unwrap().as_deref(), Some(ws_b.as_path()));
    assert_eq!(beta_header.workspace().unwrap().unwrap().roots().len(), 2);
    let beta_header_json = serde_json::to_string(&beta_header).unwrap();
    assert!(!beta_header_json.contains(AGENT_DIR_ENV_KEY));
    assert!(!beta_header_json.contains(PROJECT_TRUSTED_ENV_KEY));

    let beta_roots: Vec<std::path::PathBuf> = beta_session
        .catalog()
        .env()
        .require_workspace()
        .unwrap()
        .roots()
        .iter()
        .map(|root| root.path.clone())
        .collect();
    assert!(beta_roots.contains(&ws_b));
    assert!(beta_roots.contains(&shared_b));
    assert!(
        !beta_roots.contains(&extra_a),
        "startup --add-dir from alpha must not leak into switched workspace beta"
    );

    // 2. Confined workspace `beta` reports its preset name, roots, and confinement via `/workspace status`.
    let mut events = beta_session.subscribe();
    let outcome = beta_session.prompt("/workspace status").await.unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));
    let status_notice = collect_last_notice(&mut events);
    assert!(status_notice.contains("Workspace: beta"), "{status_notice}");
    assert!(
        status_notice.contains("Path confinement: confined to workspace roots"),
        "{status_notice}"
    );
    assert!(
        status_notice.contains(&shared_b.display().to_string()),
        "{status_notice}"
    );

    // 3. Removing `beta` from workspaces.json must not break `/reload` of the active session
    // and must retain both the saved multi-root workspace and confinement.
    fs::write(
        &workspaces_path,
        json!([
            { "name": "alpha", "primaryRoot": ws_a },
            { "name": "gamma", "primaryRoot": ws_c }
        ])
        .to_string(),
    )
    .unwrap();
    session.reload().await.unwrap();
    let reloaded_beta = session.current();
    assert_eq!(
        reloaded_beta.catalog().env().cwd().as_deref(),
        Some(ws_b.as_path())
    );
    assert_eq!(
        reloaded_beta
            .catalog()
            .env()
            .require_workspace()
            .unwrap()
            .roots()
            .len(),
        2
    );
    let mut reloaded_events = reloaded_beta.subscribe();
    reloaded_beta.prompt("/workspace status").await.unwrap();
    let reloaded_notice = collect_last_notice(&mut reloaded_events);
    assert!(
        reloaded_notice.contains("Path confinement: confined to workspace roots"),
        "{reloaded_notice}"
    );
    assert!(
        reloaded_beta
            .runtime_inventory()
            .diagnostics()
            .iter()
            .any(|diag| diag.message.contains("beta")),
        "expected warning diagnostic when saved preset was removed from workspaces.json"
    );

    // 4. Newly added `gamma` in workspaces.json can be switched to directly via `/workspace gamma`.
    let outcome = session.current().prompt("/workspace gamma").await.unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));
    assert_eq!(
        session.current().catalog().env().cwd().as_deref(),
        Some(ws_c.as_path())
    );
    assert_eq!(
        session
            .current()
            .catalog()
            .env()
            .require_workspace()
            .unwrap()
            .roots()
            .len(),
        1
    );

    // 5. Direct switch with `/workspace switch alpha` works as well.
    let outcome = session
        .current()
        .prompt("/workspace switch alpha")
        .await
        .unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));
    assert_eq!(
        session.current().catalog().env().cwd().as_deref(),
        Some(ws_a.as_path())
    );

    host.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn same_repo_workspace_presets_override_project_settings_across_switch_and_reload() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo = root.join("shared-repo");
    let preset_skills = repo.join("preset-skills/audit-check");
    let extra_skills = repo.join("extra-skills/deploy-check");
    for dir in [&agent_dir, &repo, &preset_skills, &extra_skills] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::create_dir_all(repo.join(".pi")).unwrap();
    fs::write(
        preset_skills.join("SKILL.md"),
        "---\nname: audit-check\ndescription: Review audit skill\n---\nAudit instructions",
    )
    .unwrap();
    fs::write(
        extra_skills.join("SKILL.md"),
        "---\nname: deploy-check\ndescription: Deploy check skill\n---\nDeploy instructions",
    )
    .unwrap();

    // Global defaults + trusted project `.pi/settings.json` (which must be skipped in presets).
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "defaultThinkingLevel": "low",
            "defaultTools": ["read", "ls"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        repo.join(".pi/settings.json"),
        json!({
            "defaultThinkingLevel": "medium",
            "defaultTools": ["read", "edit"],
            "features": {
                "hashline": true,
                "skills": true
            }
        })
        .to_string(),
    )
    .unwrap();

    // Three presets in `workspaces.json` targeting the exact same `repo`:
    // `review` and `implement` carry inline `settings`; `plain` omits `settings` and still skips `.pi/settings.json`.
    let workspaces_path = agent_dir.join("workspaces.json");
    fs::write(
        &workspaces_path,
        json!([
            {
                "name": "review",
                "primaryRoot": repo,
                "default": true,
                "settings": {
                    "defaultThinkingLevel": "high",
                    "defaultTools": ["read", "grep"],
                    "skills": ["./preset-skills"]
                }
            },
            {
                "name": "implement",
                "primaryRoot": repo,
                "settings": {
                    "defaultThinkingLevel": "minimal",
                    "defaultTools": ["read", "write", "edit"],
                    "features": {
                        "hashline": true
                    }
                }
            },
            {
                "name": "plain",
                "primaryRoot": repo
            },
            {
                "name": "custom-dir",
                "primaryRoot": repo,
                "settings": {
                    "sessionDir": "./custom-ws-sessions"
                }
            }
        ])
        .to_string(),
    )
    .unwrap();

    let mut config = base_config(&repo, &agent_dir);
    config.features.hashline = true;
    config.features.skills = true;
    config.workspace_preset = Some("review".into());
    let initial = pi_coding::load_coding_workspace(&config).unwrap();

    let host = Pi::builder(config)
        .presentation_mode(PresentationMode::Tui)
        .plugin_ui_bridge(Arc::new(WorkspaceSelectionUi::default()))
        .build()
        .unwrap();

    let mut create = pi_coding::jsonl_session_options(agent_dir.join("sessions/review.jsonl"))
        .with_workspace(&initial.spec)
        .unwrap();
    if let Some(meta) = initial.session_metadata() {
        create = create.metadata(meta);
    }
    let session = host.sessions().create_session(create).await.unwrap();

    // 1. `review` preset skips `.pi/settings.json` (`features.hashline: true` from project does not leak)
    // and applies Global + `review` settings (`defaultTools`, `defaultThinkingLevel`, `skills`).
    let review_snap = session.current().snapshot();
    assert_eq!(
        review_snap.agent.thinking_level,
        pi_core::ThinkingLevel::High
    );
    assert_eq!(review_snap.agent.active_tools, vec!["read", "grep"]);
    assert!(
        !session
            .current()
            .catalog()
            .tool_specs()
            .iter()
            .any(|tool| tool.name == "hashline_edit"),
        "project .pi/settings.json features.hashline=true must not merge into a workspace preset"
    );
    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .any(|cmd| cmd.name == "skill:audit-check"),
        "expected workspace preset skill command to be registered"
    );

    // 2. Switching to `plain` (no inline `settings`) still skips `.pi/settings.json`
    // and uses Global defaults (`defaultThinkingLevel: low`, `defaultTools: ["read", "ls"]`, no `hashline_edit`).
    let outcome = session.current().prompt("/workspace plain").await.unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));
    assert_eq!(
        session.current().history().session_file().unwrap().parent(),
        Some(agent_dir.join("sessions/--workspace-plain--").as_path()),
        "switching to workspace preset `plain` should allocate inside --workspace-plain--"
    );
    let plain_snap = session.current().snapshot();
    assert_eq!(plain_snap.agent.thinking_level, pi_core::ThinkingLevel::Low);
    assert_eq!(plain_snap.agent.active_tools, vec!["read", "ls"]);
    assert!(
        !session
            .current()
            .catalog()
            .tool_specs()
            .iter()
            .any(|tool| tool.name == "hashline_edit"),
        "preset without inline settings must still skip project .pi/settings.json"
    );

    // 2b. Switching to `custom-dir` honors relative `settings.sessionDir` resolved against `cwd`.
    let outcome = session
        .current()
        .prompt("/workspace custom-dir")
        .await
        .unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));
    assert_eq!(
        session.current().history().session_file().unwrap().parent(),
        Some(repo.join("custom-ws-sessions").as_path()),
        "switching to workspace preset with settings.sessionDir should allocate directly in that directory"
    );

    // 3. Switching to `implement` on the SAME repo applies `implement` preset settings
    // and allocates inside its own `--workspace-implement--` bucket.
    let outcome = session
        .current()
        .prompt("/workspace implement")
        .await
        .unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));
    assert_eq!(
        session.current().history().session_file().unwrap().parent(),
        Some(agent_dir.join("sessions/--workspace-implement--").as_path()),
        "same-repo preset `implement` should isolate sessions in --workspace-implement--"
    );

    let impl_snap = session.current().snapshot();
    assert_eq!(
        impl_snap.agent.thinking_level,
        pi_core::ThinkingLevel::Minimal
    );
    assert_eq!(
        impl_snap.agent.active_tools,
        vec!["read", "write", "edit", "hashline_edit"]
    );
    assert!(
        session
            .current()
            .catalog()
            .tool_specs()
            .iter()
            .any(|tool| tool.name == "hashline_edit"),
        "expected workspace preset features.hashline=true to override project features.hashline=false"
    );

    // 3. Editing `implement` preset settings on disk applies catalog/feature changes on `/reload`
    // while preserving the active session's tool selection.
    fs::write(
        &workspaces_path,
        json!([
            {
                "name": "implement",
                "primaryRoot": repo,
                "settings": {
                    "defaultThinkingLevel": "medium",
                    "defaultTools": ["read", "ls"],
                    "skills": ["./extra-skills"],
                    "features": {
                        "hashline": false
                    }
                }
            }
        ])
        .to_string(),
    )
    .unwrap();

    session.reload().await.unwrap();
    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .any(|cmd| cmd.name == "skill:deploy-check"),
        "reloading session should pick up updated preset skills"
    );
    assert!(
        !session
            .current()
            .catalog()
            .tool_specs()
            .iter()
            .any(|tool| tool.name == "hashline_edit"),
        "reloading session should pick up updated preset features.hashline=false"
    );
    assert_eq!(
        session.current().snapshot().agent.active_tools,
        vec!["read", "write", "edit", "ls"]
    );

    // 4. Editing `implement` settings on disk and running `/workspace implement` starts a fresh
    // session with the updated `defaultTools` instead of treating it as a no-op.
    fs::write(
        &workspaces_path,
        json!([
            {
                "name": "implement",
                "primaryRoot": repo,
                "settings": {
                    "defaultThinkingLevel": "medium",
                    "defaultTools": ["read"]
                }
            }
        ])
        .to_string(),
    )
    .unwrap();
    let outcome = session
        .current()
        .prompt("/workspace implement")
        .await
        .unwrap();
    assert!(matches!(outcome, PromptOutcome::Handled));
    assert_eq!(
        session.current().snapshot().agent.active_tools,
        vec!["read"]
    );

    host.sessions().shutdown().await.unwrap();
}

fn collect_last_notice(subscription: &mut pi_session::AgentSessionSubscription) -> String {
    let mut notices = Vec::new();
    while let Ok(revisioned) = subscription.events.try_recv() {
        if let pi_session::AgentSessionEvent::PluginNotice { message, .. } = revisioned.event {
            notices.push(message);
        }
    }
    notices.pop().expect("expected PluginNotice event")
}
