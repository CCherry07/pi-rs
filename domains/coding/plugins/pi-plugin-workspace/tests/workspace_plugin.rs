use std::sync::{Arc, Mutex};

use pi::{Agent, ModelSelection};
use pi_core::{ModelSpec, PluginId, ToolCall};
use pi_plugin::{ProviderPlugin, ProviderRegisterContext};
use pi_plugin_workspace::WorkspacePlugin;
use pi_test_support::{ScriptedProvider, ScriptedProviderPlugin, ScriptedTurn, raw_json_value};
use serde_json::json;

struct TestCatalogPlugin;

#[pi_plugin::provider_plugin]
impl ProviderPlugin for TestCatalogPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("workspace-test-catalog")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_model(ModelSpec::new("scripted", "test", "Test", "scripted"))
    }
}

#[tokio::test]
async fn session_scoped_readonly_workspace_binds_tools_discovers_agents_md_and_blocks_escapes() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "Always preserve ledger invariants.").unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn balance() -> i64 { 42 }\n").unwrap();
    let outside = temp.path().join("outside-secret.txt");
    std::fs::write(&outside, "TOP_SECRET").unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, repo.join("symlink-secret.txt")).unwrap();

    let providers: Arc<Mutex<Vec<Arc<ScriptedProvider>>>> = Arc::new(Mutex::new(Vec::new()));
    let providers_clone = Arc::clone(&providers);

    let agent = Agent::builder(ModelSelection::new("scripted", "test"))
        .unwrap()
        .preamble("Audit the repository.")
        .provider(move || {
            #[allow(unused_mut)]
            let mut calls = vec![
                ToolCall::new(
                    "call-read-ok",
                    "read",
                    raw_json_value(&json!({"path": "src/lib.rs"})),
                ),
                ToolCall::new(
                    "call-read-parent",
                    "read",
                    raw_json_value(&json!({"path": "../outside-secret.txt"})),
                ),
            ];
            #[cfg(unix)]
            calls.push(ToolCall::new(
                "call-read-symlink",
                "read",
                raw_json_value(&json!({"path": "symlink-secret.txt"})),
            ));
            let plugin = ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(calls),
                ScriptedTurn::Text("Audit complete.".into()),
            ]);
            providers_clone.lock().unwrap().push(plugin.provider());
            plugin
        })
        .provider(|| TestCatalogPlugin)
        .build();

    let session = agent
        .session()
        .plugin(
            WorkspacePlugin::local(&repo)
                .read_only()
                .confine_to_roots(true)
                .load_context_files(true),
        )
        .open()
        .await
        .unwrap();

    let registered_tools: Vec<String> = session
        .raw()
        .current()
        .catalog()
        .tool_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(registered_tools.contains(&"read".to_string()));
    assert!(registered_tools.contains(&"grep".to_string()));
    assert!(registered_tools.contains(&"find".to_string()));
    assert!(registered_tools.contains(&"ls".to_string()));
    assert!(!registered_tools.contains(&"write".to_string()));
    assert!(!registered_tools.contains(&"edit".to_string()));

    let response = session.prompt("Inspect src/lib.rs").await.unwrap();
    assert_eq!(response.text(), "Audit complete.");

    let requests = {
        let guard = providers.lock().unwrap();
        guard[0].requests()
    };
    assert_eq!(requests.len(), 2);
    let system_prompt = &requests[0].system_prompt;
    assert!(system_prompt.contains("Working directory:"));
    assert!(system_prompt.contains("confined to this workspace directory"));
    assert!(system_prompt.contains("Always preserve ledger invariants."));

    let transcript = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(transcript.contains("pub fn balance() -> i64 { 42 }"));
    assert!(!transcript.contains("TOP_SECRET"));
    assert!(transcript.contains("resolves outside confined workspace roots"));

    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn read_write_confined_workspace_allows_nested_new_files_and_rejects_bash_registration() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let invalid_agent = Agent::builder(ModelSelection::new("scripted", "test"))
        .unwrap()
        .provider(|| ScriptedProviderPlugin::scripted([]))
        .provider(|| TestCatalogPlugin)
        .plugin(
            WorkspacePlugin::local(&repo)
                .read_write()
                .confine_to_roots(true)
                .with_bash(true),
        )
        .build();
    let err = invalid_agent.session().open().await.err().unwrap();
    assert!(
        err.to_string()
            .contains("cannot enable bash tool on a confined WorkspacePlugin")
    );

    let agent = Agent::builder(ModelSelection::new("scripted", "test"))
        .unwrap()
        .provider(|| {
            ScriptedProviderPlugin::scripted([
                ScriptedTurn::ToolCalls(vec![
                    ToolCall::new(
                        "call-write-inside",
                        "write",
                        raw_json_value(&json!({
                            "path": "nested/created.txt",
                            "content": "hello workspace\n"
                        })),
                    ),
                    ToolCall::new(
                        "call-write-outside",
                        "write",
                        raw_json_value(&json!({
                            "path": "../escaped.txt",
                            "content": "should not exist\n"
                        })),
                    ),
                ]),
                ScriptedTurn::Text("Write checks finished.".into()),
            ])
        })
        .provider(|| TestCatalogPlugin)
        .plugin(
            WorkspacePlugin::local(&repo)
                .read_write()
                .confine_to_roots(true),
        )
        .build();

    let reply = agent.prompt("Create nested file").await.unwrap();
    assert_eq!(reply.text(), "Write checks finished.");
    assert_eq!(
        std::fs::read_to_string(repo.join("nested/created.txt")).unwrap(),
        "hello workspace\n"
    );
    assert!(!temp.path().join("escaped.txt").exists());

    agent.shutdown().await.unwrap();
}
