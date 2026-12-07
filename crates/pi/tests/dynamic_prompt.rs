use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pi::{
    AgentHarness, AgentHarnessBuilder, CreateSessionOptions, Environment,
    InMemorySessionRepository, ModelSelection, PreparedSystemPrompt, PromptContext, PromptOutput,
    SessionRepository, SystemPrompt,
};
use pi_test_support::{
    ScriptedProvider, ScriptedProviderPlugin, ScriptedTurn, TestToolsPlugin, raw_json_value,
};
use serde_json::json;

const POLICY_DIR_KEY: &str = "domain.policyDir";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rendered {
    policy: String,
    tools: Vec<String>,
    policy_dir: PathBuf,
}

#[derive(Clone, Default)]
struct Domain {
    prepares: Arc<AtomicUsize>,
    registrations: Arc<AtomicUsize>,
    rendered: Arc<Mutex<Vec<Rendered>>>,
    providers: Arc<Mutex<Vec<Arc<ScriptedProvider>>>>,
}

impl Domain {
    fn builder(&self) -> AgentHarnessBuilder {
        let source = self.clone();
        let registrations = Arc::clone(&self.registrations);
        let providers = Arc::clone(&self.providers);
        AgentHarness::builder(ModelSelection::new("scripted", "test"), "static fallback")
            .system_prompt(SystemPrompt::dynamic(move |env: &Environment| {
                source.prepares.fetch_add(1, Ordering::SeqCst);
                let policy_dir = env
                    .metadata::<PathBuf>(POLICY_DIR_KEY)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "missing domain.policyDir metadata".to_string())?;
                // Domain-owned IO: the SDK does not choose a filename or discover this resource.
                let policy = std::fs::read_to_string(policy_dir.join("policy.txt"))
                    .map_err(|error| error.to_string())?;
                if policy == "invalid-prepare" {
                    return Err("policy preparation failed".into());
                }
                let prepared_dir = policy_dir.clone();
                let rendered = Arc::clone(&source.rendered);
                let mut prepared = PreparedSystemPrompt::new(move |context: PromptContext<'_>| {
                    let live_dir = context
                        .env
                        .metadata::<PathBuf>(POLICY_DIR_KEY)
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "missing domain.policyDir metadata".to_string())?;
                    assert_eq!(live_dir, prepared_dir);
                    let tools = context
                        .active_tools
                        .iter()
                        .map(|tool| tool.name.clone())
                        .collect::<Vec<_>>();
                    if policy == "invalid-render" {
                        return Err("policy render failed".into());
                    }
                    if policy == "echo-only" && tools != ["echo"] {
                        return Err("policy permits only echo".into());
                    }
                    if policy == "delay-only" && tools != ["delay"] {
                        return Err("policy permits only delay".into());
                    }
                    if policy == "requires-delay" && !tools.iter().any(|tool| tool == "delay") {
                        return Err("policy requires delay".into());
                    }
                    if policy != "allow-empty" && tools.is_empty() {
                        return Err(
                            "this policy requires selected tools on its first render".into()
                        );
                    }
                    rendered.lock().unwrap().push(Rendered {
                        policy: policy.clone(),
                        tools: tools.clone(),
                        policy_dir: prepared_dir.clone(),
                    });
                    Ok(PromptOutput {
                        system_prompt: format!(
                            "{policy}; tools={}; dir={}",
                            tools.join(","),
                            live_dir.display()
                        ),
                        options: Some(raw_json_value(&json!({"policy": policy, "tools": tools}))),
                        ..Default::default()
                    })
                });
                prepared.resource_options = Some(raw_json_value(
                    &json!({"policyFile": policy_dir.join("policy.txt")}),
                ));
                Ok(prepared)
            }))
            .plugin_factory(move || {
                registrations.fetch_add(1, Ordering::SeqCst);
                TestToolsPlugin::new()
            })
            .provider_factory(move || {
                let plugin = ScriptedProviderPlugin::scripted(
                    (0..5).map(|_| ScriptedTurn::Text("Domain response".into())),
                );
                providers.lock().unwrap().push(plugin.provider());
                plugin
            })
    }

    fn requests(&self, generation: usize) -> Vec<pi_plugin::ProviderRequest> {
        self.providers.lock().unwrap()[generation].requests()
    }
}

