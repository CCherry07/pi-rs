use super::*;
use std::path::PathBuf;

#[tokio::test]
async fn allowed_tool_scope_survives_deselection_and_reload_without_widening() {
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([]))
        .plugin_factory(TestToolsPlugin::new)
        .allowed_tools(vec!["echo".into()])
        .allowed_tools(vec!["echo".into(), "delay".into()])
        .agent_options(AgentOptions {
            active_tools: vec!["echo".into(), "delay".into()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();
    assert_eq!(runtime.active_tools(), ["echo"]);
    assert_eq!(
        runtime
            .tool_specs()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["echo"]
    );
    assert!(runtime.set_active_tools(["delay"]).is_err());
    runtime.set_active_tools(Vec::<String>::new()).unwrap();
    runtime.reload().await.unwrap();
    assert!(runtime.active_tools().is_empty());
    assert!(runtime.set_active_tools(["delay"]).is_err());
    runtime.set_active_tools(["echo"]).unwrap();
    assert_eq!(runtime.active_tools(), ["echo"]);
}

#[tokio::test]
async fn prepared_configuration_pins_generation_and_prompt_until_commit() {
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([ScriptedTurn::Text(
            "done".into(),
        )]))
        .plugin(TestToolsPlugin::new())
        .agent_options(AgentOptions {
            active_tools: vec!["echo".into()],
            ..AgentOptions::default()
        })
        .system_prompt(SystemPrompt::dynamic(|_: &Environment| {
            Ok(PreparedSystemPrompt::new(|context: PromptContext<'_>| {
                let tools = context
                    .active_tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>();
                Ok(PromptOutput {
                    system_prompt: tools.join(","),
                    options: Some(named_string_array("tools", &tools)),
                    ..Default::default()
                })
            }))
        }))
        .build()
        .unwrap();
    let prepare = || {
        runtime
            .prepare_configuration(RuntimeConfigurationPatch {
                active_tools: Some(vec!["delay".into(), "delay".into()]),
                ..RuntimeConfigurationPatch::default()
            })
            .unwrap()
    };
    let prepared = prepare();
    assert_eq!(prepared.configuration().active_tools, ["delay"]);
    assert_eq!(runtime.active_tools(), ["echo"]);
    assert_eq!(runtime.agent().state().system_prompt, "echo");
    assert_eq!(
        json_member(&runtime.prompt_options().unwrap(), "tools")
            .get()
            .as_bytes(),
        br#"["echo"]"#
    );
    assert!(matches!(
        runtime.set_thinking_level(ThinkingLevel::High),
        Err(RuntimeError::Busy)
    ));
    assert!(
        runtime
            .agent()
            .configure(AgentConfigurationPatch::default())
            .is_err()
    );
    let mut reload = Box::pin(runtime.reload());
    assert!(futures::poll!(&mut reload).is_pending());
    drop(reload);
    drop(prepared);
    assert_eq!(runtime.active_tools(), ["echo"]);
    assert_eq!(runtime.agent().state().system_prompt, "echo");

    let prepared = prepare();
    let mut prompt = Box::pin(runtime.prompt("start after commit"));
    assert!(futures::poll!(&mut prompt).is_pending());
    prepared.commit();
    prompt.await.unwrap();
    assert_eq!(runtime.active_tools(), ["delay"]);
    assert_eq!(
        json_member(&runtime.prompt_options().unwrap(), "tools")
            .get()
            .as_bytes(),
        br#"["delay"]"#
    );
    runtime.reload().await.unwrap();
    assert_eq!(runtime.active_tools(), ["delay"]);
}
use pi_agent::{AgentEventListener, AgentOptions};
use pi_core::{
    AgentEvent, ContentBlock, CustomMessage, CustomMessageContent, Message, PluginId,
    ResponseMetadata, StopReason, StreamEvent, TextContent, ToolCall, Usage, UserMessage,
};
use pi_plugin::{
    AgentEndEvent, AgentPluginContext, AgentStartEvent, BeforeAgentStartEvent,
    BeforeAgentStartPatch, BeforeProviderRequestEvent, Command, CommandError, ContextEvent,
    ContextPatch, InputContext, InputEvent, InputPatch, MessageEndEvent, MessageEndPatch,
    MessageStartEvent, MessageUpdateEvent, Plugin, PluginError, Provider, ProviderCallContext,
    ProviderError, ProviderPlugin, ProviderPluginContext, ProviderRegisterContext, ProviderStream,
    RegisterContext, ToolCallBlock, ToolCallEvent, ToolCallPatch, ToolExecutionEndEvent,
    ToolExecutionStartEvent, ToolExecutionUpdateEvent, ToolResultEvent, ToolResultPatch,
    TurnEndEvent, TurnStartEvent,
};
use pi_test_support::{
    RawValueExt, ScriptedProviderPlugin, ScriptedTurn, TestToolsPlugin, raw_json, raw_json_member,
    raw_json_value,
};
use serde_json::value::RawValue;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

fn provider_payload(model: &ModelId, messages: usize) -> Arc<RawValue> {
    raw_json_value(&serde_json::json!({
        "model": model.as_str(),
        "messages": messages,
    }))
}

fn with_hook_generation(
    payload: &Arc<RawValue>,
    generation: u64,
) -> Result<Arc<RawValue>, PluginError> {
    let mut payload: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(payload.get())
            .map_err(|error| PluginError::Failure(error.to_string()))?;
    payload.insert("hook_generation".into(), generation.into());
    Ok(raw_json_value(&payload))
}

fn json_member(document: &Arc<RawValue>, expected: &str) -> Arc<RawValue> {
    raw_json_member(document, expected)
        .unwrap()
        .unwrap_or_else(|| panic!("missing {expected}"))
}

fn json_string_member(document: &Arc<RawValue>, expected: &str) -> String {
    let value = json_member(document, expected);
    serde_json::from_str(value.get()).unwrap()
}

fn named_string_array(name: &str, values: &[impl AsRef<str>]) -> Arc<RawValue> {
    let values = values
        .iter()
        .map(|value| serde_json::Value::String(value.as_ref().to_owned()))
        .collect();
    raw_json_value(&serde_json::Value::Object(
        [(name.to_owned(), serde_json::Value::Array(values))]
            .into_iter()
            .collect(),
    ))
}

fn domain_prompt_options(
    revision: usize,
    names: &[String],
    cwd: &std::path::Path,
) -> Arc<RawValue> {
    raw_json_value(&serde_json::json!({
        "revision": revision,
        "selectedTools": names,
        "cwd": cwd.to_string_lossy(),
    }))
}

fn revision_options(revision: usize) -> Arc<RawValue> {
    raw_json_value(&serde_json::json!({ "revision": revision }))
}

fn option_wire_eq(left: Option<&Arc<RawValue>>, right: Option<&Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.wire_eq(right),
        (None, None) => true,
        _ => false,
    }
}

struct DuplicatePlugin;

#[pi_plugin::plugin]
impl Plugin for DuplicatePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("duplicate")
    }
}

