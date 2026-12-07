//! Durable Pi v4 session values, errors, and wire-compatible extension types.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use pi_core::{Usage, UsageCost};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, DeserializeOwned, MapAccess, Visitor},
    ser::SerializeMap,
};
use serde_json::{Map, Value, value::RawValue};

use super::projection::SessionContext;

pub use pi_core::session::*;

pub const SESSION_SCHEMA_VERSION: u32 = 4;
pub const MAIN_LANE: &str = "main";

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("session I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid session JSON at line {line}: {message}")]
    InvalidJson { line: usize, message: String },
    #[error("session header is missing or is not the first line")]
    MissingHeader,
    #[error("unsupported session schema version: {0}")]
    UnsupportedSchema(u32),
    #[error("session id already exists: {0}")]
    AlreadyExists(String),
    #[error("session entry was not found: {0}")]
    NotFound(String),
    #[error("invalid session entry: {0}")]
    InvalidEntry(String),
    #[error("invalid durable payload: {0}")]
    InvalidPayload(String),
    #[error("invalid lane: {0}")]
    InvalidLane(String),
    #[error("invalid session query: {0}")]
    InvalidQuery(String),
    #[error("invalid fork target: {0}")]
    InvalidForkTarget(String),
    #[error("session storage failed: {0}")]
    Storage(String),
}

impl From<SessionWireError> for HistoryError {
    fn from(error: SessionWireError) -> Self {
        match error {
            SessionWireError::InvalidPayload(message) => Self::InvalidPayload(message),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderKind {
    Header,
}

#[derive(Debug, Clone)]
pub struct SessionHeader {
    pub kind: HeaderKind,
    pub version: u32,
    pub id: String,
    pub created_at: i64,
    pub parent_session_id: Option<String>,
    pub metadata: Option<Arc<RawValue>>,
    /// Preserved top-level wire extension fields (for example Pi v4 `"cwd"`).
    /// Keeps core `pi-session` domain-neutral while round-tripping existing v4
    /// headers byte-compatibly.
    pub extra: BTreeMap<String, Arc<RawValue>>,
}

const RESERVED_HEADER_KEYS: &[&str] = &[
    "kind",
    "version",
    "id",
    "createdAt",
    "parentSessionId",
    "metadata",
];

impl Serialize for SessionHeader {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut count = 4 + self.extra.len();
        if self.parent_session_id.is_some() {
            count += 1;
        }
        if self.metadata.is_some() {
            count += 1;
        }
        let mut map = serializer.serialize_map(Some(count))?;
        map.serialize_entry("kind", &self.kind)?;
        map.serialize_entry("version", &self.version)?;
        map.serialize_entry("id", &self.id)?;
        map.serialize_entry("createdAt", &self.created_at)?;
        for (key, value) in &self.extra {
            if !RESERVED_HEADER_KEYS.contains(&key.as_str()) {
                map.serialize_entry(key, value.as_ref())?;
            }
        }
        if let Some(parent_session_id) = &self.parent_session_id {
            map.serialize_entry("parentSessionId", parent_session_id)?;
        }
        if let Some(metadata) = &self.metadata {
            map.serialize_entry("metadata", metadata.as_ref())?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for SessionHeader {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HeaderVisitor;

        impl<'de> Visitor<'de> for HeaderVisitor {
            type Value = SessionHeader;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a session header object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind: Option<HeaderKind> = None;
                let mut version: Option<u32> = None;
                let mut id: Option<String> = None;
                let mut created_at: Option<i64> = None;
                let mut parent_session_id: Option<String> = None;
                let mut metadata: Option<Arc<RawValue>> = None;
                let mut extra: BTreeMap<String, Arc<RawValue>> = BTreeMap::new();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "version" => {
                            if version.is_some() {
                                return Err(de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value()?);
                        }
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "createdAt" => {
                            if created_at.is_some() {
                                return Err(de::Error::duplicate_field("createdAt"));
                            }
                            created_at = Some(map.next_value()?);
                        }
                        "parentSessionId" => {
                            if parent_session_id.is_some() {
                                return Err(de::Error::duplicate_field("parentSessionId"));
                            }
                            parent_session_id = Some(map.next_value()?);
                        }
                        "metadata" => {
                            if metadata.is_some() {
                                return Err(de::Error::duplicate_field("metadata"));
                            }
                            let raw: Box<RawValue> = map.next_value()?;
                            if pi_core::json::raw_value_kind(&raw)
                                != pi_core::json::JsonKind::Object
                            {
                                return Err(de::Error::custom(
                                    "session header metadata must be a JSON object",
                                ));
                            }
                            metadata = Some(Arc::from(raw));
                        }
                        _ => {
                            let raw: Box<RawValue> = map.next_value()?;
                            extra.insert(key, Arc::from(raw));
                        }
                    }
                }

                Ok(SessionHeader {
                    kind: kind.ok_or_else(|| de::Error::missing_field("kind"))?,
                    version: version.ok_or_else(|| de::Error::missing_field("version"))?,
                    id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    created_at: created_at.ok_or_else(|| de::Error::missing_field("createdAt"))?,
                    parent_session_id,
                    metadata,
                    extra,
                })
            }
        }

        deserializer.deserialize_map(HeaderVisitor)
    }
}

impl PartialEq for SessionHeader {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.version == other.version
            && self.id == other.id
            && self.created_at == other.created_at
            && self.parent_session_id == other.parent_session_id
            && optional_raw_eq(&self.metadata, &other.metadata)
            && self.extra.len() == other.extra.len()
            && self
                .extra
                .iter()
                .zip(other.extra.iter())
                .all(|((lk, lv), (rk, rv))| lk == rk && lv.get() == rv.get())
    }
}

const INITIAL_TOOL_SELECTION: &str = "pi-rs.initialToolSelection";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitialToolSelection {
    schema_version: u32,
    active_tool_names: Vec<String>,
}

impl SessionHeader {
    pub fn initial_active_tools(&self) -> Result<Option<Vec<String>>, HistoryError> {
        let Some(value) = self.metadata_field(INITIAL_TOOL_SELECTION)? else {
            return Ok(None);
        };
        let selection: InitialToolSelection =
            deserialize_raw_value(&value, "initial tool selection")?;
        if selection.schema_version != 1 {
            return Err(HistoryError::InvalidPayload(
                "unsupported initial tool selection schemaVersion".into(),
            ));
        }
        Ok(Some(selection.active_tool_names))
    }

