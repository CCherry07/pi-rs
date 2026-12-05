#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Domain-neutral policy hook that converts and resizes images returned by tools
//! to match the active model's inline image limits.

use pi_core::{ContentBlock, PluginId};
use pi_media::image::{ImagePolicy, normalize_tool_result_images};
use pi_plugin::{AgentPluginContext, Plugin, PluginError, ToolResultEvent, ToolResultPatch};

pub const DEFAULT_PLUGIN_ID: &str = "tool-result-image-normalizer";

#[derive(Clone, Debug)]
pub struct ToolResultImageNormalizer {
    plugin_id: PluginId,
    auto_resize: bool,
}

impl Default for ToolResultImageNormalizer {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ToolResultImageNormalizer {
    pub fn new(auto_resize: bool) -> Self {
        Self {
            plugin_id: PluginId::new(DEFAULT_PLUGIN_ID),
            auto_resize,
        }
    }

    pub fn with_plugin_id(mut self, plugin_id: impl Into<PluginId>) -> Self {
        self.plugin_id = plugin_id.into();
        self
    }
}

#[pi_plugin::plugin]
impl Plugin for ToolResultImageNormalizer {
    fn id(&self) -> PluginId {
        self.plugin_id.clone()
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        if !event
            .result
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_)))
        {
            return Ok(ToolResultPatch::default());
        }
        let resize_options = context
            .models
            .current()?
            .and_then(|model| model.input_limits)
            .and_then(|limits| limits.images)
            .and_then(|images| images.resize)
            .unwrap_or_default();
        let policy = ImagePolicy {
            auto_resize: self.auto_resize,
            ..ImagePolicy::default()
        }
        .with_resize_options(resize_options);
        let content = event.result.content;
        let structured_content = event.result.structured_content;
        let normalized =
            tokio::task::spawn_blocking(move || normalize_tool_result_images(&content, &policy))
                .await;

        match normalized {
            Ok(Some(content)) => Ok(ToolResultPatch {
                content: Some(content),
                // A content patch normally invalidates structured output. Normalization only
                // changes the representation of image blocks, so retain the surviving value
                // produced by the tool and all earlier extension hooks.
                structured_content,
                ..ToolResultPatch::default()
            }),
            Ok(None) => Ok(ToolResultPatch::default()),
            Err(error) => {
                // A failed media worker cannot be allowed to erase a tool's already-produced
                // output. This mirrors per-image conversion/resize failures in pi-media.
                context.report_hook_error(
                    "tool_result",
                    format!("image normalization worker failed: {error}"),
                );
                Ok(ToolResultPatch::default())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pi_plugin::{AgentHook, AgentHookInterests};

    use super::*;

    #[test]
    fn normalizer_is_a_hook_only_generation_plugin_and_supports_custom_id() {
        let default_plugin = ToolResultImageNormalizer::default();
        assert_eq!(default_plugin.id().as_str(), DEFAULT_PLUGIN_ID);
        assert_eq!(
            default_plugin.hook_interests(),
            AgentHookInterests::from_hooks(&[AgentHook::ToolResult])
        );

        let custom = ToolResultImageNormalizer::new(false).with_plugin_id("custom-normalizer");
        assert_eq!(custom.id().as_str(), "custom-normalizer");
    }
}