struct IdOnlyPlugin(&'static str);

#[pi_plugin::plugin]
impl Plugin for IdOnlyPlugin {
    fn id(&self) -> PluginId {
        PluginId::new(self.0)
    }
}

#[test]
fn pinned_and_factory_sources_preserve_builder_order() {
    let runtime = PiRuntime::builder()
        .plugin(IdOnlyPlugin("first"))
        .plugin_factory(|| IdOnlyPlugin("second"))
        .plugin(IdOnlyPlugin("third"))
        .build()
        .unwrap();

    assert_eq!(
        runtime.plugin_order(),
        vec![
            PluginId::new("first"),
            PluginId::new("second"),
            PluginId::new("third"),
        ]
    );
}

#[test]
fn duplicate_plugin_ids_fail_runtime_construction() {
    let error = match PiRuntime::builder()
        .plugin(DuplicatePlugin)
        .plugin(DuplicatePlugin)
        .build()
    {
        Ok(_) => panic!("duplicate plugin IDs must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("duplicate plugin id"));
}

#[test]
fn duplicate_provider_plugin_ids_fail_runtime_construction() {
    let error = match PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([]))
        .provider(ScriptedProviderPlugin::scripted([]))
        .build()
    {
        Ok(_) => panic!("duplicate provider plugin IDs must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("duplicate provider plugin id"));
}

#[tokio::test]
async fn reload_rebuilds_factory_backed_provider_plugins() {
    let builds = Arc::new(AtomicUsize::new(0));
    let builds_for_factory = Arc::clone(&builds);
    let runtime = PiRuntime::builder()
        .provider_factory(move || {
            builds_for_factory.fetch_add(1, Ordering::SeqCst);
            ScriptedProviderPlugin::scripted([])
        })
        .build()
        .unwrap();

    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.provider_plugin_order(),
        vec![PluginId::new("scripted-provider")]
    );
    let report = runtime.reload().await.unwrap();
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    assert_eq!(
        report.provider_plugin_order,
        vec![PluginId::new("scripted-provider")]
    );
}

struct GenerationCatalogPlugin {
    name: String,
}

struct HookedProvider {
    payloads: Arc<Mutex<Vec<Arc<RawValue>>>>,
}

#[async_trait::async_trait]
impl Provider for HookedProvider {
    fn id(&self) -> ProviderId {
        ProviderId::new("hooked")
    }

    async fn stream(
        &self,
        request: ProviderRequest,
        context: ProviderCallContext,
        signal: AbortSignal,
    ) -> Result<ProviderStream, ProviderError> {
        let payload = context
            .before_provider_request(
                &signal,
                provider_payload(&request.model, request.messages.len()),
            )
            .await?;
        self.payloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(payload);
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::Start {
                metadata: ResponseMetadata::new(
                    ProviderId::new("hooked"),
                    request.model,
                    "fixture",
                    0,
                ),
            }),
            Ok(StreamEvent::TextStart { content_index: 0 }),
            Ok(StreamEvent::TextDelta {
                content_index: 0,
                delta: "ok".to_string(),
            }),
            Ok(StreamEvent::TextEnd {
                content_index: 0,
                text_signature: None,
            }),
            Ok(StreamEvent::Done {
                reason: StopReason::Stop,
                usage: Usage::default(),
            }),
        ])))
    }
}

struct HookedProviderPlugin {
    provider: Arc<HookedProvider>,
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for HookedProviderPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("hook-fixture")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_provider(self.provider.clone())
    }

    async fn before_provider_request(
        &self,
        context: ProviderPluginContext,
        event: BeforeProviderRequestEvent,
    ) -> std::result::Result<Option<Arc<RawValue>>, PluginError> {
        Ok(Some(with_hook_generation(
            &event.payload,
            context.generation(),
        )?))
    }
}

#[pi_plugin::provider_plugin]
impl ProviderPlugin for GenerationCatalogPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("generation-models")
    }

    fn register(&self, context: &mut ProviderRegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_model(ModelSpec::new(
            "scripted",
            "test",
            self.name.clone(),
            "scripted",
        ))
    }
}

#[tokio::test]
async fn reload_rebuilds_model_catalog_provider_plugins_in_the_same_generation() {
    let builds = Arc::new(AtomicUsize::new(0));
    let builds_for_factory = Arc::clone(&builds);
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([]))
        .provider_factory(move || GenerationCatalogPlugin {
            name: format!(
                "generation-{}",
                builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1
            ),
        })
        .build()
        .unwrap();

    assert_eq!(runtime.models()[0].name, "generation-1");
    let report = runtime.reload().await.unwrap();
    assert_eq!(runtime.models()[0].name, "generation-2");
    assert_eq!(
        report.provider_plugin_order,
        vec![
            PluginId::new("scripted-provider"),
            PluginId::new("generation-models")
        ]
    );
}

#[tokio::test]
async fn provider_plugin_request_hook_runs_through_the_agent_generation() {
    let payloads = Arc::new(Mutex::new(Vec::new()));
    let runtime = PiRuntime::builder()
        .provider(HookedProviderPlugin {
            provider: Arc::new(HookedProvider {
                payloads: Arc::clone(&payloads),
            }),
        })
        .agent_options(AgentOptions {
            provider_id: ProviderId::new("hooked"),
            model_id: ModelId::new("model"),
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    runtime.prompt("hello").await.unwrap();

    let payloads = payloads
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(payloads.len(), 1);
    assert_eq!(
        json_member(&payloads[0], "model").get().as_bytes(),
        br#""model""#
    );
    assert_eq!(json_member(&payloads[0], "messages").get().as_bytes(), b"1");
    assert_eq!(
        json_member(&payloads[0], "hook_generation")
            .get()
            .as_bytes(),
        b"1"
    );
}

struct GenerationPlugin {
    value: usize,
    duplicate_command: bool,
}

#[pi_plugin::plugin]
impl Plugin for GenerationPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("generation")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_command(Arc::new(GenerationCommand(self.value)))?;
        if self.duplicate_command {
            context.register_command(Arc::new(GenerationCommand(self.value)))?;
        }
        Ok(())
    }
}

struct GenerationCommand(usize);

#[async_trait::async_trait]
impl Command for GenerationCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "generation".to_string(),
            description: "Returns the runtime generation fixture".to_string(),
            argument_hint: None,
        }
    }

    async fn execute(
        &self,
        _context: CommandContext,
        _arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        Ok(CommandOutcome::TransformInput(self.0.to_string()))
    }
}

async fn generation_command(runtime: &PiRuntime) -> String {
    let Some(CommandOutcome::TransformInput(value)) =
        runtime.execute_command("/generation").await.unwrap()
    else {
        panic!("expected generation command transformation")
    };
    value
}

struct SuffixInputPlugin;

#[pi_plugin::plugin]
impl Plugin for SuffixInputPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("suffix-input")
    }

    async fn input(
        &self,
        _context: InputContext,
        event: InputEvent,
    ) -> Result<InputPatch, PluginError> {
        Ok(InputPatch::Transform {
            text: format!("{}|input", event.text),
            images: None,
        })
    }
}

#[derive(Clone)]
struct MultimodalInputPlugin {
    events: Arc<Mutex<Vec<InputEvent>>>,
}

#[pi_plugin::plugin]
impl Plugin for MultimodalInputPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("multimodal-input")
    }

    async fn input(
        &self,
        _context: InputContext,
        event: InputEvent,
    ) -> Result<InputPatch, PluginError> {
        self.events.lock().unwrap().push(event.clone());
        Ok(if event.streaming_behavior.is_none() {
            InputPatch::Transform {
                text: format!("{}|image", event.text),
                images: Some(vec![ImageContent {
                    data: "aW1hZ2U=".to_string(),
                    mime_type: "image/png".to_string(),
                }]),
            }
        } else {
            InputPatch::Continue
        })
    }
}

#[tokio::test]
async fn prepared_input_keeps_its_timestamp_across_delayed_run_admission() {
    for images in [
        None,
        Some(vec![ImageContent {
            data: "aW1hZ2U=".into(),
            mime_type: "image/png".into(),
        }]),
    ] {
        let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".into())]);
        let provider = scripted.provider();
        let runtime = PiRuntime::builder().provider(scripted).build().unwrap();
        let PreparedTextSubmission::Agent(prepared) = runtime
            .prepare_submission_after_command("input".into(), "input".into(), images)
            .await
            .unwrap()
        else {
            panic!("expected prepared text")
        };
        let expected = prepared.user_message();
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        assert!(now_ms() > expected.timestamp_ms);
        prepared.run().await.unwrap();
        assert_eq!(provider.requests()[0].messages[0], Message::User(expected));
    }
}