fn policy(root: &Path, content: &str) {
    std::fs::write(root.join("policy.txt"), content).unwrap();
}

fn create_in_policy_dir(
    policy_dir: &Path,
    repo: &InMemorySessionRepository,
    id: &str,
) -> CreateSessionOptions {
    CreateSessionOptions::backend_spec(repo.create_backend_spec(id).unwrap())
        .session_id(id.to_string())
        .metadata_entry(POLICY_DIR_KEY, &policy_dir)
        .unwrap()
}

fn legacy_header(id: &str, policy_dir: &Path) -> pi_session::SessionHeader {
    let mut header = pi_session::SessionHeader::new(id);
    header
        .set_metadata_value(POLICY_DIR_KEY, Some(&policy_dir))
        .unwrap();
    header
}

#[tokio::test]
async fn first_render_uses_registered_tools_or_the_exact_explicit_selection() {
    let directory = tempfile::tempdir().unwrap();
    policy(directory.path(), "version-1");
    for selection in [
        None,
        Some(vec!["echo".into(), "delay".into(), "echo".into()]),
    ] {
        let repo = InMemorySessionRepository::new();
        let domain = Domain::default();
        let builder = domain.builder().session_repository(repo.clone());
        let harness = match selection {
            Some(tools) => builder.active_tools(tools).build(),
            None => builder.build(),
        };
        let session = harness
            .sessions()
            .create_session(create_in_policy_dir(directory.path(), &repo, "session"))
            .await
            .unwrap();
        let expected = session.current().snapshot().agent.active_tools;
        assert!(!expected.is_empty());
        assert_eq!(domain.rendered.lock().unwrap()[0].tools, expected);
        assert_eq!(domain.rendered.lock().unwrap().len(), 1);
        let options: serde_json::Value =
            serde_json::from_str(session.current().catalog().prompt_options().unwrap().get())
                .unwrap();
        assert_eq!(options["tools"], json!(expected));
        assert_eq!(domain.prepares.load(Ordering::SeqCst), 1);
        assert_eq!(domain.registrations.load(Ordering::SeqCst), 1);
        if expected.len() == 2 {
            assert_eq!(expected, ["echo", "delay"]);
        }
        session
            .current()
            .prompt("Use the configured policy.")
            .await
            .unwrap();
        assert_eq!(
            domain.requests(0)[0]
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>(),
            expected
        );
        harness.sessions().shutdown().await.unwrap();
    }

    policy(directory.path(), "allow-empty");
    let repo = InMemorySessionRepository::new();
    let domain = Domain::default();
    let harness = domain
        .builder()
        .session_repository(repo.clone())
        .active_tools(Vec::new())
        .build();
    let session = harness
        .sessions()
        .create_session(create_in_policy_dir(directory.path(), &repo, "empty"))
        .await
        .unwrap();
    assert!(session.current().snapshot().agent.active_tools.is_empty());
    assert!(domain.rendered.lock().unwrap()[0].tools.is_empty());
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn frozen_prompt_inputs_survive_tool_changes_and_turns_until_reload() {
    let directory = tempfile::tempdir().unwrap();
    policy(directory.path(), "version-1");
    let repo = InMemorySessionRepository::new();
    let domain = Domain::default();
    let harness = domain.builder().session_repository(repo.clone()).build();
    let session = harness
        .sessions()
        .create_session(create_in_policy_dir(directory.path(), &repo, "session"))
        .await
        .unwrap();
    session.current().prompt("First question.").await.unwrap();
    policy(directory.path(), "echo-only");
    session.current().set_active_tools(["echo"]).unwrap();
    session.current().prompt("Second question.").await.unwrap();
    session.current().prompt("Third question.").await.unwrap();
    assert_eq!(domain.prepares.load(Ordering::SeqCst), 1);
    for request in domain.requests(0) {
        assert!(request.system_prompt.starts_with("version-1;"));
    }
    let options: serde_json::Value =
        serde_json::from_str(session.current().catalog().prompt_options().unwrap().get()).unwrap();
    assert_eq!(options["tools"], json!(["echo"]));

    session.reload().await.unwrap();
    assert_eq!(domain.prepares.load(Ordering::SeqCst), 2);
    assert_eq!(domain.registrations.load(Ordering::SeqCst), 2);
    assert_eq!(session.current().snapshot().agent.active_tools, ["echo"]);
    session
        .current()
        .prompt("Question after reload.")
        .await
        .unwrap();
    assert!(
        domain.requests(1)[0]
            .system_prompt
            .starts_with("echo-only; tools=echo;")
    );
    let child = session
        .launch_isolated_session(pi_plugin::IsolatedSessionRequest::new(
            pi_core::CustomMessageContent::Text("Inherit the selected domain capability.".into()),
        ))
        .await
        .unwrap();
    session.wait_for_isolated_session(&child).await.unwrap();
    assert!(
        domain.requests(2)[0]
            .system_prompt
            .starts_with("echo-only; tools=echo;")
    );
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_preparation_or_render_preserves_the_live_session_and_journal() {
    let directory = tempfile::tempdir().unwrap();
    policy(directory.path(), "version-1");
    let repo = InMemorySessionRepository::new();
    let domain = Domain::default();
    let harness = domain.builder().session_repository(repo.clone()).build();
    let session = harness
        .sessions()
        .create_session(create_in_policy_dir(directory.path(), &repo, "session"))
        .await
        .unwrap();
    session.current().prompt("Start.").await.unwrap();
    session.current().set_active_tools(["echo"]).unwrap();
    for invalid in ["invalid-prepare", "invalid-render"] {
        let previous = session.current();
        let saved = repo.open("session").unwrap().encode_jsonl().unwrap();
        let prompt = previous.snapshot().agent.system_prompt.clone();
        policy(directory.path(), invalid);
        assert!(session.reload().await.is_err());
        assert!(Arc::ptr_eq(&previous, &session.current()));
        assert_eq!(repo.open("session").unwrap().encode_jsonl().unwrap(), saved);
        assert_eq!(session.current().snapshot().agent.system_prompt, prompt);
        assert_eq!(session.current().snapshot().agent.active_tools, ["echo"]);
        session
            .current()
            .prompt("Continue with the valid generation.")
            .await
            .unwrap();
    }
    assert!(
        domain
            .requests(0)
            .iter()
            .all(|request| request.system_prompt.starts_with("version-1;"))
    );
    harness.sessions().shutdown().await.unwrap();

    policy(directory.path(), "echo-only");
    let domain = Domain::default();
    let harness = domain.builder().session_repository(repo.clone()).build();
    let session = harness
        .sessions()
        .open_session("session", Default::default())
        .await
        .unwrap();
    let saved = repo.open("session").unwrap().encode_jsonl().unwrap();
    let prompt = session.current().snapshot().agent.system_prompt.clone();
    assert!(session.current().set_active_tools(["delay"]).is_err());
    assert_eq!(repo.open("session").unwrap().encode_jsonl().unwrap(), saved);
    assert_eq!(session.current().snapshot().agent.system_prompt, prompt);
    assert_eq!(session.current().snapshot().agent.active_tools, ["echo"]);
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_prepares_current_domain_resources_in_the_saved_environment_and_restores_tools() {
    let directory = tempfile::tempdir().unwrap();
    let orders = directory.path().join("orders");
    std::fs::create_dir(&orders).unwrap();
    policy(&orders, "version-1");
    let repo = InMemorySessionRepository::new();
    let domain = Domain::default();
    let harness = domain.builder().session_repository(repo.clone()).build();
    let session = harness
        .sessions()
        .create_session(create_in_policy_dir(&orders, &repo, "session"))
        .await
        .unwrap();
    let id = session.current().history().id().to_owned();
    session.current().set_active_tools(["echo"]).unwrap();
    session
        .current()
        .prompt("Persist this conversation.")
        .await
        .unwrap();
    harness.sessions().shutdown().await.unwrap();

    policy(&orders, "echo-only");
    let current_domain = Domain::default();
    let resumed_harness = current_domain
        .builder()
        .session_repository(repo.clone())
        .build();
    let resumed = resumed_harness
        .sessions()
        .open_session("session", Default::default())
        .await
        .unwrap();
    assert_eq!(resumed.current().history().id(), id);
    assert_eq!(
        resumed
            .current()
            .catalog()
            .env()
            .metadata::<PathBuf>(POLICY_DIR_KEY)
            .unwrap(),
        Some(orders.clone())
    );
    assert_eq!(resumed.current().snapshot().agent.active_tools, ["echo"]);
    assert!(
        current_domain
            .rendered
            .lock()
            .unwrap()
            .iter()
            .all(|rendered| rendered.policy_dir == orders && rendered.policy == "echo-only")
    );
    assert_eq!(current_domain.prepares.load(Ordering::SeqCst), 1);
    resumed
        .current()
        .prompt("Use the current domain policy.")
        .await
        .unwrap();
    assert!(
        current_domain.requests(0)[0]
            .system_prompt
            .starts_with("echo-only; tools=echo;")
    );
    resumed_harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn unknown_explicit_tools_fail_before_first_render_and_persistence() {
    let directory = tempfile::tempdir().unwrap();
    policy(directory.path(), "version-1");
    let repo = InMemorySessionRepository::new();
    let domain = Domain::default();
    let harness = domain
        .builder()
        .session_repository(repo.clone())
        .active_tools(vec!["unknown".into()])
        .build();
    let result = harness
        .sessions()
        .create_session(create_in_policy_dir(directory.path(), &repo, "session"))
        .await;
    assert!(result.err().unwrap().to_string().contains("unknown"));
    assert!(domain.rendered.lock().unwrap().is_empty());
    assert!(repo.open("session").is_err());
}

#[tokio::test]
async fn legacy_journal_without_tool_selection_renders_defaults_and_additions_together() {
    let directory = tempfile::tempdir().unwrap();
    policy(directory.path(), "requires-delay");
    let repo = InMemorySessionRepository::new();
    let log = repo
        .create_store(legacy_header("legacy-tools", directory.path()))
        .unwrap();
    assert!(log.context().unwrap().active_tool_names.is_none());
    drop(log);
    let domain = Domain::default();
    let harness = domain
        .builder()
        .session_repository(repo.clone())
        .active_tools(vec!["echo".into()])
        .session_options(
            pi_session::AgentSessionOptions::default()
                .additional_active_tools(vec!["delay".into(), "removed-addition".into()]),
        )
        .build();
    let session = harness
        .sessions()
        .open_session("legacy-tools", Default::default())
        .await
        .unwrap();
    assert_eq!(
        session.current().snapshot().agent.active_tools,
        ["echo", "delay"]
    );
    assert!(
        domain
            .rendered
            .lock()
            .unwrap()
            .iter()
            .all(|rendered| rendered.tools == ["echo", "delay"])
    );
    session
        .current()
        .prompt("Use both configured capabilities.")
        .await
        .unwrap();
    assert_eq!(
        domain.requests(0)[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["echo", "delay"]
    );
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_journal_keeps_explicit_caller_tools_strict_before_first_render() {
    let directory = tempfile::tempdir().unwrap();
    policy(directory.path(), "requires-delay");
    let repo = InMemorySessionRepository::new();
    let log = repo
        .create_store(legacy_header("legacy-unknown", directory.path()))
        .unwrap();
    let saved = log.encode_jsonl().unwrap();
    drop(log);
    let domain = Domain::default();
    let harness = domain
        .builder()
        .session_repository(repo.clone())
        .active_tools(vec!["unknown-explicit".into()])
        .session_options(
            pi_session::AgentSessionOptions::default()
                .additional_active_tools(vec!["delay".into()]),
        )
        .build();
    let result = harness
        .sessions()
        .open_session("legacy-unknown", Default::default())
        .await;
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("unknown-explicit")
    );
    assert!(domain.rendered.lock().unwrap().is_empty());
    assert_eq!(
        repo.open("legacy-unknown").unwrap().encode_jsonl().unwrap(),
        saved
    );
    harness.sessions().shutdown().await.unwrap();
}

#[tokio::test]
async fn accepted_recovery_writes_determine_first_render_without_mutating_a_rejected_journal() {
    use pi_session::{
        ActiveToolsEntry, LaneRecordEntry, MAIN_LANE, NewLaneRecord, OperationIntent,
        ProvisionedEntry, SessionEntry,
    };

    let directory = tempfile::tempdir().unwrap();
    let repo = InMemorySessionRepository::new();
    let log = repo
        .create_store(legacy_header("interrupted-tools", directory.path()))
        .unwrap();
    let anchor = log
        .append_session_record(SessionEntry::ActiveToolsChange(ActiveToolsEntry {
            active_tool_names: vec!["echo".into()],
        }))
        .unwrap();
    log.append_record(NewLaneRecord {
        id: "interrupted-run".into(),
        lane: MAIN_LANE.into(),
        record: LaneRecordEntry::OperationStarted {
            source_leaf_id: Some(anchor.id.clone()),
            intent: OperationIntent::Run {
                original_prompt: Vec::new(),
                initial_messages: Vec::new(),
                system_prompt_override: None,
                resume_data: None,
            },
        }
        .into(),
    })
    .unwrap();
    log.append_record(NewLaneRecord {
        id: "accepted-selection".into(),
        lane: MAIN_LANE.into(),
        record: LaneRecordEntry::WriteDeferred {
            run_id: "interrupted-run".into(),
            target: ProvisionedEntry {
                id: "recovered-selection".into(),
                entry: SessionEntry::ActiveToolsChange(ActiveToolsEntry {
                    active_tool_names: vec!["delay".into()],
                })
                .into(),
            },
        }
        .into(),
    })
    .unwrap();
    let saved = log.encode_jsonl().unwrap();
    drop(log);

    policy(directory.path(), "invalid-render");
    let domain = Domain::default();
    let harness = domain.builder().session_repository(repo.clone()).build();
    assert!(
        harness
            .sessions()
            .open_session("interrupted-tools", Default::default())
            .await
            .is_err()
    );
    assert_eq!(
        repo.open("interrupted-tools")
            .unwrap()
            .encode_jsonl()
            .unwrap(),
        saved
    );
    assert!(harness.sessions().sessions().is_empty());
    let unchanged = repo.open("interrupted-tools").unwrap();
    assert!(unchanged.get_entry("recovered-selection").is_none());
    assert_eq!(
        unchanged
            .find_open_operations(MAIN_LANE, None)
            .unwrap()
            .len(),
        1
    );
    drop(unchanged);

    policy(directory.path(), "delay-only");
    let session = harness
        .sessions()
        .open_session("interrupted-tools", Default::default())
        .await
        .unwrap();
    assert_eq!(session.current().snapshot().agent.active_tools, ["delay"]);
    assert_eq!(domain.rendered.lock().unwrap().len(), 1);
    assert!(
        domain
            .rendered
            .lock()
            .unwrap()
            .iter()
            .all(|rendered| rendered.tools == ["delay"])
    );
    assert!(
        session
            .current()
            .history()
            .get_entry("recovered-selection")
            .is_some()
    );
    assert!(
        session
            .current()
            .history()
            .find_open_operations(MAIN_LANE, None)
            .unwrap()
            .is_empty()
    );
    // Reopening performs no provider work and commits the already-accepted write only once.
    assert!(domain.requests(1).is_empty());
    harness.sessions().shutdown().await.unwrap();
}
