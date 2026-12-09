//! Typed non-chat model values. Existing chat selections and session wire values stay unchanged.
use std::collections::BTreeMap;
use std::sync::Arc;

use indexmap::IndexMap;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{
    ContentBlock, ImageContent, ModelCost, ModelId, ModelInput, ModelInputLimits, ModelSpec,
    ProviderId, Usage,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelType {
    Chat,
    Classifier,
    Image,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierModelSpec {
    pub provider: ProviderId,
    pub id: ModelId,
    pub name: String,
    pub api: String,
    pub base_url: Option<String>,
    pub input: Vec<ModelInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    pub cost: ModelCost,
    pub context_window: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<Arc<RawValue>>,
}

impl PartialEq for ClassifierModelSpec {
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.id == other.id
            && self.name == other.name
            && self.api == other.api
            && self.base_url == other.base_url
            && self.input == other.input
            && self.input_limits == other.input_limits
            && self.cost == other.cost
            && self.context_window == other.context_window
            && self.headers == other.headers
            && option_document_eq(&self.compat, &other.compat)
    }
}

impl ClassifierModelSpec {
    pub fn new(
        provider: impl Into<ProviderId>,
        id: impl Into<ModelId>,
        name: impl Into<String>,
        api: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            id: id.into(),
            name: name.into(),
            api: api.into(),
            base_url: None,
            input: vec![ModelInput::Text],
            input_limits: None,
            cost: ModelCost::default(),
            context_window: 128_000,
            headers: BTreeMap::new(),
            compat: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageModelSpec {
    pub provider: ProviderId,
    pub id: ModelId,
    pub name: String,
    pub api: String,
    pub base_url: Option<String>,
    pub input: Vec<ModelInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    pub output: Vec<ModelInput>,
    pub cost: ModelCost,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl ImageModelSpec {
    pub fn new(
        provider: impl Into<ProviderId>,
        id: impl Into<ModelId>,
        name: impl Into<String>,
        api: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            id: id.into(),
            name: name.into(),
            api: api.into(),
            base_url: None,
            input: vec![ModelInput::Text],
            input_limits: None,
            output: vec![ModelInput::Image],
            cost: ModelCost::default(),
            headers: BTreeMap::new(),
        }
    }
}

/// A typed, credential-free catalog entry. Chat-only APIs continue to expose `ModelSpec`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AnyModelSpec {
    Chat(ModelSpec),
    Classifier(ClassifierModelSpec),
    Image(ImageModelSpec),
}

impl<'de> Deserialize<'de> for AnyModelSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Head {
            #[serde(rename = "type")]
            model_type: ModelType,
        }
        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        let Head { model_type } = from_raw(raw.as_ref()).map_err(serde::de::Error::custom)?;
        match model_type {
            ModelType::Chat => from_raw(raw.as_ref()).map(Self::Chat),
            ModelType::Classifier => from_raw(raw.as_ref()).map(Self::Classifier),
            ModelType::Image => from_raw(raw.as_ref()).map(Self::Image),
        }
        .map_err(serde::de::Error::custom)
    }
}

fn from_raw<T: serde::de::DeserializeOwned>(raw: &RawValue) -> Result<T, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(raw.get());
    de.disable_recursion_limit();
    let value = T::deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}

