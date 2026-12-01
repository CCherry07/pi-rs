use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{DeferredHandle, ResponseMetadata, StopReason, ToolCallId, Usage};

/// Fields that a provider can discover after the stream has started.
///
/// Each `Some` value replaces the corresponding response field; omitted
/// values leave prior state unchanged. Providers should emit a patch as soon
/// as upstream supplies the value so failures retain all metadata observed
/// before the terminal event.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseMetadataPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub response_model: Option<String>,
    pub response_id: Option<String>,
    pub diagnostics: Option<Vec<Arc<RawValue>>>,
    pub deferred: Option<DeferredHandle>,
    pub raw_stop_reason: Option<String>,
    pub end_turn: Option<bool>,
}

impl PartialEq for ResponseMetadataPatch {
    fn eq(&self, other: &Self) -> bool {
        self.usage == other.usage
            && self.response_model == other.response_model
            && self.response_id == other.response_id
            && option_document_vec_eq(&self.diagnostics, &other.diagnostics)
            && self.deferred == other.deferred
            && self.raw_stop_reason == other.raw_stop_reason
            && self.end_turn == other.end_turn
    }
}

fn option_document_vec_eq(
    left: &Option<Vec<Arc<RawValue>>>,
    right: &Option<Vec<Arc<RawValue>>>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| left.get() == right.get())
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ContentMetadata {
    Thinking { redacted: Option<bool> },
    ToolCall { namespace: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum StreamEvent {
    Start {
        metadata: ResponseMetadata,
    },
    Metadata {
        patch: ResponseMetadataPatch,
    },
    ContentMetadata {
        content_index: usize,
        metadata: ContentMetadata,
    },
    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        text_signature: Option<String>,
    },
    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        content_index: usize,
        thinking_signature: Option<String>,
    },
    ToolCallStart {
        content_index: usize,
        id: ToolCallId,
        name: String,
    },
    ToolCallDelta {
        content_index: usize,
        arguments_delta: String,
    },
    ToolCallEnd {
        content_index: usize,
        thought_signature: Option<String>,
    },
    Done {
        reason: StopReason,
        usage: Usage,
    },
}

impl<'de> Deserialize<'de> for StreamEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Head {
            #[serde(rename = "type")]
            kind: String,
        }
        #[derive(Deserialize)]
        struct Start {
            metadata: ResponseMetadata,
        }
        #[derive(Deserialize)]
        struct Metadata {
            patch: ResponseMetadataPatch,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Meta {
            content_index: usize,
            metadata: ContentMetadata,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Index {
            content_index: usize,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Delta {
            content_index: usize,
            delta: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TextEnd {
            content_index: usize,
            text_signature: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ThinkingEnd {
            content_index: usize,
            thinking_signature: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct CallStart {
            content_index: usize,
            id: ToolCallId,
            name: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct CallDelta {
            content_index: usize,
            arguments_delta: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct CallEnd {
            content_index: usize,
            thought_signature: Option<String>,
        }
        #[derive(Deserialize)]
        struct Done {
            reason: StopReason,
            usage: Usage,
        }
        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        let Head { kind } = from_raw(raw.as_ref()).map_err(serde::de::Error::custom)?;
        macro_rules! p {
            ($t:ty) => {
                from_raw::<$t>(raw.as_ref()).map_err(serde::de::Error::custom)?
            };
        }
        Ok(match kind.as_str() {
            "start" => {
                let Start { metadata } = p!(Start);
                Self::Start { metadata }
            }
            "metadata" => {
                let Metadata { patch } = p!(Metadata);
                Self::Metadata { patch }
            }
            "contentMetadata" => {
                let Meta {
                    content_index,
                    metadata,
                } = p!(Meta);
                Self::ContentMetadata {
                    content_index,
                    metadata,
                }
            }
            "textStart" => {
                let Index { content_index } = p!(Index);
                Self::TextStart { content_index }
            }
            "textDelta" => {
                let Delta {
                    content_index,
                    delta,
                } = p!(Delta);
                Self::TextDelta {
                    content_index,
                    delta,
                }
            }
            "textEnd" => {
                let TextEnd {
                    content_index,
                    text_signature,
                } = p!(TextEnd);
                Self::TextEnd {
                    content_index,
                    text_signature,
                }
            }
            "thinkingStart" => {
                let Index { content_index } = p!(Index);
                Self::ThinkingStart { content_index }
            }
            "thinkingDelta" => {
                let Delta {
                    content_index,
                    delta,
                } = p!(Delta);
                Self::ThinkingDelta {
                    content_index,
                    delta,
                }
            }
            "thinkingEnd" => {
                let ThinkingEnd {
                    content_index,
                    thinking_signature,
                } = p!(ThinkingEnd);
                Self::ThinkingEnd {
                    content_index,
                    thinking_signature,
                }
            }
            "toolCallStart" => {
                let CallStart {
                    content_index,
                    id,
                    name,
                } = p!(CallStart);
                Self::ToolCallStart {
                    content_index,
                    id,
                    name,
                }
            }
            "toolCallDelta" => {
                let CallDelta {
                    content_index,
                    arguments_delta,
                } = p!(CallDelta);
                Self::ToolCallDelta {
                    content_index,
                    arguments_delta,
                }
            }
            "toolCallEnd" => {
                let CallEnd {
                    content_index,
                    thought_signature,
                } = p!(CallEnd);
                Self::ToolCallEnd {
                    content_index,
                    thought_signature,
                }
            }
            "done" => {
                let Done { reason, usage } = p!(Done);
                Self::Done { reason, usage }
            }
            _ => return Err(serde::de::Error::custom("unsupported stream event type")),
        })
    }
}

fn from_raw<T: serde::de::DeserializeOwned>(raw: &RawValue) -> Result<T, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(raw.get());
    de.disable_recursion_limit();
    let value = T::deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}