#[tokio::test]
async fn input_hook_images_reach_the_provider_and_streaming_metadata_reaches_hooks() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let submitted_image = ImageContent {
        data: "c3VibWl0dGVk".to_string(),
        mime_type: "image/jpeg".to_string(),
    };
    let queued_image = ImageContent {
        data: "cXVldWVk".to_string(),
        mime_type: "image/webp".to_string(),
    };
    let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".to_string())]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .plugin(MultimodalInputPlugin {
            events: Arc::clone(&events),
        })
        .provider(scripted)
        .build()
        .unwrap();

    let PreparedTextSubmission::Agent(prepared) = runtime
        .prepare_submission_after_command(
            "review".to_string(),
            "review".to_string(),
            Some(vec![submitted_image.clone()]),
        )
        .await
        .unwrap()
    else {
        panic!("expected an agent submission");
    };
    prepared.run().await.unwrap();
    let QueuedTextOutcome::Message { images, .. } = runtime
        .process_queued_input(
            "follow",
            Some(vec![queued_image.clone()]),
            InputStreamingBehavior::FollowUp,
        )
        .await
        .unwrap()
    else {
        panic!("expected a queued message");
    };

    assert!(
        matches!(&provider.requests()[0].messages[0], Message::User(user)
        if matches!(&user.content[..], [ContentBlock::Text(text), ContentBlock::Image(image)]
            if text.text == "review|image"
                && image.data == "aW1hZ2U="
                && image.mime_type == "image/png"))
    );
    assert_eq!(images, vec![queued_image.clone()]);
    let events = events.lock().unwrap();
    assert_eq!(events[0].source, InputSource::Interactive);
    assert_eq!(events[0].streaming_behavior, None);
    assert_eq!(events[0].images, Some(vec![submitted_image]));
    assert_eq!(events[1].source, InputSource::Interactive);
    assert_eq!(
        events[1].streaming_behavior,
        Some(InputStreamingBehavior::FollowUp)
    );
    assert_eq!(events[1].images, Some(vec![queued_image]));
}

#[tokio::test]
async fn command_transforms_continue_through_input_hooks() {
    let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".to_string())]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .plugin(GenerationPlugin {
            value: 7,
            duplicate_command: false,
        })
        .plugin(SuffixInputPlugin)
        .provider(scripted)
        .build()
        .unwrap();

    let outcome = runtime.submit_text("/generation").await.unwrap();
    assert!(matches!(outcome, TextSubmissionOutcome::Agent(_)));
    let requests = provider.requests();
    assert!(matches!(
        &requests[0].messages[0],
        Message::User(user)
            if matches!(&user.content[0], ContentBlock::Text(text)
                if text.text == "7|input")
    ));
}

#[tokio::test]
async fn prepared_command_retains_the_original_input_for_product_presentation() {
    let runtime = PiRuntime::builder()
        .plugin(GenerationPlugin {
            value: 7,
            duplicate_command: false,
        })
        .plugin(SuffixInputPlugin)
        .provider(ScriptedProviderPlugin::scripted([]))
        .build()
        .unwrap();

    let PreparedTextSubmission::Agent(prepared) = runtime
        .prepare_text_submission("/generation focus")
        .await
        .unwrap()
    else {
        panic!("expected an agent submission");
    };

    assert_eq!(prepared.display_text(), "/generation focus");
    assert_eq!(prepared.text(), "7|input");
}

#[tokio::test]
async fn queued_command_retains_the_original_input_for_product_presentation() {
    let runtime = PiRuntime::builder()
        .plugin(GenerationPlugin {
            value: 7,
            duplicate_command: false,
        })
        .plugin(SuffixInputPlugin)
        .provider(ScriptedProviderPlugin::scripted([]))
        .build()
        .unwrap();

    let QueuedTextOutcome::Message {
        display_text, text, ..
    } = runtime
        .process_queued_input("/generation focus", None, InputStreamingBehavior::Steer)
        .await
        .unwrap()
    else {
        panic!("expected a queued message");
    };

    assert_eq!(display_text, "/generation focus");
    assert_eq!(text, "7|input");
}

#[tokio::test]
async fn reload_rebuilds_factory_backed_plugins_as_one_generation() {
    let builds = Arc::new(AtomicUsize::new(0));
    let builds_for_factory = Arc::clone(&builds);
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([]))
        .plugin_factory(move || GenerationPlugin {
            value: builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1,
            duplicate_command: false,
        })
        .build()
        .unwrap();

    assert_eq!(runtime.generation(), 1);
    assert_eq!(generation_command(&runtime).await, "1");
    let report = runtime.reload().await.unwrap();
    assert_eq!(report.previous_generation, 1);
    assert_eq!(report.generation, 2);
    assert_eq!(runtime.generation(), 2);
    assert_eq!(generation_command(&runtime).await, "2");
}

#[tokio::test]
async fn failed_reload_keeps_the_previous_generation_intact() {
    let builds = Arc::new(AtomicUsize::new(0));
    let builds_for_factory = Arc::clone(&builds);
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([]))
        .plugin_factory(move || {
            let value = builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1;
            GenerationPlugin {
                value,
                duplicate_command: value > 1,
            }
        })
        .build()
        .unwrap();

    assert_eq!(generation_command(&runtime).await, "1");
    let error = runtime.reload().await.unwrap_err();
    assert!(error.to_string().contains("duplicate command"));
    assert_eq!(runtime.generation(), 1);
    assert_eq!(generation_command(&runtime).await, "1");
}

#[tokio::test]
async fn factory_load_failure_keeps_the_previous_generation_intact() {
    let builds = Arc::new(AtomicUsize::new(0));
    let builds_for_factory = Arc::clone(&builds);
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([]))
        .try_plugin(move || {
            let value = builds_for_factory.fetch_add(1, Ordering::SeqCst) + 1;
            if value > 1 {
                Err("fixture load failed")
            } else {
                Ok(GenerationPlugin {
                    value,
                    duplicate_command: false,
                })
            }
        })
        .build()
        .unwrap();

    assert_eq!(generation_command(&runtime).await, "1");
    let error = runtime.reload().await.unwrap_err();
    assert!(error.to_string().contains("fixture load failed"));
    assert_eq!(runtime.generation(), 1);
    assert_eq!(generation_command(&runtime).await, "1");
}

struct GenerationLeasePlugin {
    value: usize,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[pi_plugin::plugin]
impl Plugin for GenerationLeasePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("generation-lease")
    }

    async fn input(
        &self,
        _context: InputContext,
        event: InputEvent,
    ) -> Result<InputPatch, PluginError> {
        if event.text != "lease" {
            return Ok(InputPatch::Continue);
        }
        self.entered.notify_one();
        self.release.notified().await;
        Ok(InputPatch::Transform {
            text: format!("input-{}", self.value),
            images: None,
        })
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        Ok(BeforeAgentStartPatch {
            prompt_state: None,
            prompt_contributions: Vec::new(),
            system_prompt: Some(format!("{}|hook-{}", event.system_prompt, self.value)),
            messages: Vec::new(),
        })
    }
}

#[tokio::test]
async fn text_submission_holds_one_generation_across_input_and_prompt() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let builds = Arc::new(AtomicUsize::new(0));
    let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("done".to_string())]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .provider(scripted)
        .plugin_factory({
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            move || GenerationLeasePlugin {
                value: builds.fetch_add(1, Ordering::SeqCst) + 1,
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }
        })
        .build()
        .unwrap();

    let submit = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.submit_text("lease").await.unwrap() })
    };
    entered.notified().await;
    let reload = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.reload().await.unwrap() })
    };
    tokio::task::yield_now().await;
    assert_eq!(runtime.generation(), 1);

    release.notify_one();
    let TextSubmissionOutcome::Agent(_) = submit.await.unwrap() else {
        panic!("expected agent run")
    };
    assert_eq!(reload.await.unwrap().generation, 2);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].system_prompt.ends_with("|hook-1"));
    assert!(matches!(&requests[0].messages[0], Message::User(message)
        if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "input-1")));
}