    pub fn set_initial_active_tools(&mut self, tools: Vec<String>) -> Result<(), HistoryError> {
        self.set_metadata_field(
            INITIAL_TOOL_SELECTION,
            Some(serialize_raw_value(
                &InitialToolSelection {
                    schema_version: 1,
                    active_tool_names: tools,
                },
                "initial tool selection",
            )?),
        )
    }

    pub fn with_initial_tools(
        &self,
        mut context: SessionContext,
    ) -> Result<SessionContext, HistoryError> {
        if context.active_tool_names.is_none() {
            context.active_tool_names = self.initial_active_tools()?;
        }
        Ok(context)
    }

    pub fn new(id: impl Into<String>) -> Self {
        Self {
            kind: HeaderKind::Header,
            version: SESSION_SCHEMA_VERSION,
            id: id.into(),
            created_at: crate::now_ms(),
            parent_session_id: None,
            metadata: None,
            extra: BTreeMap::new(),
        }
    }

    /// Reads a preserved top-level wire extension field by name (e.g. Pi v4 `"cwd"`).
    pub fn wire_field(&self, key: &str) -> Option<&Arc<RawValue>> {
        self.extra.get(key)
    }

    /// Decodes a preserved top-level wire extension field by name.
    pub fn wire_field_as<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, HistoryError> {
        let Some(value) = self.extra.get(key) else {
            return Ok(None);
        };
        deserialize_raw_value(value, key).map(Some)
    }

    /// Inserts or removes a top-level wire extension field. Reserved header keys are rejected.
    pub fn set_wire_field(
        &mut self,
        key: impl Into<String>,
        value: Option<Arc<RawValue>>,
    ) -> Result<(), HistoryError> {
        let key = key.into();
        if RESERVED_HEADER_KEYS.contains(&key.as_str()) {
            return Err(HistoryError::InvalidPayload(format!(
                "cannot set reserved session header key `{key}` as a wire extension"
            )));
        }
        match value {
            Some(value) => {
                self.extra.insert(key, value);
            }
            None => {
                self.extra.remove(&key);
            }
        }
        Ok(())
    }

    /// Serializes and sets (or clears) a top-level wire extension field.
    pub fn set_wire_field_value<T: Serialize>(
        &mut self,
        key: impl Into<String>,
        value: Option<&T>,
    ) -> Result<(), HistoryError> {
        let raw = value
            .map(|value| serialize_raw_value(value, "session header wire field"))
            .transpose()?;
        self.set_wire_field(key, raw)
    }

    /// Validates `key` is not a reserved header field and serializes `value` as raw JSON.
    pub fn encode_wire_field<T: Serialize>(
        key: &str,
        value: &T,
    ) -> Result<Arc<RawValue>, HistoryError> {
        if RESERVED_HEADER_KEYS.contains(&key) {
            return Err(HistoryError::InvalidPayload(format!(
                "cannot set reserved session header key `{key}` as a wire extension"
            )));
        }
        serialize_raw_value(value, "session header wire field")
    }

    pub fn metadata_from_map(
        metadata: Option<Map<String, Value>>,
    ) -> Result<Option<Arc<RawValue>>, HistoryError> {
        metadata
            .map(|metadata| serialize_raw_value(&metadata, "session metadata"))
            .transpose()
    }

