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

#[tokio::test]
async fn multi_root_workspace_renders_metadata_instructions_and_lazily_loads_supplemental_agents_md()
 {
    let temp = tempfile::tempdir().unwrap();
    let web = temp.path().join("ad_web");
    let cdp = temp.path().join("oe_cdp");
    std::fs::create_dir_all(web.join("src")).unwrap();
    std::fs::create_dir_all(cdp.join("services/order")).unwrap();
    std::fs::write(web.join("AGENTS.md"), "WEB_PRIMARY_RULES").unwrap();
    std::fs::write(web.join("src/index.ts"), "export const app = 1;\n").unwrap();
    std::fs::write(cdp.join("AGENTS.md"), "CDP_ROOT_RULES").unwrap();
    std::fs::write(cdp.join("services/order/AGENTS.md"), "CDP_ORDER_RULES").unwrap();
    std::fs::write(
        cdp.join("services/order/handler.go"),
        "package order\nfunc Handle() {}\n",
    )
    .unwrap();
    std::fs::write(
        cdp.join("services/order/model.go"),
        "package order\ntype Order struct{}\n",
    )
    .unwrap();

    let providers: Arc<Mutex<Vec<Arc<ScriptedProvider>>>> = Arc::new(Mutex::new(Vec::new()));
    let providers_clone = Arc::clone(&providers);

    let cdp_handler = cdp.join("services/order/handler.go");
    let cdp_model = cdp.join("services/order/model.go");
    let cdp_agents = cdp.join("AGENTS.md");

    let agent = Agent::builder(ModelSelection::new("scripted", "test"))
        .unwrap()
        .preamble("Fullstack coding agent.")
        .provider(move || {
            let plugin = ScriptedProviderPlugin::scripted([
                // Turn 1: read primary root (must not trigger supplemental lazy load)
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "call-web",
                    "read",
                    raw_json_value(&json!({"path": "src/index.ts"})),
                )]),
                // Turn 2: first read inside supplemental root (must lazily inject root + nested AGENTS.md)
                ScriptedTurn::ToolCalls(vec![ToolCall::new(
                    "call-cdp-1",
                    "read",
                    raw_json_value(&json!({"path": cdp_handler})),
                )]),
                // Turn 3: second read in same supplemental directory + direct read of AGENTS.md (no duplicate injection)
                ScriptedTurn::ToolCalls(vec![
                    ToolCall::new(
                        "call-cdp-2",
                        "read",
                        raw_json_value(&json!({"path": cdp_model})),
                    ),
                    ToolCall::new(
                        "call-cdp-agents",
                        "read",
                        raw_json_value(&json!({"path": cdp_agents})),
                    ),
                ]),
                ScriptedTurn::Text("Done.".into()),
            ]);
            providers_clone.lock().unwrap().push(plugin.provider());
            plugin
        })
        .provider(|| TestCatalogPlugin)
        .build();

    let spec_roots = vec![
        pi_plugin_workspace::WorkspaceRoot::external("primary", "ad_web", &web)
            .with_description("Ad core frontend"),
        pi_plugin_workspace::WorkspaceRoot::external("cdp", "oe_cdp", &cdp)
            .with_description("Core backend service"),
    ];
    let spec = pi_plugin_workspace::WorkspaceSpec::new(
        spec_roots,
        pi_plugin_workspace::WorkspaceRootId::new("primary"),
        &web,
    )
    .unwrap();

    let session = agent
        .session()
        .plugin(
            WorkspacePlugin::from_spec(spec)
                .read_only()
                .lazy_root_context_files(true)
                .active_workspace_name("ad-fullstack")
                .active_workspace_description("Ad frontend + backend")
                .workspace_instructions(
                    temp.path().join("workspace.md"),
                    "ad_web calls oe_cdp via BFF.",
                ),
        )
        .open()
        .await
        .unwrap();

    let response = session.prompt("Inspect web and cdp").await.unwrap();
    assert_eq!(response.text(), "Done.");

    let requests = {
        let guard = providers.lock().unwrap();
        guard[0].requests()
    };
    assert_eq!(requests.len(), 4);

    // P0 + P2: verify system prompt has workspace description, primary tag, root description,
    // [AGENTS.md] hint, tool path guidance, and <workspace_instructions>, without eager CDP rules.
    let system_prompt = &requests[0].system_prompt;
    assert!(system_prompt.contains("Workspace: \"ad-fullstack\" — Ad frontend + backend"));
    assert!(system_prompt.contains("\"ad_web\" (primary):"));
    assert!(system_prompt.contains("Ad core frontend"));
    assert!(system_prompt.contains("\"oe_cdp\":"));
    assert!(system_prompt.contains("Core backend service [AGENTS.md]"));
    assert!(system_prompt.contains("default tool searches (grep, find, ls)"));
    assert!(system_prompt.contains("<workspace_instructions"));
    assert!(system_prompt.contains("ad_web calls oe_cdp via BFF."));
    assert!(!system_prompt.contains("CDP_ROOT_RULES"));
    assert!(!system_prompt.contains("CDP_ORDER_RULES"));

    // Turn 1 result (primary root read): must NOT contain CDP rules.
    let turn1_transcript = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(turn1_transcript.contains("export const app = 1;"));
    assert!(!turn1_transcript.contains("CDP_ROOT_RULES"));
    assert!(!turn1_transcript.contains("CDP_ORDER_RULES"));

    // Turn 2 result (first supplemental root read): MUST lazily inject both root and nested AGENTS.md.
    let turn2_transcript = serde_json::to_string(&requests[2].messages).unwrap();
    assert!(turn2_transcript.contains("func Handle()"));
    assert!(turn2_transcript.contains("CDP_ROOT_RULES"));
    assert!(turn2_transcript.contains("CDP_ORDER_RULES"));

    // Turn 3 result (subsequent supplemental root read): must NOT inject a second copy.
    let turn3_transcript = serde_json::to_string(&requests[3].messages).unwrap();
    assert_eq!(turn3_transcript.matches("CDP_ORDER_RULES").count(), 1);
    // CDP_ROOT_RULES appears once from Turn 2 lazy injection and once from explicit read of AGENTS.md.
    assert_eq!(turn3_transcript.matches("CDP_ROOT_RULES").count(), 2);

    agent.shutdown().await.unwrap();
}