struct PromptHookPlugin {
    id: &'static str,
    suffix: &'static str,
    inject: Option<&'static str>,
}

#[pi_plugin::plugin]
impl Plugin for PromptHookPlugin {
    fn id(&self) -> PluginId {
        PluginId::new(self.id)
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        Ok(BeforeAgentStartPatch {
            prompt_state: None,
            prompt_contributions: Vec::new(),
            system_prompt: Some(format!("{}{}", event.system_prompt, self.suffix)),
            messages: self
                .inject
                .map(|text| {
                    vec![Message::custom(CustomMessage {
                        custom_type: "fixture-context".to_string(),
                        content: CustomMessageContent::Text(text.to_string()),
                        display: false,
                        details: None,
                        timestamp_ms: 1,
                    })]
                })
                .unwrap_or_default(),
        })
    }
}

struct FailingPromptHook;

#[pi_plugin::plugin]
impl Plugin for FailingPromptHook {
    fn id(&self) -> PluginId {
        PluginId::new("failing-prompt")
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        _event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        Err(PluginError::Registration(
            "intentional prompt hook failure".to_string(),
        ))
    }
}

#[tokio::test]
async fn before_agent_start_failure_is_diagnostic_and_does_not_abort_the_run() {
    let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("used".to_string())]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .plugin(FailingPromptHook)
        .provider(scripted)
        .build()
        .unwrap();
    let outcome = runtime.prompt("hello").await.unwrap();
    assert_eq!(provider.requests().len(), 1);
    assert!(outcome.new_messages.iter().any(|message| matches!(message,
        Message::Assistant(message)
            if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "used"))));
    let state = runtime.agent().state();
    assert!(!state.is_running);
    assert!(!state.messages.is_empty());
    assert!(runtime.plugin_diagnostics().iter().any(|diagnostic| {
        diagnostic.plugin_id == PluginId::new("failing-prompt")
            && diagnostic.hook.as_str() == "before_agent_start"
            && diagnostic
                .message
                .contains("intentional prompt hook failure")
    }));
}

struct ReplaceMessageEnd;

struct WrongMessageEndRole;

#[pi_plugin::plugin]
impl Plugin for WrongMessageEndRole {
    fn id(&self) -> PluginId {
        PluginId::new("wrong-message-end-role")
    }

    async fn message_end(
        &self,
        _context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> Result<MessageEndPatch, PluginError> {
        Ok(MessageEndPatch {
            message: matches!(event.message, Message::User(_)).then(|| {
                Message::custom(CustomMessage {
                    custom_type: "wrong-role".to_string(),
                    content: CustomMessageContent::Text("wrong".to_string()),
                    display: false,
                    details: None,
                    timestamp_ms: 1,
                })
            }),
        })
    }
}

#[pi_plugin::plugin]
impl Plugin for ReplaceMessageEnd {
    fn id(&self) -> PluginId {
        PluginId::new("replace-message-end")
    }

    async fn message_end(
        &self,
        _context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> Result<MessageEndPatch, PluginError> {
        let message = match event.message {
            Message::User(mut user) => {
                user.content = vec![ContentBlock::Text(TextContent::new("rewritten user"))];
                Message::User(user)
            }
            Message::Assistant(assistant) => {
                let mut assistant = (*assistant).clone();
                assistant.content =
                    vec![ContentBlock::Text(TextContent::new("rewritten assistant"))];
                Message::assistant(assistant)
            }
            message => message,
        };
        Ok(MessageEndPatch {
            message: Some(message),
        })
    }
}

#[tokio::test]
async fn message_end_replacement_updates_provider_context_outcome_and_agent_state() {
    let scripted =
        ScriptedProviderPlugin::scripted([ScriptedTurn::Text("provider original".to_string())]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .plugin(WrongMessageEndRole)
        .plugin(ReplaceMessageEnd)
        .provider(scripted)
        .build()
        .unwrap();

    let outcome = runtime.prompt("original user").await.unwrap();
    assert!(
        matches!(&provider.requests()[0].messages[0], Message::User(user)
        if matches!(&user.content[0], ContentBlock::Text(text)
            if text.text == "rewritten user"))
    );
    assert!(matches!(&outcome.new_messages[0], Message::User(user)
        if matches!(&user.content[0], ContentBlock::Text(text)
            if text.text == "rewritten user")));
    assert!(
        matches!(&outcome.new_messages[1], Message::Assistant(assistant)
        if matches!(&assistant.content[0], ContentBlock::Text(text)
            if text.text == "rewritten assistant"))
    );
    assert_eq!(
        runtime.agent().state().messages.as_ref(),
        &outcome.final_context.messages
    );
    assert!(runtime.plugin_diagnostics().iter().any(|diagnostic| {
        diagnostic.plugin_id == PluginId::new("wrong-message-end-role")
            && diagnostic.hook.as_str() == "message_end"
            && diagnostic.message.contains("same role")
    }));
}

#[tokio::test]
async fn before_agent_start_chains_prompt_per_run_without_mutating_base() {
    let scripted = ScriptedProviderPlugin::scripted([
        ScriptedTurn::Text("one".to_string()),
        ScriptedTurn::Text("two".to_string()),
    ]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .plugin(PromptHookPlugin {
            id: "prompt-a",
            suffix: "|a",
            inject: Some("injected"),
        })
        .plugin(PromptHookPlugin {
            id: "prompt-b",
            suffix: "|b",
            inject: None,
        })
        .provider(scripted)
        .agent_options(AgentOptions {
            system_prompt: "base".to_string(),
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    runtime.prompt("first").await.unwrap();
    runtime.prompt("second").await.unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].system_prompt, "base|a|b");
    assert_eq!(requests[1].system_prompt, "base|a|b");
    assert!(matches!(&requests[0].messages[0], Message::User(message)
        if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "first")));
    assert_eq!(requests[0].messages.len(), 1);
    assert!(matches!(
        &requests[1].messages[..],
        [Message::User(_), Message::Assistant(_), Message::User(_)]
    ));
    assert!(matches!(
        &runtime.agent().state().messages[1],
        Message::Custom(message) if message.custom_type == "fixture-context"
    ));
    assert_eq!(runtime.agent().state().system_prompt, "base");
}

#[derive(Clone)]
struct LifecyclePlugin {
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl LifecyclePlugin {
    fn push(&self, event: &'static str) {
        self.events.lock().unwrap().push(event);
    }
}

#[pi_plugin::plugin]
impl Plugin for LifecyclePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("lifecycle")
    }

    async fn agent_start(
        &self,
        _: AgentPluginContext,
        _: AgentStartEvent,
    ) -> Result<(), PluginError> {
        self.push("agent_start");
        Ok(())
    }
    async fn agent_end(&self, _: AgentPluginContext, _: AgentEndEvent) -> Result<(), PluginError> {
        self.push("agent_end");
        Ok(())
    }
    async fn turn_start(
        &self,
        _: AgentPluginContext,
        _: TurnStartEvent,
    ) -> Result<(), PluginError> {
        self.push("turn_start");
        Ok(())
    }
    async fn turn_end(
        &self,
        _: AgentPluginContext,
        _: TurnEndEvent,
    ) -> Result<pi_plugin::BoundaryResult, PluginError> {
        self.push("turn_end");
        Ok(pi_plugin::BoundaryResult::default())
    }
    async fn message_start(
        &self,
        _: AgentPluginContext,
        _: MessageStartEvent,
    ) -> Result<(), PluginError> {
        self.push("message_start");
        Ok(())
    }
    async fn message_update(
        &self,
        _: AgentPluginContext,
        _: MessageUpdateEvent,
    ) -> Result<(), PluginError> {
        self.push("message_update");
        Ok(())
    }
    async fn message_end(
        &self,
        _: AgentPluginContext,
        _: MessageEndEvent,
    ) -> Result<MessageEndPatch, PluginError> {
        self.push("message_end");
        Ok(MessageEndPatch::default())
    }
    async fn tool_execution_start(
        &self,
        _: AgentPluginContext,
        _: ToolExecutionStartEvent,
    ) -> Result<(), PluginError> {
        self.push("tool_execution_start");
        Ok(())
    }
    async fn tool_execution_update(
        &self,
        _: AgentPluginContext,
        _: ToolExecutionUpdateEvent,
    ) -> Result<(), PluginError> {
        self.push("tool_execution_update");
        Ok(())
    }
    async fn tool_execution_end(
        &self,
        _: AgentPluginContext,
        _: ToolExecutionEndEvent,
    ) -> Result<(), PluginError> {
        self.push("tool_execution_end");
        Ok(())
    }
}

#[derive(Clone)]
struct TurnMetadataPlugin {
    starts: Arc<Mutex<Vec<TurnStartEvent>>>,
    ends: Arc<Mutex<Vec<TurnEndEvent>>>,
}

#[pi_plugin::plugin]
impl Plugin for TurnMetadataPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("turn-metadata")
    }