    pub fn set_metadata_value<T: Serialize>(
        &mut self,
        key: &str,
        value: Option<&T>,
    ) -> Result<(), HistoryError> {
        Self::update_metadata_value(&mut self.metadata, key, value)
    }

    pub fn update_metadata_value<T: Serialize>(
        metadata: &mut Option<Arc<RawValue>>,
        key: &str,
        value: Option<&T>,
    ) -> Result<(), HistoryError> {
        let value = value
            .map(|value| serialize_raw_value(value, "session metadata value"))
            .transpose()?;
        Self::update_metadata_field(metadata, key, value)
    }

    pub fn metadata_field(&self, key: &str) -> Result<Option<Arc<RawValue>>, HistoryError> {
        let Some(metadata) = &self.metadata else {
            return Ok(None);
        };
        let fields: RawObject = deserialize_raw_value(metadata, "session metadata")?;
        Ok(fields
            .0
            .into_iter()
            .find_map(|(name, value)| (name == key).then_some(value)))
    }

    pub fn set_metadata_field(
        &mut self,
        key: &str,
        value: Option<Arc<RawValue>>,
    ) -> Result<(), HistoryError> {
        Self::update_metadata_field(&mut self.metadata, key, value)
    }

    pub fn update_metadata_field(
        metadata: &mut Option<Arc<RawValue>>,
        key: &str,
        value: Option<Arc<RawValue>>,
    ) -> Result<(), HistoryError> {
        let was_present = metadata.is_some();
        let mut fields: RawObject = metadata
            .as_deref()
            .map(|metadata| deserialize_raw_value(metadata, "session metadata"))
            .transpose()?
            .unwrap_or_default();
        fields.0.retain(|(name, _)| name != key);
        if let Some(value) = value {
            fields.0.push((key.to_string(), value));
        } else if !was_present {
            return Ok(());
        }
        *metadata = Some(serialize_raw_value(&fields, "session metadata")?);
        Ok(())
    }
}

fn deserialize_raw_value<T: DeserializeOwned>(
    value: &RawValue,
    description: &str,
) -> Result<T, HistoryError> {
    let mut deserializer = serde_json::Deserializer::from_str(value.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(serde_stacker::Deserializer::new(&mut deserializer))
        .map_err(|error| HistoryError::InvalidPayload(format!("invalid {description}: {error}")))?;
    deserializer
        .end()
        .map_err(|error| HistoryError::InvalidPayload(format!("invalid {description}: {error}")))?;
    Ok(value)
}

fn serialize_raw_value<T: Serialize + ?Sized>(
    value: &T,
    description: &str,
) -> Result<Arc<RawValue>, HistoryError> {
    serde_json::value::to_raw_value(value)
        .map(Arc::from)
        .map_err(|error| HistoryError::InvalidPayload(format!("invalid {description}: {error}")))
}

#[derive(Default)]
struct RawObject(Vec<(String, Arc<RawValue>)>);

impl<'de> Deserialize<'de> for RawObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RawObject;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut fields = Vec::<(String, Arc<RawValue>)>::new();
                while let Some((key, value)) = map.next_entry::<String, Arc<RawValue>>()? {
                    if let Some((_, previous)) = fields.iter_mut().find(|(name, _)| *name == key) {
                        *previous = value;
                    } else {
                        fields.push((key, value));
                    }
                }
                Ok(RawObject(fields))
            }
        }

        deserializer.deserialize_map(Visitor)
    }
}

impl Serialize for RawObject {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Run,
    Compaction,
    Navigation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum OperationIntent {
    Run {
        original_prompt: Vec<AgentMessage>,
        initial_messages: Vec<ProvisionedEntry>,
        #[serde(skip_serializing_if = "Option::is_none")]
        system_prompt_override: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[serde(default, deserialize_with = "deserialize_optional_raw_object")]
        resume_data: Option<Arc<RawValue>>,
    },
    Compaction {
        #[serde(skip_serializing_if = "Option::is_none")]
        custom_instructions: Option<String>,
        result_entry_id: String,
    },
    Navigation {
        target_id: Option<String>,
        summarize: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        custom_instructions: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary_entry_id: Option<String>,
    },
}

impl PartialEq for OperationIntent {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Run {
                    original_prompt: left_prompt,
                    initial_messages: left_messages,
                    system_prompt_override: left_override,
                    resume_data: left_resume,
                },
                Self::Run {
                    original_prompt: right_prompt,
                    initial_messages: right_messages,
                    system_prompt_override: right_override,
                    resume_data: right_resume,
                },
            ) => {
                left_prompt == right_prompt
                    && left_messages == right_messages
                    && left_override == right_override
                    && optional_raw_eq(left_resume, right_resume)
            }
            (
                Self::Compaction {
                    custom_instructions: left_instructions,
                    result_entry_id: left_result,
                },
                Self::Compaction {
                    custom_instructions: right_instructions,
                    result_entry_id: right_result,
                },
            ) => left_instructions == right_instructions && left_result == right_result,
            (
                Self::Navigation {
                    target_id: left_target,
                    summarize: left_summarize,
                    custom_instructions: left_instructions,
                    label: left_label,
                    summary_entry_id: left_summary,
                },
                Self::Navigation {
                    target_id: right_target,
                    summarize: right_summarize,
                    custom_instructions: right_instructions,
                    label: right_label,
                    summary_entry_id: right_summary,
                },
            ) => {
                left_target == right_target
                    && left_summarize == right_summarize
                    && left_instructions == right_instructions
                    && left_label == right_label
                    && left_summary == right_summary
            }
            _ => false,
        }
    }
}

