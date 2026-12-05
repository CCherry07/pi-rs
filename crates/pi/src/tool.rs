use std::fmt::Display;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{PluginId, ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{Plugin, RegisterContext, Tool, ToolContext, ToolError, ToolUpdateSink};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};

/// Wraps any `Serialize` value so a `#[pi::tool]` or [`ToolFn`] can return typed JSON directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Json<T>(pub T);

/// Converts ergonomic Rust return values from `#[pi::tool]` functions and [`ToolFn`] closures
/// into [`Result<ToolResult, ToolError>`].
pub trait IntoToolOutput {
    fn into_tool_output(self) -> Result<ToolResult, ToolError>;
}

impl IntoToolOutput for ToolResult {
    fn into_tool_output(self) -> Result<ToolResult, ToolError> {
        Ok(self)
    }
}

impl IntoToolOutput for String {
    fn into_tool_output(self) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(self))
    }
}

impl IntoToolOutput for &'static str {
    fn into_tool_output(self) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(self))
    }
}

impl IntoToolOutput for Value {
    fn into_tool_output(self) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(self.to_string()))
    }
}

impl IntoToolOutput for () {
    fn into_tool_output(self) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(""))
    }
}

impl<T: Serialize> IntoToolOutput for Json<T> {
    fn into_tool_output(self) -> Result<ToolResult, ToolError> {
        let encoded = serde_json::to_string(&self.0)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        Ok(ToolResult::text(encoded))
    }
}

impl<O: IntoToolOutput, E: Display> IntoToolOutput for Result<O, E> {
    fn into_tool_output(self) -> Result<ToolResult, ToolError> {
        match self {
            Ok(output) => output.into_tool_output(),
            Err(error) => Err(ToolError::Execution(error.to_string())),
        }
    }
}

/// Empty input object schema used by zero-argument `#[pi::tool]` functions.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EmptyToolArgs {}

/// Builds a [`ToolSpec`] with a clean JSON Schema derived from `Args: JsonSchema`.
pub fn build_tool_spec<Args: JsonSchema>(
    name: impl Into<String>,
    label: impl Into<String>,
    description: impl Into<String>,
    execution_mode: ToolExecutionMode,
) -> ToolSpec {
    let mut schema = serde_json::to_value(schemars::schema_for!(Args))
        .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
        object
            .entry("type".to_owned())
            .or_insert_with(|| json!("object"));
    }
    let parameters = Arc::from(
        serde_json::value::to_raw_value(&schema).expect("generated tool JSON schema serializes"),
    );
    ToolSpec {
        name: name.into(),
        label: label.into(),
        description: description.into(),
        parameters,
        output_schema: None,
        constrained_sampling: None,
        execution_mode,
        prompt_snippet: None,
        prompt_guidelines: Vec::new(),
    }
}

/// Deserializes raw JSON tool arguments into a typed Rust struct.
pub fn parse_tool_args<Args: DeserializeOwned>(raw: &str) -> Result<Args, ToolError> {
    let normalized = if raw.trim().is_empty() { "{}" } else { raw };
    serde_json::from_str(normalized).map_err(|error| ToolError::InvalidArguments(error.to_string()))
}

/// Closure-backed typed tool for stateful business services (e.g. capturing an `Arc<PgPool>`
/// or HTTP client without defining a static `#[pi::tool]` item).
pub struct ToolFn<Args, F> {
    name: String,
    label: String,
    description: String,
    execution_mode: ToolExecutionMode,
    handler: Arc<F>,
    _args: PhantomData<fn() -> Args>,
}

impl<Args, F> Clone for ToolFn<Args, F> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            label: self.label.clone(),
            description: self.description.clone(),
            execution_mode: self.execution_mode,
            handler: Arc::clone(&self.handler),
            _args: PhantomData,
        }
    }
}

impl<Args, F, Fut, Out> ToolFn<Args, F>
where
    Args: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(ToolContext, Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Out> + Send + 'static,
    Out: IntoToolOutput + 'static,
{
    pub fn new(name: impl Into<String>, description: impl Into<String>, handler: F) -> Self {
        let name = name.into();
        Self {
            label: name.clone(),
            name,
            description: description.into(),
            execution_mode: ToolExecutionMode::Parallel,
            handler: Arc::new(handler),
            _args: PhantomData,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn with_execution_mode(mut self, mode: ToolExecutionMode) -> Self {
        self.execution_mode = mode;
        self
    }
}

#[async_trait]
impl<Args, F, Fut, Out> Tool for ToolFn<Args, F>
where
    Args: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(ToolContext, Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Out> + Send + 'static,
    Out: IntoToolOutput + 'static,
{
    fn spec(&self) -> ToolSpec {
        build_tool_spec::<Args>(
            &self.name,
            &self.label,
            &self.description,
            self.execution_mode,
        )
    }

    async fn execute(
        &self,
        context: ToolContext,
        _call: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let args = parse_tool_args::<Args>(input.get())?;
        let output = (self.handler)(context, args).await;
        output.into_tool_output()
    }
}

pub(crate) type SharedToolFactory = Arc<dyn Fn() -> Arc<dyn Tool> + Send + Sync>;

/// Conversion accepted by [`crate::AgentBuilder::tool`].
/// Implemented automatically for `#[pi::tool]` items, [`ToolFn`], and any `T: Tool + Clone`.
pub trait IntoToolFactory {
    fn into_tool_factory(self) -> SharedToolFactory;
}

impl<T> IntoToolFactory for T
where
    T: Tool + Clone + 'static,
{
    fn into_tool_factory(self) -> SharedToolFactory {
        Arc::new(move || Arc::new(self.clone()) as Arc<dyn Tool>)
    }
}

/// Generation-safe internal plugin that bundles standalone `.tool(...)` registrations
/// onto [`crate::AgentHarnessBuilder`] without mutating live registries.
pub(crate) struct ToolsetPlugin {
    tools: Vec<SharedToolFactory>,
}

impl ToolsetPlugin {
    pub(crate) fn new(tools: Vec<SharedToolFactory>) -> Self {
        Self { tools }
    }
}

#[pi_plugin::plugin]
impl Plugin for ToolsetPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("pi-toolset")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for factory in &self.tools {
            context.register_tool(factory())?;
        }
        Ok(())
    }
}