    async fn turn_start(
        &self,
        _context: AgentPluginContext,
        event: TurnStartEvent,
    ) -> Result<(), PluginError> {
        self.starts.lock().unwrap().push(event);
        Ok(())
    }

    async fn turn_end(
        &self,
        _context: AgentPluginContext,
        event: TurnEndEvent,
    ) -> Result<pi_plugin::BoundaryResult, PluginError> {
        self.ends.lock().unwrap().push(event);
        Ok(pi_plugin::BoundaryResult::default())
    }
}

#[tokio::test]
async fn turn_hooks_receive_zero_based_indices_and_start_timestamps() {
    let starts = Arc::new(Mutex::new(Vec::new()));
    let ends = Arc::new(Mutex::new(Vec::new()));
    let runtime = PiRuntime::builder()
        .plugin(TurnMetadataPlugin {
            starts: Arc::clone(&starts),
            ends: Arc::clone(&ends),
        })
        .plugin(TestToolsPlugin::new())
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "echo-1",
                "echo",
                raw_json(r#"{"text":"one"}"#),
            )]),
            ScriptedTurn::Text("done".to_string()),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["echo".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    runtime.prompt("run").await.unwrap();

    let starts = starts.lock().unwrap();
    assert_eq!(
        starts
            .iter()
            .map(|event| event.turn_index)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    assert!(starts.iter().all(|event| event.timestamp_ms > 0));
    let ends = ends.lock().unwrap();
    assert_eq!(
        ends.iter()
            .map(|event| event.turn_index)
            .collect::<Vec<_>>(),
        [0, 1]
    );
}

struct ContextToolHookPlugin;

#[pi_plugin::plugin]
impl Plugin for ContextToolHookPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("context-tool-hooks")
    }

    async fn context(
        &self,
        _context: AgentPluginContext,
        mut event: ContextEvent,
    ) -> Result<ContextPatch, PluginError> {
        Arc::make_mut(&mut event.messages)
            .insert(0, Message::User(UserMessage::text("context-only", 1)));
        Ok(ContextPatch {
            messages: Some(Arc::unwrap_or_clone(event.messages)),
        })
    }

    async fn tool_call(
        &self,
        _context: AgentPluginContext,
        _event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        Ok(ToolCallPatch {
            arguments: Some(raw_json(r#"{"text":"patched-arg"}"#)),
            block: None,
        })
    }

    async fn tool_result(
        &self,
        _context: AgentPluginContext,
        _event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        Ok(ToolResultPatch {
            content: Some(vec![ContentBlock::Text(TextContent::new("patched-result"))]),
            ..ToolResultPatch::default()
        })
    }
}

#[tokio::test]
async fn plugin_lifecycle_context_tool_call_and_tool_result_hooks_work() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let scripted = ScriptedProviderPlugin::scripted([
        ScriptedTurn::ToolCalls(vec![ToolCall::new(
            "echo-1",
            "echo",
            raw_json(r#"{"text":"original"}"#),
        )]),
        ScriptedTurn::Text("done".to_string()),
    ]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .plugin(LifecyclePlugin {
            events: Arc::clone(&captured),
        })
        .plugin(ContextToolHookPlugin)
        .plugin(TestToolsPlugin::new())
        .provider(scripted)
        .agent_options(AgentOptions {
            active_tools: vec!["echo".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();
    let outcome = runtime.prompt("run").await.unwrap();
    let requests = provider.requests();
    assert!(matches!(&requests[0].messages[0], Message::User(message)
        if matches!(&message.content[0], ContentBlock::Text(text) if text.text == "context-only")));
    assert!(
        !outcome
            .new_messages
            .iter()
            .any(|message| matches!(message, Message::User(user)
        if matches!(&user.content[0], ContentBlock::Text(text) if text.text == "context-only")))
    );
    let result = outcome
        .new_messages
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) => Some(result),
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(&result.content[0], ContentBlock::Text(text) if text.text == "patched-result")
    );
    let events = captured.lock().unwrap();
    for expected in [
        "agent_start",
        "turn_start",
        "message_start",
        "message_update",
        "tool_execution_start",
        "tool_execution_end",
        "turn_end",
        "agent_end",
    ] {
        assert!(events.contains(&expected), "missing {expected}: {events:?}");
    }
}

#[tokio::test]
async fn full_plugin_first_tool_loop_preserves_result_order() {
    let test_tools = TestToolsPlugin::new();
    let scripted_plugin = ScriptedProviderPlugin::scripted([
        ScriptedTurn::ToolCalls(vec![
            ToolCall::new(
                "call-1",
                "delay",
                raw_json(r#"{"value":"one","delayMs":80}"#),
            ),
            ToolCall::new(
                "call-2",
                "delay",
                raw_json(r#"{"value":"two","delayMs":10}"#),
            ),
        ]),
        ScriptedTurn::Text("done".to_string()),
    ]);
    let provider = scripted_plugin.provider();
    let runtime = PiRuntime::builder()
        .plugin(test_tools.clone())
        .provider(scripted_plugin)
        .agent_options(AgentOptions {
            active_tools: vec!["delay".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    runtime.agent().subscribe(Arc::new(
        move |event: AgentEvent, _signal: pi_core::AbortSignal| {
            let captured = Arc::clone(&captured);
            async move {
                captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event);
                Ok(())
            }
        },
    ));

    let outcome = runtime.prompt("run").await.unwrap();
    assert_eq!(test_tools.completions(), vec!["two", "one"]);

    let end_order = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => Some(tool_call_id.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(end_order, vec!["call-2", "call-1"]);

    let tool_result_order = outcome
        .new_messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result.tool_call_id.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_result_order, vec!["call-1", "call-2"]);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second_request_results = requests[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result.tool_call_id.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(second_request_results, vec!["call-1", "call-2"]);
    assert!(!runtime.agent().state().is_running);
}

#[tokio::test]
async fn max_tool_iterations_stops_with_balanced_lifecycle() {
    let runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "echo-1",
                "echo",
                raw_json(r#"{"text":"one"}"#),
            )]),
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "echo-2",
                "echo",
                raw_json(r#"{"text":"two"}"#),
            )]),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["echo".to_string()],
            max_tool_iterations: Some(1),
            ..AgentOptions::default()
        })
        .build()
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    runtime.agent().subscribe(Arc::new(
        move |event: AgentEvent, _signal: pi_core::AbortSignal| {
            let captured = Arc::clone(&captured);
            async move {
                captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event);
                Ok(())
            }
        },
    ));

    let outcome = runtime.prompt("loop").await.unwrap();
    assert_eq!(outcome.stop, pi_agent::AgentLoopStop::MaxToolIterations);
    assert!(
        outcome.new_messages.iter().any(|message| {
            matches!(message, Message::ToolResult(result)
                if result.tool_call_id.as_str() == "echo-2" && result.is_error)
        }),
        "the tool call that crosses the iteration limit must receive an error result"
    );
    let events = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::TurnStart))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::TurnEnd { .. }))
            .count(),
        2
    );
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
}