impl OperationIntent {
    pub fn kind(&self) -> OperationKind {
        match self {
            Self::Run { .. } => OperationKind::Run,
            Self::Compaction { .. } => OperationKind::Compaction,
            Self::Navigation { .. } => OperationKind::Navigation,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutcome {
    Completed,
    Aborted,
    Failed,
    Declined,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Assistant,
    Compaction,
    BranchSummary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueueKind {
    Steer,
    FollowUp,
    NextRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolReplay {
    Never,
    Safe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionStopReason {
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    Deferred,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output: Option<i64>,
    pub total_tokens: i64,
    #[serde(default)]
    pub cost: UsageCost,
}

impl From<&Usage> for SessionUsage {
    fn from(usage: &Usage) -> Self {
        Self {
            input: saturating_i64(usage.input),
            output: saturating_i64(usage.output),
            cache_read: saturating_i64(usage.cache_read),
            cache_write: saturating_i64(usage.cache_write),
            cache_write_1h: usage.cache_write_1h.map(saturating_i64),
            reasoning: usage.reasoning.map(saturating_i64),
            image_output: usage.image_output.map(saturating_i64),
            total_tokens: saturating_i64(usage.total_tokens),
            cost: usage.cost.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "cause",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum UsageAttribution {
    Assistant {
        run_id: String,
        entry_id: String,
        attempt: u32,
        stop_reason: SessionStopReason,
    },
    Compaction {
        run_id: String,
        entry_id: String,
        attempt: u32,
        stop_reason: SessionStopReason,
    },
    BranchSummary {
        run_id: String,
        entry_id: String,
        attempt: u32,
        stop_reason: SessionStopReason,
    },
    DeferredFetch {
        run_id: String,
        entry_id: String,
        attempt: u32,
        stop_reason: SessionStopReason,
    },
    Tool {
        run_id: String,
        entry_id: String,
        tool_call_id: String,
    },
    Hook {
        run_id: String,
        entry_id: String,
    },
    Adjustment {
        #[serde(skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        details: Option<Arc<RawValue>>,
    },
}

impl PartialEq for UsageAttribution {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Assistant {
                    run_id: left_run,
                    entry_id: left_entry,
                    attempt: left_attempt,
                    stop_reason: left_reason,
                },
                Self::Assistant {
                    run_id: right_run,
                    entry_id: right_entry,
                    attempt: right_attempt,
                    stop_reason: right_reason,
                },
            )
            | (
                Self::Compaction {
                    run_id: left_run,
                    entry_id: left_entry,
                    attempt: left_attempt,
                    stop_reason: left_reason,
                },
                Self::Compaction {
                    run_id: right_run,
                    entry_id: right_entry,
                    attempt: right_attempt,
                    stop_reason: right_reason,
                },
            )
            | (
                Self::BranchSummary {
                    run_id: left_run,
                    entry_id: left_entry,
                    attempt: left_attempt,
                    stop_reason: left_reason,
                },
                Self::BranchSummary {
                    run_id: right_run,
                    entry_id: right_entry,
                    attempt: right_attempt,
                    stop_reason: right_reason,
                },
            )
            | (
                Self::DeferredFetch {
                    run_id: left_run,
                    entry_id: left_entry,
                    attempt: left_attempt,
                    stop_reason: left_reason,
                },
                Self::DeferredFetch {
                    run_id: right_run,
                    entry_id: right_entry,
                    attempt: right_attempt,
                    stop_reason: right_reason,
                },
            ) => {
                left_run == right_run
                    && left_entry == right_entry
                    && left_attempt == right_attempt
                    && left_reason == right_reason
            }
            (
                Self::Tool {
                    run_id: left_run,
                    entry_id: left_entry,
                    tool_call_id: left_call,
                },
                Self::Tool {
                    run_id: right_run,
                    entry_id: right_entry,
                    tool_call_id: right_call,
                },
            ) => left_run == right_run && left_entry == right_entry && left_call == right_call,
            (
                Self::Hook {
                    run_id: left_run,
                    entry_id: left_entry,
                },
                Self::Hook {
                    run_id: right_run,
                    entry_id: right_entry,
                },
            ) => left_run == right_run && left_entry == right_entry,
            (
                Self::Adjustment {
                    run_id: left_run,
                    entry_id: left_entry,
                    details: left_details,
                },
                Self::Adjustment {
                    run_id: right_run,
                    entry_id: right_entry,
                    details: right_details,
                },
            ) => {
                left_run == right_run
                    && left_entry == right_entry
                    && match (left_details, right_details) {
                        (Some(left), Some(right)) => left.get() == right.get(),
                        (None, None) => true,
                        _ => false,
                    }
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    pub usage: SessionUsage,
    #[serde(flatten)]
    pub attribution: UsageAttribution,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LaneRecordEntry {
    OperationStarted {
        source_leaf_id: Option<String>,
        intent: OperationIntent,
    },
    AbortRequested {
        run_id: String,
    },
    OperationFinished {
        run_id: String,
        outcome: OperationOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<OperationError>,
    },
    StepAttempt {
        run_id: String,
        step: StepKind,
        attempt: u32,
        result_entry_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        compaction_reason: Option<CompactionReason>,
    },
    ToolStarted {
        run_id: String,
        assistant_entry_id: String,
        tool_index: usize,
        tool_call_id: String,
        tool_name: String,
        #[serde(deserialize_with = "deserialize_raw_object")]
        effective_args: Arc<RawValue>,
        result_entry_id: String,
        replay: ToolReplay,
    },
    QueueEnqueued {
        queue: QueueKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        target: ProvisionedEntry,
    },
    QueueCancelled {
        #[serde(skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        entry_id: String,
    },
    WriteDeferred {
        run_id: String,
        target: ProvisionedEntry,
    },
    Usage(UsageRecord),
}

impl PartialEq for LaneRecordEntry {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::OperationStarted {
                    source_leaf_id: left_source,
                    intent: left_intent,
                },
                Self::OperationStarted {
                    source_leaf_id: right_source,
                    intent: right_intent,
                },
            ) => left_source == right_source && left_intent == right_intent,
            (Self::AbortRequested { run_id: left }, Self::AbortRequested { run_id: right }) => {
                left == right
            }
            (
                Self::OperationFinished {
                    run_id: left_run,
                    outcome: left_outcome,
                    error: left_error,
                },
                Self::OperationFinished {
                    run_id: right_run,
                    outcome: right_outcome,
                    error: right_error,
                },
            ) => {
                left_run == right_run && left_outcome == right_outcome && left_error == right_error
            }
            (
                Self::StepAttempt {
                    run_id: left_run,
                    step: left_step,
                    attempt: left_attempt,
                    result_entry_id: left_result,
                    compaction_reason: left_reason,
                },
                Self::StepAttempt {
                    run_id: right_run,
                    step: right_step,
                    attempt: right_attempt,
                    result_entry_id: right_result,
                    compaction_reason: right_reason,
                },
            ) => {
                left_run == right_run
                    && left_step == right_step
                    && left_attempt == right_attempt
                    && left_result == right_result
                    && left_reason == right_reason
            }
            (
                Self::ToolStarted {
                    run_id: left_run,
                    assistant_entry_id: left_assistant,
                    tool_index: left_index,
                    tool_call_id: left_call,
                    tool_name: left_name,
                    effective_args: left_args,
                    result_entry_id: left_result,
                    replay: left_replay,
                },
                Self::ToolStarted {
                    run_id: right_run,
                    assistant_entry_id: right_assistant,
                    tool_index: right_index,
                    tool_call_id: right_call,
                    tool_name: right_name,
                    effective_args: right_args,
                    result_entry_id: right_result,
                    replay: right_replay,
                },
            ) => {
                left_run == right_run
                    && left_assistant == right_assistant
                    && left_index == right_index
                    && left_call == right_call
                    && left_name == right_name
                    && left_args.get() == right_args.get()
                    && left_result == right_result
                    && left_replay == right_replay
            }
            (
                Self::QueueEnqueued {
                    queue: left_queue,
                    run_id: left_run,
                    target: left_target,
                },
                Self::QueueEnqueued {
                    queue: right_queue,
                    run_id: right_run,
                    target: right_target,
                },
            ) => left_queue == right_queue && left_run == right_run && left_target == right_target,
            (
                Self::QueueCancelled {
                    run_id: left_run,
                    entry_id: left_entry,
                },
                Self::QueueCancelled {
                    run_id: right_run,
                    entry_id: right_entry,
                },
            ) => left_run == right_run && left_entry == right_entry,
            (
                Self::WriteDeferred {
                    run_id: left_run,
                    target: left_target,
                },
                Self::WriteDeferred {
                    run_id: right_run,
                    target: right_target,
                },
            ) => left_run == right_run && left_target == right_target,
            (Self::Usage(left), Self::Usage(right)) => left == right,
            _ => false,
        }
    }
}

fn deserialize_optional_raw_object<'de, D>(
    deserializer: D,
) -> Result<Option<Arc<RawValue>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Arc<RawValue>>::deserialize(deserializer)?
        .map(validate_raw_object)
        .transpose()
}

fn deserialize_raw_object<'de, D>(deserializer: D) -> Result<Arc<RawValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    validate_raw_object(Arc::<RawValue>::deserialize(deserializer)?)
}

fn validate_raw_object<E>(value: Arc<RawValue>) -> Result<Arc<RawValue>, E>
where
    E: serde::de::Error,
{
    if pi_core::json::raw_value_kind(&value) != pi_core::json::JsonKind::Object {
        return Err(E::custom("expected a JSON object"));
    }
    Ok(value)
}

fn optional_raw_eq(left: &Option<Arc<RawValue>>, right: &Option<Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.get() == right.get(),
        (None, None) => true,
        _ => false,
    }
}

impl LaneRecordEntry {
    pub fn record_type(&self) -> LaneRecordType {
        match self {
            Self::OperationStarted { .. } => LaneRecordType::OperationStarted,
            Self::AbortRequested { .. } => LaneRecordType::AbortRequested,
            Self::OperationFinished { .. } => LaneRecordType::OperationFinished,
            Self::StepAttempt { .. } => LaneRecordType::StepAttempt,
            Self::ToolStarted { .. } => LaneRecordType::ToolStarted,
            Self::QueueEnqueued { .. } => LaneRecordType::QueueEnqueued,
            Self::QueueCancelled { .. } => LaneRecordType::QueueCancelled,
            Self::WriteDeferred { .. } => LaneRecordType::WriteDeferred,
            Self::Usage(_) => LaneRecordType::Usage,
        }
    }

    pub fn run_id(&self) -> Option<&str> {
        match self {
            Self::OperationStarted { .. } => None,
            Self::AbortRequested { run_id }
            | Self::OperationFinished { run_id, .. }
            | Self::StepAttempt { run_id, .. }
            | Self::ToolStarted { run_id, .. }
            | Self::WriteDeferred { run_id, .. } => Some(run_id),
            Self::QueueEnqueued { run_id, .. } | Self::QueueCancelled { run_id, .. } => {
                run_id.as_deref()
            }
            Self::Usage(record) => match &record.attribution {
                UsageAttribution::Assistant { run_id, .. }
                | UsageAttribution::Compaction { run_id, .. }
                | UsageAttribution::BranchSummary { run_id, .. }
                | UsageAttribution::DeferredFetch { run_id, .. }
                | UsageAttribution::Tool { run_id, .. }
                | UsageAttribution::Hook { run_id, .. } => Some(run_id),
                UsageAttribution::Adjustment { run_id, .. } => run_id.as_deref(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneRecordType {
    OperationStarted,
    AbortRequested,
    OperationFinished,
    StepAttempt,
    ToolStarted,
    QueueEnqueued,
    QueueCancelled,
    WriteDeferred,
    Usage,
}

pub type SharedLaneRecordEntry = Arc<LaneRecordEntry>;
pub type SharedLaneRecord = Arc<LaneRecord>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewLaneRecord {
    pub id: String,
    pub lane: String,
    #[serde(flatten)]
    pub record: SharedLaneRecordEntry,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneRecord {
    pub id: String,
    pub seq: u64,
    pub lane: String,
    #[serde(rename = "timestamp", with = "iso_timestamp_ms")]
    pub timestamp_ms: i64,
    #[serde(flatten)]
    pub record: SharedLaneRecordEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanePointer {
    pub lane: String,
    pub leaf_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "fact",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionFact {
    Name {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Label {
        target_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionMutation {
    Entry {
        #[serde(skip_serializing_if = "Option::is_none")]
        lane: Option<String>,
        #[serde(flatten)]
        record: SharedSessionRecord,
    },
    Record {
        #[serde(flatten)]
        record: SharedLaneRecord,
    },
    Lane {
        seq: u64,
        lane: String,
        leaf_id: Option<String>,
    },
    Fact {
        seq: u64,
        #[serde(flatten)]
        fact: SessionFact,
    },
}

impl<'de> Deserialize<'de> for SessionMutation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        crate::decode_mutation_raw(raw).map_err(serde::de::Error::custom)
    }
}

impl SessionMutation {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Entry { record, .. } => record.seq,
            Self::Record { record } => record.seq,
            Self::Lane { seq, .. } | Self::Fact { seq, .. } => *seq,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LogItem {
    Entry {
        seq: u64,
        entry: SharedSessionRecord,
    },
    Record {
        seq: u64,
        record: SharedLaneRecord,
    },
    Lane {
        seq: u64,
        lane: String,
        leaf_id: Option<String>,
    },
    Fact {
        seq: u64,
        #[serde(flatten)]
        fact: SessionFact,
    },
}

impl LogItem {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Entry { seq, .. }
            | Self::Record { seq, .. }
            | Self::Lane { seq, .. }
            | Self::Fact { seq, .. } => *seq,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EntryOrder {
    OldestFirst,
    #[default]
    NewestFirst,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryQuery {
    pub entry_type: Option<SessionEntryType>,
    pub custom_type: Option<String>,
    pub order: EntryOrder,
    pub limit: Option<usize>,
    pub after_seq: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchQuery {
    pub start: Option<String>,
    pub stop_at_type: Option<SessionEntryType>,
    pub stop_at_id: Option<String>,
    pub entries: EntryQuery,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordQuery {
    pub lane: Option<String>,
    pub record_type: Option<LaneRecordType>,
    pub run_id: Option<String>,
    pub operation_kind: Option<OperationKind>,
    pub after_seq: Option<u64>,
    pub order: EntryOrder,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionStats {
    pub message_count: u64,
    pub cached_tokens: i64,
    pub uncached_tokens: i64,
    pub total_tokens: i64,
    pub cost_total: f64,
}

#[derive(Debug, Clone)]
pub struct SessionDocument {
    pub header: SessionHeader,
    pub entries: Vec<SharedSessionRecord>,
    pub records: Vec<SharedLaneRecord>,
    pub lanes: Vec<LanePointer>,
    pub log: Vec<LogItem>,
    pub name: Option<String>,
    pub labels: HashMap<String, String>,
    pub stats: SessionStats,
}

/// Read-only projection of the main branch using the built-in context rules.
///
/// Unlike a complete [`SessionDocument`], this view omits the operation log and
/// opaque extension state. `branch` retains entry identities and context-bearing
/// data, but ordinary custom entries have no `data`. Displayed custom messages
/// and native isolated-context seeds remain intact. Use the complete document
/// for extension projectors, recovery, export, or resuming a runtime.
#[derive(Debug)]
pub struct SessionTranscript {
    pub header: SessionHeader,
    pub name: Option<String>,
    pub branch: Vec<SharedSessionRecord>,
    pub context: super::SessionContext,
    /// Billed usage across all branches, including adjustment records.
    pub usage: Usage,
}

/// Backend-agnostic summary metadata for one session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub created_at: i64,
    pub modified_at: f64,
    pub source_format: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Arc<RawValue>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub wire_fields: BTreeMap<String, Arc<RawValue>>,
}

impl PartialEq for SessionSummary {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.created_at == other.created_at
            && self.modified_at == other.modified_at
            && self.source_format == other.source_format
            && self.storage_key == other.storage_key
            && self.session_file == other.session_file
            && self.parent_session_id == other.parent_session_id
            && optional_raw_eq(&self.metadata, &other.metadata)
            && self.wire_fields.len() == other.wire_fields.len()
            && self
                .wire_fields
                .iter()
                .zip(other.wire_fields.iter())
                .all(|((lk, lv), (rk, rv))| lk == rk && lv.get() == rv.get())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkOptions {
    Branch {
        entry_id: Option<String>,
        position: Option<ForkPosition>,
    },
    Tree,
}

impl Default for ForkOptions {
    fn default() -> Self {
        Self::Branch {
            entry_id: None,
            position: None,
        }
    }
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use pi_core::{Message, UserMessage};
    use serde_json::json;

    use super::*;

    #[test]
    fn serde_shapes_match_the_typescript_v4_codec() {
        let mut header = SessionHeader {
            kind: HeaderKind::Header,
            version: 4,
            id: "session".to_string(),
            created_at: 1_700_000_000_000,
            parent_session_id: Some("parent".to_string()),
            metadata: Some(crate::test_raw_json(json!({"owner": "agent"}))),
            extra: BTreeMap::new(),
        };
        header
            .set_wire_field_value("cwd", Some(&"/workspace/project"))
            .unwrap();
        let encoded = serde_json::to_value(&header).unwrap();
        assert_eq!(
            encoded,
            json!({
                "kind": "header",
                "version": 4,
                "id": "session",
                "createdAt": 1_700_000_000_000_i64,
                "cwd": "/workspace/project",
                "parentSessionId": "parent",
                "metadata": {"owner": "agent"}
            })
        );
        let round_tripped: SessionHeader = serde_json::from_value(encoded).unwrap();
        assert_eq!(round_tripped, header);

        // Pure domain-neutral headers omit `"cwd"` entirely.
        let minimal = SessionHeader::new("ephemeral");
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert!(minimal_json.get("cwd").is_none());

        let entry = SessionMutation::Entry {
            lane: Some("main".to_string()),
            record: Arc::new(SessionRecord {
                id: "entry-1".to_string(),
                seq: 1,
                parent_id: None,
                timestamp_ms: 1_700_000_000_123,
                entry: Arc::new(SessionEntry::Custom(CustomEntry {
                    custom_type: "note".to_string(),
                    data: Some(crate::test_raw_json(json!({"text": "hello"}))),
                })),
                raw: None,
            }),
        };
        assert_eq!(
            serde_json::to_value(entry).unwrap(),
            json!({
                "kind": "entry",
                "lane": "main",
                "type": "custom",
                "id": "entry-1",
                "seq": 1,
                "parentId": null,
                "timestamp": "2023-11-14T22:13:20.123Z",
                "customType": "note",
                "data": {"text": "hello"}
            })
        );

        let started = SessionMutation::Record {
            record: Arc::new(LaneRecord {
                id: "run-1".to_string(),
                seq: 2,
                lane: "main".to_string(),
                timestamp_ms: 1_700_000_000_124,
                record: Arc::new(LaneRecordEntry::OperationStarted {
                    source_leaf_id: None,
                    intent: OperationIntent::Run {
                        original_prompt: Vec::new(),
                        initial_messages: Vec::new(),
                        system_prompt_override: None,
                        resume_data: None,
                    },
                }),
            }),
        };
        assert_eq!(
            serde_json::to_value(started).unwrap(),
            json!({
                "kind": "record",
                "type": "operation_started",
                "id": "run-1",
                "seq": 2,
                "lane": "main",
                "timestamp": "2023-11-14T22:13:20.124Z",
                "sourceLeafId": null,
                "intent": {"kind": "run", "originalPrompt": [], "initialMessages": []}
            })
        );

        let legacy_numeric: SessionMutation = serde_json::from_str(
            &json!({
                "kind": "entry",
                "lane": "main",
                "type": "custom",
                "id": "legacy-entry",
                "seq": 4,
                "parentId": null,
                "timestamp": 1_700_000_000_125_i64,
                "customType": "legacy",
                "data": {"text": "hello"}
            })
            .to_string(),
        )
        .unwrap();
        let SessionMutation::Entry { record, .. } = legacy_numeric else {
            panic!("expected entry mutation");
        };
        assert_eq!(record.timestamp_ms, 1_700_000_000_125);

        assert_eq!(
            serde_json::to_value(SessionMutation::Fact {
                seq: 3,
                fact: SessionFact::Name { name: None },
            })
            .unwrap(),
            json!({"kind": "fact", "seq": 3, "fact": "name"})
        );
    }

    #[test]
    fn decodes_typescript_user_string_content_and_v4_message_entry() {
        fn decode(value: &serde_json::Value) -> AgentMessage {
            let encoded = serde_json::to_vec(value).unwrap();
            serde_json::from_slice(&encoded).unwrap()
        }

        let message = decode(&json!({
            "role": "user", "content": "hello", "timestamp": 9
        }));
        assert!(matches!(
            message.as_standard(),
            Some(Message::User(UserMessage { content, timestamp_ms: 9 })) if content.len() == 1
        ));

        let extension = json!({
            "role": "custom",
            "customType": "notice",
            "content": "plugin context",
            "display": true,
            "details": {"source": "plugin"},
            "timestamp": 11
        });
        let decoded = decode(&extension);
        assert_eq!(decoded.role(), "custom");
        assert_eq!(serde_json::to_value(decoded).unwrap(), extension);

        let future_standard = json!({
            "role": "user",
            "content": "keep the compact string form",
            "timestamp": 12,
            "futureField": {"preserved": true}
        });
        let decoded = decode(&future_standard);
        assert!(matches!(decoded.as_standard(), Some(Message::User(_))));
        assert_eq!(serde_json::to_value(decoded).unwrap(), future_standard);
    }

    #[test]
    fn timestamp_decoder_keeps_canonical_numeric_and_offset_compatibility() {
        for (timestamp, expected) in [
            (json!(123), 123),
            (json!("1970-01-01T00:00:00Z"), 0),
            (json!("1970-01-01T00:00:00.123Z"), 123),
            (json!("1970-01-01T01:00:00+01:00"), 0),
        ] {
            let mutation: SessionMutation = serde_json::from_str(
                &json!({
                    "kind": "entry",
                    "type": "custom",
                    "id": "timestamp-entry",
                    "seq": 1,
                    "parentId": null,
                    "timestamp": timestamp,
                    "customType": "timestamp-test"
                })
                .to_string(),
            )
            .unwrap();
            let SessionMutation::Entry { record, .. } = mutation else {
                panic!("expected entry mutation");
            };
            assert_eq!(record.timestamp_ms, expected);
        }
    }
}
