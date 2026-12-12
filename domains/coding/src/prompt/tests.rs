use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use pi::runtime::{AgentOptions, PiRuntime};
use pi::skills::{SkillInfo, SkillsPlugin};
use pi_core::{Message, SystemMessage};

use super::render::build_system_prompt_sections;
use super::{
    BuildSystemPromptOptions, CodingSystemPrompt, ContextFile, ResourceLoaderOptions,
    build_system_prompt,
};
use crate::test_support::{json_value, raw_json as test_raw_json};

struct OptionsDispatcher(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl pi_js_plugin::JsCallbackDispatcher for OptionsDispatcher {
    async fn invoke(
        &self,
        invocation: pi_js_plugin::JsInvocation,
        _: pi_plugin::PluginContextHandle,
    ) -> Result<serde_json::Value, pi_js_plugin::JsCallbackError> {
        let mode = self.0.load(Ordering::SeqCst);
        let event = &invocation.payload["event"];
        assert_eq!(event["supportsSystemPromptOptions"], true);
        let mut options = event["systemPromptOptions"].clone();
        if invocation.callback_id == "first" {
            options["appendSystemPrompt"] = serde_json::json!("first addendum");
            if mode < 2 {
                options["sections"]["extra"] = serde_json::json!("run section");
            } else {
                options["selectedTools"] = serde_json::json!(["write", "missing", "write"]);
                options["sections"] = serde_json::json!({});
            }
            return Ok(serde_json::json!({"__systemPromptOptions":options}));
        }
        let prompt = event["systemPrompt"].as_str().unwrap();
        assert!(prompt.contains("<addendum>\nfirst addendum\n</addendum>"));
        assert_eq!(prompt.contains("<skills>"), mode < 2);
        assert_eq!(
            event["activeTools"],
            if mode < 2 {
                serde_json::json!(["read"])
            } else {
                serde_json::json!(["write"])
            }
        );
        options["appendSystemPrompt"] = serde_json::json!("second addendum");
        if mode == 3 {
            Ok(
                serde_json::json!({"__systemPromptOptions":options,"systemPrompt":"exact forced prompt"}),
            )
        } else {
            Ok(serde_json::json!({"__systemPromptOptions":options}))
        }
    }
}

fn options_runtime(
    stage: Arc<AtomicUsize>,
    cwd: &std::path::Path,
    provider: pi_test_support::ScriptedProviderPlugin,
) -> PiRuntime {
    let manifest = serde_json::from_value(serde_json::json!({
        "generationId":"prompt-options",
        "agentPlugins":[{"id":"prompt-options","hooks":[
            {"name":"before_agent_start","callbackId":"first"},
            {"name":"before_agent_start","callbackId":"second"}
        ]}]
    }))
    .unwrap();
    let generation =
        pi_js_plugin::JsPluginGeneration::prepare(manifest, Arc::new(OptionsDispatcher(stage)))
            .unwrap();
    let mut builder = PiRuntime::builder()
        .env(crate::workspace_environment(
            crate::WorkspaceSpec::from_cwd(cwd),
        ))
        .provider(provider)
        .plugin(pi_plugin_read::ReadPlugin)
        .plugin(pi_plugin_write::WritePlugin)
        .plugin(SkillsPlugin::from_skills([SkillInfo::from_file(
            "inspect",
            "Inspect the project",
            cwd.join("inspect/SKILL.md"),
            "body",
        )]))
        .agent_options(AgentOptions {
            active_tools: vec!["read".into()],
            ..Default::default()
        })
        .system_prompt(CodingSystemPrompt::default().into());
    for plugin in generation.plugins() {
        builder = builder.plugin_arc(plugin);
    }
    builder.build().unwrap()
}

#[tokio::test]
async fn mutable_hook_options_persist_section_deltas_and_resume_without_repeating_them() {
    use pi::session::{AgentSession, AgentSessionOptions, CompactionSettings};
    use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("session.jsonl");
    let stage = Arc::new(AtomicUsize::new(0));
    let plugin =
        ScriptedProviderPlugin::scripted((0..5).map(|_| ScriptedTurn::Text("done".into())));
    let provider = plugin.provider();
    let runtime = options_runtime(Arc::clone(&stage), directory.path(), plugin);
    let options = || {
        AgentSessionOptions::default().compaction(CompactionSettings {
            enabled: false,
            ..Default::default()
        })
    };
    let session = AgentSession::create_with_spec(
        runtime,
        pi_session_jsonl::JsonlJournalBackend::deferred_spec(&path),
        options(),
    )
    .await
    .unwrap();
    assert!(!path.exists());
    session.prompt("first").await.unwrap();
    assert!(path.exists());
    let first = session.snapshot().agent.messages;
    assert!(matches!(first.first(), Some(Message::System(_))));
    assert!(matches!(first.get(1), Some(Message::User(_))));
    let system = first
        .iter()
        .filter(|message| matches!(message, Message::System(_)))
        .collect::<Vec<_>>();
    assert_eq!(system.len(), 1);
    let Message::System(system) = system[0] else {
        unreachable!()
    };
    assert!(system.sections.iter().any(|(name, _)| name == "skills"));
    assert!(SystemMessage::fold("", &first).contains("second addendum"));
    assert!(!SystemMessage::fold("", &first).contains("first addendum"));
    stage.store(1, Ordering::SeqCst);
    session.prompt("unchanged").await.unwrap();
    assert_eq!(
        session
            .snapshot()
            .agent
            .messages
            .iter()
            .filter(|message| matches!(message, Message::System(_)))
            .count(),
        1
    );

    stage.store(2, Ordering::SeqCst);
    session.prompt("change selection").await.unwrap();
    let snapshot = session.snapshot();
    assert_eq!(snapshot.agent.active_tools, ["write"]);
    let last = snapshot
        .agent
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::System(message) => Some(message),
            _ => None,
        })
        .unwrap();
    assert!(last.sections.contains(&("skills".into(), None)));
    assert!(last.sections.contains(&("extra".into(), None)));
    assert!(
        !last
            .sections
            .iter()
            .any(|(name, _)| name == "docs" || name == "preamble")
    );
    let request = provider.requests().last().unwrap().clone();
    assert_eq!(
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["write"]
    );
    assert!(!SystemMessage::fold(&request.system_prompt, &request.messages).contains("<skills>"));

    stage.store(3, Ordering::SeqCst);
    session.prompt("force").await.unwrap();
    let request = provider.requests().last().unwrap().clone();
    assert!(request.system_prompt.is_empty());
    assert_eq!(
        SystemMessage::fold(&request.system_prompt, &request.messages),
        "exact forced prompt"
    );
    assert_eq!(
        request
            .messages
            .iter()
            .filter(|message| matches!(message, Message::System(_)))
            .count(),
        1
    );
    assert_eq!(
        SystemMessage::current_tools(&request.messages)
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["write"]
    );
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("exact forced prompt")
    );
    session.shutdown().await;

    stage.store(2, Ordering::SeqCst);
    let plugin = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("resumed".into())]);
    let provider = plugin.provider();
    let resumed = AgentSession::open_store(
        options_runtime(stage, directory.path(), plugin),
        pi_session_jsonl::open_jsonl_handle(&path).unwrap(),
        options(),
    )
    .await
    .unwrap();
    assert_eq!(resumed.snapshot().agent.active_tools, ["write"]);
    let before = resumed
        .snapshot()
        .agent
        .messages
        .iter()
        .filter(|message| matches!(message, Message::System(_)))
        .count();
    resumed.prompt("resume").await.unwrap();
    assert_eq!(
        resumed
            .snapshot()
            .agent
            .messages
            .iter()
            .filter(|message| matches!(message, Message::System(_)))
            .count(),
        before
    );
    let request = provider.requests().pop().unwrap();
    assert!(request.system_prompt.is_empty());
    assert!(SystemMessage::fold("", &request.messages).contains("second addendum"));
    resumed.shutdown().await;
}