#[tokio::test]
async fn sequential_tool_forces_source_order_execution() {
    let test_tools = TestToolsPlugin::new();
    let runtime = PiRuntime::builder()
        .plugin(test_tools.clone())
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![
                ToolCall::new(
                    "call-1",
                    "sequential_delay",
                    raw_json(r#"{"value":"one","delayMs":60}"#),
                ),
                ToolCall::new(
                    "call-2",
                    "delay",
                    raw_json(r#"{"value":"two","delayMs":1}"#),
                ),
            ]),
            ScriptedTurn::Text("done".to_string()),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["sequential_delay".to_string(), "delay".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    runtime.prompt("run sequentially").await.unwrap();
    assert_eq!(test_tools.completions(), vec!["one", "two"]);
}

#[tokio::test]
async fn malformed_provider_stream_finishes_with_error_lifecycle() {
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([ScriptedTurn::Events(
            vec![pi_core::StreamEvent::TextDelta {
                content_index: 0,
                delta: "invalid".to_string(),
            }],
        )]))
        .build()
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    runtime.agent().subscribe(Arc::new(
        move |event: AgentEvent, _signal: pi_core::AbortSignal| {
            let captured = Arc::clone(&captured);
            async move {
                captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event);
                Ok(())
            }
        },
    ));

    let outcome = runtime.prompt("malformed").await.unwrap();
    assert_eq!(outcome.stop, pi_agent::AgentLoopStop::ProviderError);
    let events = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::MessageEnd {
            message: Message::Assistant(message),
        } if message.stop_reason == StopReason::Error
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnEnd { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::AgentEnd { .. }))
    );
}

#[tokio::test]
async fn unknown_and_failed_tools_become_error_results() {
    let runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![
                ToolCall::new("missing-1", "missing", raw_json("{}")),
                ToolCall::new("fail-1", "fail", raw_json("{}")),
            ]),
            ScriptedTurn::Text("recovered".to_string()),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["fail".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    let outcome = runtime.prompt("fail safely").await.unwrap();
    let results = outcome
        .new_messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| result.is_error));
    assert_eq!(results[0].tool_call_id.as_str(), "missing-1");
    assert_eq!(results[1].tool_call_id.as_str(), "fail-1");
}

#[tokio::test]
async fn aborting_provider_wait_emits_aborted_message_and_settles() {
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::WaitForAbort,
        ]))
        .build()
        .unwrap();
    let runner = runtime.clone();
    let task = tokio::spawn(async move { runner.prompt("wait").await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while !runtime.agent().state().is_running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    runtime.abort();
    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, pi_agent::AgentLoopStop::Aborted);
    assert!(!runtime.agent().state().is_running);
    let last = outcome.new_messages.last().unwrap();
    assert!(matches!(
        last,
        Message::Assistant(message) if message.stop_reason == StopReason::Aborted
    ));
}

struct SettlingListener {
    started: Arc<AtomicBool>,
    settled: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl AgentEventListener for SettlingListener {
    async fn on_event(
        &self,
        event: AgentEvent,
        _signal: pi_core::AbortSignal,
    ) -> Result<(), pi_agent::EventError> {
        if matches!(event, AgentEvent::AgentEnd { .. }) {
            self.started.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.settled.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[tokio::test]
async fn agent_remains_running_until_agent_end_listener_settles() {
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([ScriptedTurn::Text(
            "done".to_string(),
        )]))
        .build()
        .unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let settled = Arc::new(AtomicBool::new(false));
    runtime.agent().subscribe(Arc::new(SettlingListener {
        started: Arc::clone(&started),
        settled: Arc::clone(&settled),
    }));
    let runner = runtime.clone();
    let task = tokio::spawn(async move { runner.prompt("settle").await });

    tokio::time::timeout(Duration::from_secs(1), async {
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(runtime.agent().state().is_running);
    assert!(!settled.load(Ordering::SeqCst));

    task.await.unwrap().unwrap();
    assert!(settled.load(Ordering::SeqCst));
    assert!(!runtime.agent().state().is_running);
}

struct BlockEchoPlugin;

#[pi_plugin::plugin]
impl Plugin for BlockEchoPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("block-echo")
    }

    async fn tool_call(
        &self,
        _context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        Ok(if event.tool_call.name == "echo" {
            ToolCallPatch {
                arguments: None,
                block: Some(ToolCallBlock {
                    reason: "blocked by test".to_string(),
                    terminate: false,
                }),
            }
        } else {
            ToolCallPatch::default()
        })
    }
}

struct PatchToolResultPlugin;

#[pi_plugin::plugin]
impl Plugin for PatchToolResultPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("patch-tool-result")
    }

    async fn tool_result(
        &self,
        _context: AgentPluginContext,
        _event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        Ok(ToolResultPatch {
            content: Some(vec![ContentBlock::Text(TextContent::new("patched"))]),
            ..ToolResultPatch::default()
        })
    }
}

#[tokio::test]
async fn plugin_can_block_tool_and_blocked_call_skips_after_hook() {
    let runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .plugin(BlockEchoPlugin)
        .plugin(PatchToolResultPlugin)
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "echo-1",
                "echo",
                raw_json(r#"{"text":"original"}"#),
            )]),
            ScriptedTurn::Text("done".to_string()),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["echo".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    let outcome = runtime.prompt("block").await.unwrap();
    let result = outcome
        .new_messages
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) => Some(result),
            _ => None,
        })
        .unwrap();
    let text = result.content.iter().find_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text.as_str()),
        _ => None,
    });
    assert_eq!(text, Some("blocked by test"));
    assert!(result.is_error);
}

#[tokio::test]
async fn tool_result_hook_patches_executed_result() {
    let runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .plugin(PatchToolResultPlugin)
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "echo-1",
                "echo",
                raw_json(r#"{"text":"original"}"#),
            )]),
            ScriptedTurn::Text("done".to_string()),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["echo".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();

    let outcome = runtime.prompt("patch").await.unwrap();
    let result = outcome
        .new_messages
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) => Some(result),
            _ => None,
        })
        .unwrap();
    let text = result.content.iter().find_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text.as_str()),
        _ => None,
    });
    assert_eq!(text, Some("patched"));
    assert!(!result.is_error);
}

#[tokio::test]
async fn queued_tool_update_precedes_execution_end() {
    let runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new("update-1", "update", raw_json("{}"))]),
            ScriptedTurn::Text("done".to_string()),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["update".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    runtime.agent().subscribe(Arc::new(
        move |event: AgentEvent, _signal: pi_core::AbortSignal| {
            let captured = Arc::clone(&captured);
            async move {
                captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event);
                Ok(())
            }
        },
    ));

    runtime.prompt("update").await.unwrap();
    let events = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let update_index = events
        .iter()
        .position(|event| matches!(event, AgentEvent::ToolExecutionUpdate { .. }))
        .unwrap();
    let end_index = events
        .iter()
        .position(|event| matches!(event, AgentEvent::ToolExecutionEnd { .. }))
        .unwrap();
    assert!(update_index < end_index);
}

