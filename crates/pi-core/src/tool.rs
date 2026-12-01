use std::sync::Arc;

use crate::{ContentBlock, Usage};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSchemaStrict {
    Prefer,
    Require,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GrammarFormat {
    #[serde(rename = "openai_lark")]
    OpenAiLark,
    #[serde(rename = "openai_regex")]
    OpenAiRegex,
}

/// Requested provider-side argument sampling, independent of execution validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstrainedSampling {
    Disabled,
    JsonSchema {
        strict: ToolSchemaStrict,
    },
    Grammar {
        variants: std::collections::BTreeMap<GrammarFormat, String>,
    },
}

impl Serialize for ConstrainedSampling {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Disabled => false.serialize(serializer),
            Self::JsonSchema { strict } => {
                serde_json::json!({"type":"json_schema","strict":strict}).serialize(serializer)
            }
            Self::Grammar { variants } => {
                serde_json::json!({"type":"grammar","variants":variants}).serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for ConstrainedSampling {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Config {
            JsonSchema {
                strict: ToolSchemaStrict,
            },
            Grammar {
                variants: std::collections::BTreeMap<GrammarFormat, String>,
            },
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Disabled(bool),
            Config(Config),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Disabled(false) => Ok(Self::Disabled),
            Wire::Disabled(true) => Err(serde::de::Error::custom(
                "constrained sampling boolean must be false",
            )),
            Wire::Config(Config::JsonSchema { strict }) => Ok(Self::JsonSchema { strict }),
            Wire::Config(Config::Grammar { variants }) => Ok(Self::Grammar { variants }),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Arc<RawValue>,
    pub output_schema: Option<Arc<RawValue>>,
    pub constrained_sampling: Option<ConstrainedSampling>,
    pub execution_mode: ToolExecutionMode,
    pub prompt_snippet: Option<String>,
    pub prompt_guidelines: Vec<String>,
}

/// A model-visible tool definition carried by the transcript. Executable and
/// presentation-only metadata intentionally stays on `ToolSpec`.
impl PartialEq for ToolSpec {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.label == other.label
            && self.description == other.description
            && self.parameters.get() == other.parameters.get()
            && option_document_eq(&self.output_schema, &other.output_schema)
            && self.constrained_sampling == other.constrained_sampling
            && self.execution_mode == other.execution_mode
            && self.prompt_snippet == other.prompt_snippet
            && self.prompt_guidelines == other.prompt_guidelines
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDeclaration {
    pub name: String,
    pub description: String,
    pub parameters: Arc<RawValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constrained_sampling: Option<ConstrainedSampling>,
}

impl PartialEq for ToolDeclaration {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.parameters.get() == other.parameters.get()
            && self.constrained_sampling == other.constrained_sampling
    }
}

impl From<&ToolSpec> for ToolDeclaration {
    fn from(spec: &ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.parameters.clone(),
            constrained_sampling: spec.constrained_sampling.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReference {
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub content: Vec<ContentBlock>,
    pub structured_content: Option<Arc<RawValue>>,
    pub details: Option<Arc<RawValue>>,
    pub usage: Option<Usage>,
    pub added_tool_names: Option<Vec<String>>,
    pub is_error: bool,
    pub terminate: bool,
}

impl PartialEq for ToolResult {
    fn eq(&self, other: &Self) -> bool {
        self.content == other.content
            && option_document_eq(&self.structured_content, &other.structured_content)
            && option_document_eq(&self.details, &other.details)
            && self.usage == other.usage
            && self.added_tool_names == other.added_tool_names
            && self.is_error == other.is_error
            && self.terminate == other.terminate
    }
}

impl ToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::Text(crate::TextContent::new(text))],
            structured_content: None,
            details: None,
            usage: None,
            added_tool_names: None,
            is_error: false,
            terminate: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(text)
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolUpdate {
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Arc<RawValue>>,
}

impl PartialEq for ToolUpdate {
    fn eq(&self, other: &Self) -> bool {
        self.content == other.content && option_document_eq(&self.details, &other.details)
    }
}

fn option_document_eq(left: &Option<Arc<RawValue>>, right: &Option<Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.get() == right.get(),
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod raw_contract_tests {
    use super::*;
    use crate::json::parse_raw_value;

    fn document(raw: &str) -> Arc<RawValue> {
        parse_raw_value(raw.as_bytes()).unwrap()
    }

    #[test]
    fn tool_contracts_retain_canonical_raw_documents() {
        let parameters = document(r#"{"type":"object","future":[[[0]]]}"#);
        let spec = ToolSpec {
            name: "raw".into(),
            label: "Raw".into(),
            description: "raw contract".into(),
            parameters: parameters.clone(),
            output_schema: None,
            constrained_sampling: None,
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        };
        assert!(Arc::ptr_eq(&spec.parameters, &parameters));

        let details = document(r#"{"vendor":{"deep":[[[1]]]}}"#);
        let result = ToolResult {
            content: Vec::new(),
            structured_content: None,
            details: Some(details.clone()),
            usage: None,
            added_tool_names: None,
            is_error: false,
            terminate: false,
        };
        assert!(Arc::ptr_eq(result.details.as_ref().unwrap(), &details));
    }

    #[test]
    fn tool_contract_equality_uses_exact_raw_values() {
        let left = ToolDeclaration {
            name: "raw".into(),
            description: "raw contract".into(),
            parameters: document(r#"{"a":1,"b":2}"#),
            constrained_sampling: None,
        };
        let right = ToolDeclaration {
            name: "raw".into(),
            description: "raw contract".into(),
            parameters: document(r#"{ "b" : 2, "a" : 1 }"#),
            constrained_sampling: None,
        };

        assert_ne!(left, right);
    }
}