struct ForcedSectionDeltaDispatcher;

#[async_trait::async_trait]
impl pi_js_plugin::JsCallbackDispatcher for ForcedSectionDeltaDispatcher {
    async fn invoke(
        &self,
        invocation: pi_js_plugin::JsInvocation,
        _: pi_plugin::PluginContextHandle,
    ) -> Result<serde_json::Value, pi_js_plugin::JsCallbackError> {
        let mut options = invocation.payload["event"]["systemPromptOptions"].clone();
        options["sections"]["forced_turn_delta"] = serde_json::json!("persisted behind force");
        Ok(serde_json::json!({
            "__systemPromptOptions": options,
            "systemPrompt": "exact forced prompt"
        }))
    }
}

#[tokio::test]
async fn forced_prompt_persists_underlying_section_deltas_without_persisting_forced_text() {
    use pi::session::{AgentSession, AgentSessionOptions, CompactionSettings};
    use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("forced-sections.jsonl");
    let manifest = serde_json::from_value(serde_json::json!({
        "generationId": "forced-section-delta",
        "agentPlugins": [{"id": "forced-section-delta", "hooks": [
            {"name": "before_agent_start", "callbackId": "force"}
        ]}]
    }))
    .unwrap();
    let generation =
        pi_js_plugin::JsPluginGeneration::prepare(manifest, Arc::new(ForcedSectionDeltaDispatcher))
            .unwrap();
    let plugin = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".into())]);
    let provider = plugin.provider();
    let mut builder = PiRuntime::builder()
        .env(crate::workspace_environment(
            crate::WorkspaceSpec::from_cwd(directory.path()),
        ))
        .provider(plugin)
        .plugin(pi_plugin_read::ReadPlugin)
        .agent_options(AgentOptions {
            active_tools: vec!["read".into()],
            ..Default::default()
        })
        .system_prompt(CodingSystemPrompt::default().into());
    for js_plugin in generation.plugins() {
        builder = builder.plugin_arc(js_plugin);
    }
    let session = AgentSession::create_with_spec(
        builder.build().unwrap(),
        pi_session_jsonl::JsonlJournalBackend::deferred_spec(&path),
        AgentSessionOptions::default().compaction(CompactionSettings {
            enabled: false,
            ..Default::default()
        }),
    )
    .await
    .unwrap();

    session.prompt("run forced").await.unwrap();

    let request = provider.requests().last().unwrap().clone();
    assert!(request.system_prompt.is_empty());
    assert_eq!(
        SystemMessage::fold(&request.system_prompt, &request.messages),
        "exact forced prompt"
    );
    assert_eq!(
        SystemMessage::current_tools(&request.messages)
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["read"]
    );
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("exact forced prompt")
    );
    let snapshot = session.snapshot();
    let persisted_system = snapshot
        .agent
        .messages
        .iter()
        .find_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
        .expect("underlying structured sections must still be persisted");
    assert!(persisted_system.sections.contains(&(
        "forced_turn_delta".into(),
        Some("<forced_turn_delta>\npersisted behind force\n</forced_turn_delta>".into())
    )));
    session.shutdown().await;
}