#[tokio::test]
async fn aborting_running_tool_settles_batch() {
    let runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::ToolCalls(vec![ToolCall::new(
                "wait-1",
                "wait_for_abort",
                raw_json("{}"),
            )]),
            ScriptedTurn::Text("must not be requested".to_string()),
        ]))
        .agent_options(AgentOptions {
            active_tools: vec!["wait_for_abort".to_string()],
            ..AgentOptions::default()
        })
        .build()
        .unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let started_for_listener = Arc::clone(&started);
    runtime.agent().subscribe(Arc::new(
        move |event: AgentEvent, _signal: pi_core::AbortSignal| {
            let started = Arc::clone(&started_for_listener);
            async move {
                if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
                    started.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
        },
    ));
    let runner = runtime.clone();
    let task = tokio::spawn(async move { runner.prompt("wait").await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    runtime.abort();
    let outcome = task.await.unwrap().unwrap();
    assert!(!runtime.agent().state().is_running);
    assert!(
        outcome
            .new_messages
            .iter()
            .any(|message| { matches!(message, Message::ToolResult(result) if result.is_error) })
    );
}

#[tokio::test]
async fn follow_up_after_text_turn_keeps_run_alive() {
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::Text("first".to_string()),
            ScriptedTurn::Text("second".to_string()),
        ]))
        .build()
        .unwrap();
    let queued = Arc::new(AtomicBool::new(false));
    let agent = runtime.agent().clone();
    let queued_for_listener = Arc::clone(&queued);
    runtime.agent().subscribe(Arc::new(
        move |event: AgentEvent, _signal: pi_core::AbortSignal| {
            let agent = agent.clone();
            let queued = Arc::clone(&queued_for_listener);
            async move {
                if matches!(event, AgentEvent::TurnEnd { .. })
                    && !queued.swap(true, Ordering::SeqCst)
                {
                    agent.follow_up(Message::User(UserMessage::text("follow", 1)));
                }
                Ok(())
            }
        },
    ));

    let outcome = runtime.prompt("start").await.unwrap();
    assert_eq!(
        assistant_texts(&outcome.new_messages),
        vec!["first", "second"]
    );
}

#[tokio::test]
async fn steering_after_text_turn_keeps_run_alive() {
    let runtime = PiRuntime::builder()
        .provider(ScriptedProviderPlugin::scripted([
            ScriptedTurn::Text("first".to_string()),
            ScriptedTurn::Text("second".to_string()),
        ]))
        .build()
        .unwrap();
    let steered = Arc::new(AtomicBool::new(false));
    let agent = runtime.agent().clone();
    let steered_for_listener = Arc::clone(&steered);
    runtime.agent().subscribe(Arc::new(
        move |event: AgentEvent, _signal: pi_core::AbortSignal| {
            let agent = agent.clone();
            let steered = Arc::clone(&steered_for_listener);
            async move {
                if matches!(event, AgentEvent::TurnEnd { .. })
                    && !steered.swap(true, Ordering::SeqCst)
                {
                    agent.steer(Message::User(UserMessage::text("steer", 1)));
                }
                Ok(())
            }
        },
    ));

    let outcome = runtime.prompt("start").await.unwrap();
    assert_eq!(
        assistant_texts(&outcome.new_messages),
        vec!["first", "second"]
    );
}

#[tokio::test]
async fn all_registered_tools_are_selected_before_first_render_and_not_reselected_on_reload() {
    let prepares = Arc::new(AtomicUsize::new(0));
    let plugins = Arc::new(AtomicUsize::new(0));
    let renders = Arc::new(Mutex::new(Vec::new()));
    let runtime = PiRuntime::builder()
        .provider_factory(|| ScriptedProviderPlugin::scripted([]))
        .plugin_factory({
            let plugins = Arc::clone(&plugins);
            move || {
                plugins.fetch_add(1, Ordering::SeqCst);
                TestToolsPlugin::new()
            }
        })
        .all_tools_active()
        .system_prompt(SystemPrompt::dynamic({
            let prepares = Arc::clone(&prepares);
            let renders = Arc::clone(&renders);
            move |_: &Environment| {
                prepares.fetch_add(1, Ordering::SeqCst);
                let renders = Arc::clone(&renders);
                Ok(PreparedSystemPrompt::new(
                    move |context: PromptContext<'_>| {
                        let tools = context
                            .active_tools
                            .iter()
                            .map(|tool| tool.name.clone())
                            .collect::<Vec<_>>();
                        assert!(!tools.is_empty());
                        renders.lock().unwrap().push(tools.clone());
                        Ok(PromptOutput::new(tools.join(",")))
                    },
                ))
            }
        }))
        .build()
        .unwrap();
    let all_tools = runtime
        .tool_specs()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert_eq!(runtime.active_tools(), all_tools);
    assert_eq!(*renders.lock().unwrap(), vec![all_tools]);
    assert_eq!(plugins.load(Ordering::SeqCst), 1);
    assert_eq!(prepares.load(Ordering::SeqCst), 1);
    let state = runtime.agent().state();
    runtime
        .restore_state(RuntimeRestoreState {
            provider_id: state.provider_id,
            model_id: state.model_id,
            thinking_level: state.thinking_level,
            active_tools: state.active_tools,
            messages: state.messages.as_ref().clone(),
        })
        .unwrap();
    assert_eq!(renders.lock().unwrap().len(), 1);

    runtime.set_active_tools(["echo"]).unwrap();
    runtime.reload().await.unwrap();
    assert_eq!(runtime.active_tools(), ["echo"]);
    assert_eq!(runtime.agent().state().system_prompt, "echo");
    assert_eq!(plugins.load(Ordering::SeqCst), 2);
    assert_eq!(prepares.load(Ordering::SeqCst), 2);

    let default_runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .build()
        .unwrap();
    assert!(default_runtime.active_tools().is_empty());
}

#[test]
fn restored_initial_tool_selection_filters_missing_names_before_render() {
    let runtime = PiRuntime::builder()
        .plugin(TestToolsPlugin::new())
        .restored_active_tools(vec![
            "removed".into(),
            "echo".into(),
            "delay".into(),
            "echo".into(),
        ])
        .system_prompt(SystemPrompt::dynamic(|_: &Environment| {
            Ok(PreparedSystemPrompt::new(|context: PromptContext<'_>| {
                let tools = context
                    .active_tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>();
                assert_eq!(tools, ["echo", "delay"]);
                Ok(PromptOutput::new(tools.join(",")))
            }))
        }))
        .build()
        .unwrap();
    assert_eq!(runtime.active_tools(), ["echo", "delay"]);
}

#[test]
fn explicit_unknown_initial_tools_are_rejected_with_a_final_prompt() {
    let result = PiRuntime::builder()
        .system_prompt(SystemPrompt::Final("Exact prompt".into()))
        .agent_options(AgentOptions {
            active_tools: vec!["not_registered".into()],
            ..AgentOptions::default()
        })
        .build();
    assert!(
        matches!(result, Err(RuntimeError::Build(message)) if message.contains("not_registered"))
    );
}

