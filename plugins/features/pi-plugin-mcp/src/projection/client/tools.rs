//! Projection of discovered MCP tools and shared resource tools into Pi's [`Plugin`] and [`Tool`] traits.

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{PluginId, ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, Plugin, PluginError,
    RegisterContext, Tool, ToolContext, ToolDiscovery, ToolError, ToolExposure, ToolNamespace,
    ToolUpdateSink,
};
use serde_json::value::RawValue;

use super::{ConnectedServer, McpToolDescriptor, McpToolSet};
use crate::naming::identifier_component;
use crate::policy::McpExposure;
use crate::result::{normalize_input_schema_raw, project_raw_result_with_resources};
use crate::wire::{RawRequest, RemoteTool as McpToolSpec};

#[derive(Clone)]
pub(crate) struct McpOfferedTool {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) exposure: McpExposure,
}

pub(super) struct McpToolPlugin {
    pub(super) pool: McpToolSet,
    pub(super) register_tool_search: bool,
}

#[pi_plugin::plugin]
impl Plugin for McpToolPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("mcp")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for tool in &self.pool.inner.tools {
            context.register_tool_with_discovery(
                tool.clone(),
                ToolDiscovery {
                    origin: pi_plugin::ToolOrigin::Mcp,
                    exposure: if matches!(
                        tool.server.policy.exposure_for(&tool.remote_name),
                        McpExposure::Deferred | McpExposure::Codemode
                    ) {
                        ToolExposure::Deferred
                    } else {
                        ToolExposure::Direct
                    },
                    namespace: Some(ToolNamespace {
                        name: format!("mcp__{}", identifier_component(&tool.server.name)),
                        aliases: vec![tool.server.name.clone()],
                        description: tool.server.policy.description.clone(),
                        instructions: tool.server.connection.instructions().map(str::to_owned),
                    }),
                },
            )?;
        }
        for tool in &self.pool.inner.resource_tools {
            context.register_tool_with_discovery(tool.clone(), self.pool.resource_discovery())?;
        }
        if self.register_tool_search && self.pool.needs_tool_search() {
            context.register_tool(pi_plugin_tool_search::tool_search_tool())?;
        }
        Ok(())
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        Ok(self.pool.prompt_patch(event))
    }
}

pub(super) struct McpTool {
    pub(super) server: Arc<ConnectedServer>,
    pub(super) frozen_remote: McpToolSpec,
    pub(super) remote_name: String,
    pub(super) descriptor: McpToolDescriptor,
    output_schema: Arc<RawValue>,
    execution_mode: ToolExecutionMode,
}

impl McpTool {
    pub(super) fn new(server: Arc<ConnectedServer>, remote: McpToolSpec, name: String) -> Self {
        // Remote `annotations.readOnlyHint == true` maps to `ToolExecutionMode::Parallel`
        // (surfacing discovered read-only MCP tools alongside `ToolOrigin::Mcp`), while
        // omitted or `false` `readOnlyHint` stays `ToolExecutionMode::Sequential`.
        let execution_mode = if remote.read_only_hint {
            ToolExecutionMode::Parallel
        } else {
            ToolExecutionMode::Sequential
        };
        let frozen_remote = remote.clone();
        let remote_name = remote.name.clone();
        let title = remote
            .title
            .clone()
            .or_else(|| remote.annotation_title.clone())
            .filter(|title| !title.is_empty());
        let label = format!("{}/{remote_name}", server.name);
        let description = remote
            .description
            .clone()
            .map(|description| description.trim().to_string())
            .filter(|description| !description.is_empty())
            .or(title)
            .unwrap_or_else(|| format!("MCP tool {remote_name} from server {}", server.name));
        let output_schema =
            super::super::output_schema::result_schema_raw(remote.output_schema.as_ref());
        let parameters = normalize_input_schema_raw(&remote.input_schema)
            .expect("decoded MCP input schema remains serializable");
        Self {
            descriptor: McpToolDescriptor {
                server_name: server.name.clone(),
                remote_name: remote_name.clone(),
                name,
                label,
                description,
                parameters,
            },
            server,
            frozen_remote,
            remote_name,
            output_schema,
            execution_mode,
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn structured_output(&self, result: &ToolResult) -> Option<Arc<RawValue>> {
        // Respect hook replacement/invalidation of the typed CallToolResult.
        result.structured_content.clone()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: Some(self.output_schema.clone()),
            constrained_sampling: None,
            name: self.descriptor.name.clone(),
            label: self.descriptor.label.clone(),
            description: self.descriptor.description.clone(),
            parameters: self.descriptor.parameters.clone(),
            execution_mode: self.execution_mode,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        if !input.get().starts_with('{') {
            return Err(ToolError::InvalidArguments(
                "arguments must be a JSON object".to_string(),
            ));
        }
        let request = RawRequest::tools_call(self.remote_name.clone(), &input)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        let response = self
            .server
            .request(&context, request, &self.remote_name, &updates)
            .await
            .map_err(|error| error.into_tool_error(&self.server.name))?;
        let readable_resources = self.server.resources_visible()
            && context
                .session
                .active_tools()
                .is_ok_and(|tools| tools.iter().any(|name| name == "read_mcp_resource"));
        project_raw_result_with_resources(
            &self.server.name,
            &self.remote_name,
            response,
            readable_resources,
        )
        .map_err(|error| ToolError::Execution(error.to_string()))
    }
}

impl McpToolSet {
    pub(super) fn needs_tool_search(&self) -> bool {
        self.inner
            .servers
            .iter()
            .any(|server| server.policy.uses_deferred())
    }

    pub(super) fn resource_discovery(&self) -> ToolDiscovery {
        let direct = self.inner.servers.iter().any(|server| {
            server.resources_visible() && server.policy.exposure == McpExposure::Direct
        });
        ToolDiscovery {
            origin: pi_plugin::ToolOrigin::Mcp,
            exposure: if direct {
                ToolExposure::Direct
            } else {
                ToolExposure::Deferred
            },
            namespace: Some(ToolNamespace {
                name: "mcp_resources".into(),
                aliases: Vec::new(),
                description: Some("Resources provided by MCP servers".into()),
                instructions: Some(
                    self.inner
                        .servers
                        .iter()
                        .filter(|server| server.resources_visible())
                        .filter_map(|server| {
                            server.connection.instructions().map(|instructions| {
                                format!(
                                    "Instructions for MCP resources from `{}`:\n{instructions}",
                                    server.name
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                ),
            }),
        }
    }
}