#[test]
fn only_cwd_normalizes_backslashes_while_docs_context_and_skills_preserve_native_paths() {
    let options = BuildSystemPromptOptions {
        cwd: r"C:\repo\project".into(),
        readme_path: Some(r"C:\pi\README.md".into()),
        docs_path: Some(r"C:\pi\docs".into()),
        examples_path: Some(r"C:\pi\examples".into()),
        context_files: vec![super::ContextFile {
            path: r"C:\repo\project\AGENTS.md".into(),
            content: "win rules".into(),
        }],
        skills: vec![pi::skills::SkillPromptEntry {
            name: "win-skill".into(),
            description: "Windows skill".into(),
            file_path: r"C:\skills\win-skill\SKILL.md".into(),
            base_dir: r"C:\skills\win-skill".into(),
            source_info: serde_json::Value::Null,
            disable_model_invocation: false,
        }],
        ..BuildSystemPromptOptions::default()
    };
    let rendered = super::build_system_prompt(&options).unwrap();
    assert!(rendered.contains("<cwd>\nC:/repo/project\n</cwd>"));
    assert!(rendered.contains(r"- Main documentation: C:\pi\README.md"));
    assert!(rendered.contains(r"- Additional docs: C:\pi\docs"));
    assert!(rendered.contains(r"- Examples: C:\pi\examples"));
    assert!(rendered.contains(r#"<project_instructions path="C:\repo\project\AGENTS.md">"#));
    assert!(rendered.contains(r"<location>C:\skills\win-skill\SKILL.md</location>"));
}

#[tokio::test]
async fn hidden_read_declaration_uses_indirect_skill_instructions() {
    use pi_plugin_codemode::{CodemodeMode, CodemodeOptions, ConfiguredCodemodePlugin};
    use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};

    let directory = tempfile::tempdir().unwrap();
    let plugin = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".into())]);
    let provider = plugin.provider();
    let runtime = PiRuntime::builder()
        .env(crate::workspace_environment(
            crate::WorkspaceSpec::from_cwd(directory.path()),
        ))
        .provider(plugin)
        .plugin(pi_plugin_read::ReadPlugin)
        .plugin(ConfiguredCodemodePlugin::new(CodemodeOptions {
            mode: CodemodeMode::Only,
            ..Default::default()
        }))
        .plugin(SkillsPlugin::from_skills([SkillInfo::from_file(
            "inspect",
            "Inspect the project",
            directory.path().join("inspect/SKILL.md"),
            "body",
        )]))
        .agent_options(AgentOptions {
            active_tools: vec!["read".into(), "codemode".into()],
            ..Default::default()
        })
        .system_prompt(CodingSystemPrompt::default().into())
        .build()
        .unwrap();
    assert_eq!(
        json_value(&runtime.prompt_options().unwrap())["hiddenTools"],
        serde_json::json!(["read"])
    );

    runtime.prompt("inspect").await.unwrap();

    let request = provider.requests().pop().unwrap();
    assert_eq!(
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["codemode"]
    );
    let prompt = SystemMessage::fold(&request.system_prompt, &request.messages);
    assert!(prompt.contains("<skills>"));
    assert!(prompt.contains("Load a skill's file when the task matches its description."));
    assert!(!prompt.contains("Use the read tool to load a skill's file"));
    assert!(!prompt.contains("Use read to examine files instead of cat or sed."));
    assert!(!prompt.contains("- read: Read file contents"));
    assert!(
        request.tools[0]
            .description
            .contains("declare const tools: { read(")
    );
    assert_eq!(runtime.agent().state().active_tools, ["read", "codemode"]);
}

#[tokio::test]
async fn resources_are_frozen_until_reload_and_prompt_options_follow_active_tools() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    let agent_dir = root.path().join("agent");
    std::fs::create_dir_all(cwd.join(".pi")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(cwd.join("AGENTS.md"), "original project rules").unwrap();
    std::fs::write(cwd.join(".pi/SYSTEM.md"), "untrusted project prompt").unwrap();
    std::fs::write(agent_dir.join("APPEND_SYSTEM.md"), "global addendum").unwrap();
    let runtime = PiRuntime::builder()
        .env(crate::workspace_environment(
            crate::WorkspaceSpec::from_cwd(&cwd),
        ))
        .provider(pi_test_support::ScriptedProviderPlugin::scripted([
            pi_test_support::ScriptedTurn::Text("done".into()),
        ]))
        .plugin(pi_plugin_read::ReadPlugin)
        .plugin(pi_plugin_write::WritePlugin)
        .agent_options(AgentOptions {
            active_tools: vec!["read".to_string()],
            ..AgentOptions::default()
        })
        .system_prompt(
            CodingSystemPrompt::default()
                .resources(ResourceLoaderOptions::new("ignored", &agent_dir))
                .into(),
        )
        .build()
        .unwrap();

    let prompt = runtime.agent().state().system_prompt;
    assert!(prompt.starts_with("You are a coding assistant running inside pi"));
    assert!(prompt.contains("- read: Read file contents"));
    assert!(prompt.contains("Use read to examine files instead of cat or sed."));
    assert!(!prompt.contains("- write: Create or overwrite files"));
    assert!(prompt.contains("original project rules"));
    assert!(prompt.contains("global addendum"));
    assert!(!prompt.contains("untrusted project prompt"));
    assert!(prompt.contains(&format!("<cwd>\n{}\n</cwd>", cwd.display())));
    let options = json_value(&runtime.prompt_options().unwrap());
    assert_eq!(options["selectedTools"], serde_json::json!(["read"]));
    assert_eq!(options["cwd"], serde_json::json!(cwd));
    let mut edited_options = options;
    edited_options["selectedTools"] = serde_json::json!(["write", "read", "write", "missing"]);
    let edited_prompt = runtime
        .agent()
        .render_system_prompt_options(test_raw_json(&edited_options))
        .unwrap();
    assert!(edited_prompt.find("- read:").unwrap() < edited_prompt.find("- write:").unwrap());
    assert_eq!(edited_prompt.matches("- write:").count(), 1);
    assert_eq!(runtime.active_tools(), ["read"]);
    assert_eq!(
        json_value(&runtime.resource_options().unwrap())["cwd"],
        serde_json::json!(cwd)
    );
    assert!(runtime.resource_diagnostics().is_empty());

    std::fs::write(cwd.join("AGENTS.md"), "updated project rules").unwrap();
    runtime.set_active_tools(["write"]).unwrap();
    let prompt = runtime.agent().state().system_prompt;
    assert!(prompt.contains("- write: Create or overwrite files"));
    assert!(!prompt.contains("- read: Read file contents"));
    assert!(prompt.contains("original project rules"));
    assert!(!prompt.contains("updated project rules"));
    assert_eq!(
        json_value(&runtime.prompt_options().unwrap())["selectedTools"],
        serde_json::json!(["write"])
    );

    runtime.reload().await.unwrap();
    let prompt = runtime.agent().state().system_prompt;
    assert!(prompt.contains("updated project rules"));
    assert!(!prompt.contains("original project rules"));
    assert!(prompt.contains("- write: Create or overwrite files"));
    assert!(runtime.agent().context_request_usage().is_none());
    runtime.prompt("inspect context").await.unwrap();
    let usage = runtime.agent().context_request_usage().unwrap();
    let memory = usage
        .categories
        .iter()
        .find(|part| part.category == pi_core::ContextCategory::MemoryFiles)
        .unwrap();
    assert!(
        memory
            .items
            .iter()
            .any(|item| item.name.ends_with("AGENTS.md") && item.tokens > 0)
    );
}

#[test]
fn default_prompt_has_ordered_current_pi_sections() {
    let options = BuildSystemPromptOptions {
        selected_tools: vec!["read".into(), "bash".into()],
        tool_snippets: BTreeMap::from([
            ("read".into(), "Read file contents".into()),
            ("bash".into(), "Execute bash commands".into()),
        ]),
        tool_guidelines: BTreeMap::from([
            ("read".into(), vec!["Use read first.".into()]),
            ("bash".into(), vec!["Use bash safely.".into()]),
        ]),
        cwd: "/project".into(),
        append_system_prompt: "Additional instructions".into(),
        context_files: vec![ContextFile {
            path: "/project/AGENTS.md".into(),
            content: "Repository rules".into(),
        }],
        readme_path: Some("/pi/README.md".into()),
        docs_path: Some("/pi/docs".into()),
        examples_path: Some("/pi/examples".into()),
        ..Default::default()
    };
    let sections = build_system_prompt_sections(&options).unwrap();
    assert_eq!(
        sections
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        [
            "preamble",
            "tools",
            "rules",
            "docs",
            "addendum",
            "project_context",
            "cwd"
        ]
    );
    assert_eq!(
        sections[0].1,
        "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code."
    );
    assert_eq!(
        sections[1].1,
        "<tools>\n- read: Read file contents\n- bash: Execute bash commands\n\nAdditional tools may be available.\n</tools>"
    );
    assert_eq!(
        sections[2].1,
        "<rules>\n- Use bash for file operations like ls, rg, find\n- Use read first.\n- Use bash safely.\n- Be concise in your responses\n- Show file paths clearly when working with files\n</rules>"
    );
    assert!(
        sections[3]
            .1
            .contains("MCP servers (docs/mcp.md), codemode scripts")
    );
    assert!(
        sections[3]
            .1
            .contains("- Main documentation: /pi/README.md")
    );
    assert_eq!(
        sections[5].1,
        "<project_context>\nProject-specific instructions and guidelines:\n\n<project_instructions path=\"/project/AGENTS.md\">\nRepository rules\n</project_instructions>\n</project_context>"
    );
    assert_eq!(
        build_system_prompt(&options).unwrap(),
        sections
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}

#[test]
fn hidden_tools_leave_neither_snippets_nor_guidelines() {
    let options = BuildSystemPromptOptions {
        selected_tools: vec!["read".into(), "bash".into()],
        hidden_tools: vec!["read".into()],
        tool_snippets: BTreeMap::from([
            ("read".into(), "read snippet".into()),
            ("bash".into(), "bash snippet".into()),
        ]),
        tool_guidelines: BTreeMap::from([
            ("read".into(), vec!["read-specific rule".into()]),
            ("bash".into(), vec!["bash-specific rule".into()]),
        ]),
        ..Default::default()
    };
    let prompt = build_system_prompt(&options).unwrap();
    assert!(!prompt.contains("read snippet"));
    assert!(!prompt.contains("read-specific rule"));
    assert!(prompt.contains("bash snippet"));
    assert!(prompt.contains("bash-specific rule"));
}

#[test]
fn section_overrides_preserve_builtin_positions_and_validate_names() {
    let mut options: BuildSystemPromptOptions = serde_json::from_str(
        r#"{
        "customPrompt":"custom", "cwd":"/project",
        "sections":{"z_extra":"first","cwd":"overridden","a_extra":"last","ignored":""}
    }"#,
    )
    .unwrap();
    let sections = build_system_prompt_sections(&options).unwrap();
    assert_eq!(
        sections
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["preamble", "cwd", "z_extra", "a_extra"]
    );
    assert_eq!(sections[1].1, "<cwd>\noverridden\n</cwd>");
    for name in ["preamble", "", "Uppercase", "a/b", "a>injected", "1first"] {
        options.sections = vec![(name.into(), "value".into())];
        assert_eq!(
            build_system_prompt(&options),
            Err(format!("Invalid system prompt section name: {name}"))
        );
    }
    options.force_system_prompt = Some(String::new());
    assert_eq!(build_system_prompt(&options).unwrap(), "");
}

#[test]
fn powershell_guidance_tracks_the_selected_shells() {
    for (tools, expected) in [
        (
            vec!["powershell"],
            "Use PowerShell for file operations like listing, searching, and finding files",
        ),
        (
            vec!["bash", "powershell"],
            "Use bash or PowerShell for file operations like listing, searching, and finding files",
        ),
    ] {
        let prompt = build_system_prompt(&BuildSystemPromptOptions {
            selected_tools: tools.into_iter().map(str::to_string).collect(),
            ..Default::default()
        })
        .unwrap();
        assert!(prompt.contains(expected));
    }
    let prompt = build_system_prompt(&BuildSystemPromptOptions {
        selected_tools: vec!["powershell".into(), "find".into()],
        ..Default::default()
    })
    .unwrap();
    assert!(!prompt.contains("file operations like"));
}

#[test]
fn custom_prompt_still_appends_context_and_cwd() {
    let prompt = build_system_prompt(&BuildSystemPromptOptions {
        custom_prompt: Some("custom".into()),
        selected_tools: vec!["read".into()],
        append_system_prompt: "append".into(),
        cwd: "/tmp/project".into(),
        context_files: vec![ContextFile {
            path: "AGENTS.md".into(),
            content: "rules".into(),
        }],
        ..Default::default()
    })
    .unwrap();
    assert!(prompt.starts_with("custom\n\n<addendum>\nappend\n</addendum>"));
    assert!(prompt.contains("<project_context>"));
    assert!(prompt.ends_with("<cwd>\n/tmp/project\n</cwd>"));
}

#[test]
fn guidelines_are_ordered_and_deduplicated() {
    let prompt = build_system_prompt(&BuildSystemPromptOptions {
        selected_tools: vec!["bash".into()],
        prompt_guidelines: vec!["x".into(), "x".into()],
        cwd: ".".into(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(prompt.matches("- x").count(), 1);
    assert!(prompt.find("Use bash for file operations").unwrap() < prompt.find("- x").unwrap());
}