#[tokio::test]
async fn domain_prompt_updates_restore_and_reload_are_atomic() {
    let revision = Arc::new(AtomicUsize::new(1));
    let prepare_count = Arc::new(AtomicUsize::new(0));
    let reject_render = Arc::new(AtomicBool::new(false));
    let source_revision = Arc::clone(&revision);
    let source_prepares = Arc::clone(&prepare_count);
    let source_reject_render = Arc::clone(&reject_render);
    let cwd = std::env::current_dir().unwrap();
    let env = Environment::builder().extension(cwd.clone()).build();
    let runtime = PiRuntime::builder()
        .env(env)
        .provider(ScriptedProviderPlugin::scripted([]))
        .plugin(TestToolsPlugin::new())
        .agent_options(AgentOptions {
            active_tools: vec!["echo".to_string()],
            ..AgentOptions::default()
        })
        .system_prompt(SystemPrompt::dynamic(move |env: &Environment| {
            let cwd = env.get::<PathBuf>().expect("cwd extension").clone();
            source_prepares.fetch_add(1, Ordering::SeqCst);
            let revision = source_revision.load(Ordering::SeqCst);
            if revision == 0 {
                return Err("domain resource preparation failed".to_string());
            }
            let reject_render = Arc::clone(&source_reject_render);
            let mut prompt = PreparedSystemPrompt::new(move |context: PromptContext<'_>| {
                if reject_render.load(Ordering::SeqCst) {
                    return Err("domain prompt render failed".to_string());
                }
                let names = context
                    .active_tools
                    .iter()
                    .map(|tool| tool.name.clone())
                    .collect::<Vec<_>>();
                let render_cwd = context.env.get::<PathBuf>().expect("cwd extension");
                Ok(PromptOutput {
                    system_prompt: format!("domain {revision}: {}", names.join(",")),
                    options: Some(domain_prompt_options(revision, &names, render_cwd)),
                    ..Default::default()
                })
            });
            prompt.resource_options = Some(revision_options(revision));
            prompt.diagnostics.push(ResourceDiagnostic::for_path(
                DiagnosticKind::Warning,
                cwd.join("policy.md"),
                format!("domain diagnostic {revision}"),
            ));
            Ok(prompt)
        }))
        .build()
        .unwrap();
    assert_eq!(runtime.agent().state().system_prompt, "domain 1: echo");
    assert_eq!(
        json_string_member(&runtime.prompt_options().unwrap(), "cwd"),
        cwd.to_string_lossy()
    );
    assert_eq!(
        runtime.resource_diagnostics()[0].path.as_deref(),
        Some(cwd.join("policy.md").as_path())
    );

    revision.store(2, Ordering::SeqCst);
    runtime.set_active_tools(["delay", "delay"]).unwrap();
    assert_eq!(runtime.active_tools(), vec!["delay"]);
    assert_eq!(runtime.agent().state().system_prompt, "domain 1: delay");
    assert_eq!(
        json_member(&runtime.prompt_options().unwrap(), "selectedTools")
            .get()
            .as_bytes(),
        br#"["delay"]"#
    );
    assert_eq!(prepare_count.load(Ordering::SeqCst), 1);
    assert!(matches!(
        runtime.set_active_tools(["missing"]),
        Err(RuntimeError::UnknownTools(_))
    ));

    reject_render.store(true, Ordering::SeqCst);
    let before = runtime.agent().state();
    let before_options = runtime.prompt_options();
    assert!(matches!(
        runtime.set_active_tools(["echo"]),
        Err(RuntimeError::Build(_))
    ));
    assert_eq!(runtime.active_tools(), before.active_tools);
    assert_eq!(runtime.agent().state().system_prompt, before.system_prompt);
    let after_options = runtime.prompt_options();
    assert!(option_wire_eq(
        after_options.as_ref(),
        before_options.as_ref()
    ));

    let restore = RuntimeRestoreState {
        provider_id: before.provider_id,
        model_id: before.model_id,
        thinking_level: before.thinking_level,
        active_tools: vec!["echo".to_string()],
        messages: Vec::new(),
    };
    assert!(matches!(
        runtime.restore_state(restore.clone()),
        Err(RuntimeError::Build(_))
    ));
    assert_eq!(runtime.active_tools(), vec!["delay"]);
    reject_render.store(false, Ordering::SeqCst);
    runtime.restore_state(restore).unwrap();
    assert_eq!(runtime.agent().state().system_prompt, "domain 1: echo");
    assert_eq!(
        json_member(&runtime.prompt_options().unwrap(), "selectedTools")
            .get()
            .as_bytes(),
        br#"["echo"]"#
    );

    let report = runtime.reload().await.unwrap();
    assert_eq!(report.generation, 2);
    assert_eq!(runtime.agent().state().system_prompt, "domain 2: echo");
    assert!(
        runtime
            .resource_options()
            .is_some_and(|options| options.wire_eq(&revision_options(2)))
    );
    assert_eq!(
        report.resource_diagnostics[0].message,
        "domain diagnostic 2"
    );
    assert_eq!(prepare_count.load(Ordering::SeqCst), 2);

    revision.store(0, Ordering::SeqCst);
    assert!(matches!(
        runtime.reload().await,
        Err(RuntimeError::Build(_))
    ));
    assert_eq!(runtime.generation(), 2);
    assert_eq!(runtime.agent().state().system_prompt, "domain 2: echo");
    assert!(
        runtime
            .resource_options()
            .is_some_and(|options| options.wire_eq(&revision_options(2)))
    );
    assert_eq!(runtime.resource_diagnostics(), report.resource_diagnostics);
}

#[tokio::test]
async fn standalone_completion_pins_its_generation_without_blocking_reload() {
    let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::WaitForAbort]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder().provider(scripted).build().unwrap();
    let old_context = runtime.plugin_context_handle(PluginContextScope::Base);
    let (abort, signal) = AbortHandle::new();
    let mut completion = Box::pin(runtime.complete(
        RuntimeCompletionRequest {
            system_prompt: "review".to_string(),
            messages: vec![Message::User(UserMessage::text("history", 1))],
            model: None,
            thinking_level: ThinkingLevel::Off,
            thinking_budgets: None,
            max_output_tokens: None,
            cache_retention: None,
            routing_session_id: None,
        },
        signal,
    ));
    tokio::select! {
        result = &mut completion => panic!("completion ended before cancellation: {result:?}"),
        () = async {
            while provider.requests().is_empty() {
                tokio::task::yield_now().await;
            }
        } => {},
    }
    tokio::time::timeout(Duration::from_secs(1), runtime.reload())
        .await
        .expect("standalone completion must not hold the parent reload mutex")
        .unwrap();
    assert!(old_context.access_for_adapter().is_ok());
    abort.abort();
    assert!(matches!(completion.await, Err(RuntimeError::Aborted)));
    assert!(matches!(
        old_context.access_for_adapter(),
        Err(pi_plugin::PluginContextError::Retired)
    ));
}

#[tokio::test]
async fn standalone_completion_retries_transient_failures_with_runtime_policy() {
    let scripted = ScriptedProviderPlugin::scripted([
        ScriptedTurn::Error("stream ended before a terminal response event".to_string()),
        ScriptedTurn::Text("summary recovered".to_string()),
    ]);
    let provider = scripted.provider();
    let runtime = PiRuntime::builder()
        .provider(scripted)
        .completion_retry_policy(CompletionRetryPolicy {
            enabled: true,
            max_retries: 2,
            base_delay_ms: 0,
        })
        .build()
        .unwrap();
    let (_, signal) = AbortHandle::new();

    let response = runtime
        .complete(
            RuntimeCompletionRequest {
                system_prompt: "summarize".to_string(),
                messages: vec![Message::User(UserMessage::text("history", 1))],
                model: None,
                thinking_level: ThinkingLevel::Off,
                thinking_budgets: None,
                max_output_tokens: Some(2_048),
                cache_retention: None,
                routing_session_id: None,
            },
            signal,
        )
        .await
        .unwrap();

    assert_eq!(provider.requests().len(), 2);
    assert!(matches!(
        &response.content[0],
        ContentBlock::Text(text) if text.text == "summary recovered"
    ));
}

#[tokio::test]
async fn final_and_fallback_prompts_allow_tool_changes_without_assembly() {
    for (system_prompt, expected) in [
        (Some(SystemPrompt::Final("final".to_string())), "final"),
        (None, "fallback"),
    ] {
        let mut builder = PiRuntime::builder()
            .plugin(TestToolsPlugin::new())
            .provider(ScriptedProviderPlugin::scripted([]))
            .agent_options(AgentOptions {
                system_prompt: "fallback".to_string(),
                ..AgentOptions::default()
            });
        if let Some(prompt) = system_prompt {
            builder = builder.system_prompt(prompt);
        }
        let runtime = builder.build().unwrap();
        runtime.set_active_tools(["echo", "echo"]).unwrap();
        assert_eq!(runtime.active_tools(), vec!["echo"]);
        assert_eq!(runtime.agent().state().system_prompt, expected);
        assert!(runtime.prompt_options().is_none());
        runtime.reload().await.unwrap();
        assert_eq!(runtime.active_tools(), vec!["echo"]);
        assert_eq!(runtime.agent().state().system_prompt, expected);
        assert!(runtime.resource_options().is_none());
    }
}

fn assistant_texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(message) => message.content.iter().find_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            }),
            _ => None,
        })
        .collect()
}