impl AnyModelSpec {
    pub fn model_type(&self) -> ModelType {
        match self {
            Self::Chat(_) => ModelType::Chat,
            Self::Classifier(_) => ModelType::Classifier,
            Self::Image(_) => ModelType::Image,
        }
    }
    pub fn provider(&self) -> &ProviderId {
        match self {
            Self::Chat(m) => &m.provider,
            Self::Classifier(m) => &m.provider,
            Self::Image(m) => &m.provider,
        }
    }
    pub fn id(&self) -> &ModelId {
        match self {
            Self::Chat(m) => &m.id,
            Self::Classifier(m) => &m.id,
            Self::Image(m) => &m.id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClassifierQuestion {
    Choice {
        instructions: String,
        criteria: IndexMap<String, String>,
    },
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
    Bool {
        instructions: String,
        criteria: ClassifierBoolCriteria,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassifierBoolCriteria {
    #[serde(rename = "true")]
    pub when_true: String,
    #[serde(rename = "false")]
    pub when_false: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassifierContext {
    pub state: BTreeMap<String, Arc<RawValue>>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "classifier_images"
    )]
    pub images: Vec<ImageContent>,
    pub questions: IndexMap<String, ClassifierQuestion>,
}

impl PartialEq for ClassifierContext {
    fn eq(&self, other: &Self) -> bool {
        document_map_eq(&self.state, &other.state)
            && self.images == other.images
            && self.questions == other.questions
    }
}

impl ClassifierContext {
    pub fn validate(&self) -> Result<(), String> {
        if self.questions.is_empty() {
            return Err("questions must be a non-empty object".into());
        }
        for (id, question) in &self.questions {
            let empty = match question {
                ClassifierQuestion::Choice { criteria, .. } => criteria.is_empty(),
                ClassifierQuestion::Score { criteria, .. } => criteria.is_empty(),
                ClassifierQuestion::Bool { .. } => false,
            };
            if empty {
                return Err(format!("question {id}: criteria must be non-empty"));
            }
        }
        Ok(())
    }
}

mod classifier_images {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        images: &[ImageContent],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        images
            .iter()
            .cloned()
            .map(ContentBlock::Image)
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<ImageContent>, D::Error> {
        Vec::<ContentBlock>::deserialize(deserializer)?
            .into_iter()
            .map(|block| match block {
                ContentBlock::Image(image) => Ok(image),
                _ => Err(serde::de::Error::custom(
                    "classifier images must contain only image blocks",
                )),
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClassifierAnswer {
    Choice {
        choice: String,
        probabilities: IndexMap<String, f64>,
        confidence: f64,
    },
    Score {
        score: f64,
        confidence: f64,
    },
    Bool {
        probability: f64,
    },
}

/// Answers retain question insertion order, as in the model's JSON object.
pub type ClassifierAnswers = IndexMap<String, ClassifierAnswer>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelCallStopReason {
    Stop,
    Error,
    Aborted,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierResult {
    pub api: String,
    pub provider: ProviderId,
    pub model: ModelId,
    pub answers: ClassifierAnswers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub stop_reason: ModelCallStopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
}

impl ClassifierResult {
    pub fn failure(
        model: &ClassifierModelSpec,
        error: String,
        reason: ModelCallStopReason,
        timestamp_ms: i64,
    ) -> Self {
        Self {
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            answers: IndexMap::new(),
            response_id: None,
            usage: None,
            stop_reason: reason,
            error_message: Some(error),
            timestamp_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImagesContext {
    pub input: Vec<ContentBlock>,
}

impl ImagesContext {
    pub fn validate(&self) -> Result<(), String> {
        if self.input.is_empty() {
            return Err("input must be a non-empty array".into());
        }
        if self
            .input
            .iter()
            .any(|block| !matches!(block, ContentBlock::Text(_) | ContentBlock::Image(_)))
        {
            return Err("input must contain only text or image blocks".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Arc<RawValue>>,
}

impl PartialEq for ImagesOptions {
    fn eq(&self, other: &Self) -> bool {
        self.aspect_ratio == other.aspect_ratio
            && self.size == other.size
            && self.session_id == other.session_id
            && document_map_eq(&self.metadata, &other.metadata)
    }
}

impl ImagesOptions {
    pub fn is_empty(&self) -> bool {
        self.aspect_ratio.is_none()
            && self.size.is_none()
            && self.session_id.is_none()
            && self.metadata.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesResult {
    pub api: String,
    pub provider: ProviderId,
    pub model: ModelId,
    pub output: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub stop_reason: ModelCallStopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
}

impl ImagesResult {
    pub fn failure(
        model: &ImageModelSpec,
        error: String,
        reason: ModelCallStopReason,
        timestamp_ms: i64,
    ) -> Self {
        Self {
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            output: Vec::new(),
            response_id: None,
            usage: None,
            stop_reason: reason,
            error_message: Some(error),
            timestamp_ms,
        }
    }
}

fn option_document_eq(left: &Option<Arc<RawValue>>, right: &Option<Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.get() == right.get(),
        (None, None) => true,
        _ => false,
    }
}

fn document_map_eq(
    left: &BTreeMap<String, Arc<RawValue>>,
    right: &BTreeMap<String, Arc<RawValue>>,
) -> bool {
    left.len() == right.len()
        && left.iter().all(|(name, left)| {
            right
                .get(name)
                .is_some_and(|right| left.get() == right.get())
        })
}
