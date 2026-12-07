//! Pure in-memory Pi v4 JSONL codec (zero filesystem I/O).

use std::io::Write;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::state::SessionState;
use crate::{
    AgentMessage, HistoryError, LaneRecord, LaneRecordEntry, ProvisionedEntry,
    SESSION_SCHEMA_VERSION, SessionDocument, SessionEntry, SessionFact, SessionHeader,
    SessionMutation, SessionRecord, SessionTranscript, SharedSessionEntry,
};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const PARALLEL_REPLAY_MIN_BYTES: usize = 1_048_576;
const PARALLEL_REPLAY_MIN_MUTATIONS: usize = 2_048;
const PARALLEL_REPLAY_MAX_WORKERS: usize = 8;

/// Repair needed on a JSONL byte stream after decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonlTailRepair {
    None,
    AppendNewline,
    TruncateTo(usize),
}

/// Opaque replayed in-memory session state produced by [`decode_jsonl_bytes`].
pub struct DecodedSessionState {
    pub(crate) state: SessionState,
}

impl std::fmt::Debug for DecodedSessionState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DecodedSessionState")
            .field("sequence", &self.state.sequence())
            .finish()
    }
}

/// Complete decoded result of a Pi v4 JSONL byte stream.
#[derive(Debug)]
pub struct DecodedJsonl {
    pub header: SessionHeader,
    pub state: DecodedSessionState,
    pub tail_repair: JsonlTailRepair,
}

impl DecodedJsonl {
    /// Materializes a [`SessionDocument`] snapshot from the decoded stream.
    pub fn into_document(self) -> SessionDocument {
        self.state.state.document(self.header)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MutationKind {
    Entry,
    Record,
    Lane,
    Fact,
}

#[derive(Deserialize)]
struct MutationHead {
    kind: MutationKind,
}

#[derive(Deserialize)]
struct EntryHead {
    #[serde(rename = "type")]
    entry_type: crate::SessionEntryType,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntryMutationFields {
    seq: u64,
    #[serde(
        default,
        deserialize_with = "crate::types::strict_optional::deserialize"
    )]
    lane: Option<String>,
    id: String,
    #[serde(
        rename = "parentId",
        deserialize_with = "crate::types::required_nullable::deserialize"
    )]
    parent_id: Option<String>,
    #[serde(rename = "timestamp", with = "crate::types::iso_timestamp_ms")]
    timestamp_ms: i64,
}

#[derive(Deserialize)]
struct RecordHead {
    #[serde(rename = "type")]
    record_type: crate::LaneRecordType,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordMutationFields {
    id: String,
    seq: u64,
    lane: String,
    #[serde(rename = "timestamp", with = "crate::types::iso_timestamp_ms")]
    timestamp_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProvisionedEntryHead {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum UsageCause {
    Assistant,
    Compaction,
    BranchSummary,
    DeferredFetch,
    Tool,
    Hook,
    Adjustment,
}

#[derive(Deserialize)]
struct UsageHead {
    cause: UsageCause,
    usage: crate::SessionUsage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttemptUsageFields {
    run_id: String,
    entry_id: String,
    attempt: u32,
    stop_reason: crate::SessionStopReason,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolUsageFields {
    run_id: String,
    entry_id: String,
    tool_call_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookUsageFields {
    run_id: String,
    entry_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdjustmentUsageFields {
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    entry_id: Option<String>,
    #[serde(default)]
    details: Option<Arc<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperationStartedFields {
    source_leaf_id: Option<String>,
    intent: Arc<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunIntentFields {
    original_prompt: Vec<AgentMessage>,
    initial_messages: Vec<Arc<RawValue>>,
    #[serde(default)]
    system_prompt_override: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_raw_object")]
    resume_data: Option<Arc<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactionIntentFields {
    #[serde(default)]
    custom_instructions: Option<String>,
    result_entry_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NavigationIntentFields {
    target_id: Option<String>,
    summarize: bool,
    #[serde(default)]
    custom_instructions: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    summary_entry_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AbortRequestedFields {
    run_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperationFinishedFields {
    run_id: String,
    outcome: crate::OperationOutcome,
    #[serde(default)]
    error: Option<crate::OperationError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepAttemptFields {
    run_id: String,
    step: crate::StepKind,
    attempt: u32,
    result_entry_id: String,
    #[serde(default)]
    compaction_reason: Option<crate::CompactionReason>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolStartedFields {
    run_id: String,
    assistant_entry_id: String,
    tool_index: usize,
    tool_call_id: String,
    tool_name: String,
    #[serde(deserialize_with = "deserialize_raw_object")]
    effective_args: Arc<RawValue>,
    result_entry_id: String,
    replay: crate::ToolReplay,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueEnqueuedFields {
    queue: crate::QueueKind,
    #[serde(default)]
    run_id: Option<String>,
    target: Arc<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueCancelledFields {
    #[serde(default)]
    run_id: Option<String>,
    entry_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteDeferredFields {
    run_id: String,
    target: Arc<RawValue>,
}

fn deserialize_raw<T>(raw: &RawValue) -> Result<T, serde_json::Error>
where
    T: serde::de::DeserializeOwned,
{
    deserialize_shallow(raw.get().as_bytes())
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

fn decode_session_entry(raw: &RawValue) -> Result<SessionEntry, serde_json::Error> {
    let head: EntryHead = deserialize_raw(raw)?;
    match head.entry_type {
        crate::SessionEntryType::Message => deserialize_raw(raw).map(SessionEntry::Message),
        crate::SessionEntryType::CustomMessage => {
            deserialize_raw(raw).map(SessionEntry::CustomMessage)
        }
        crate::SessionEntryType::ModelChange => deserialize_raw(raw).map(SessionEntry::ModelChange),
        crate::SessionEntryType::ThinkingLevelChange => {
            deserialize_raw(raw).map(SessionEntry::ThinkingLevelChange)
        }
        crate::SessionEntryType::ActiveToolsChange => {
            deserialize_raw(raw).map(SessionEntry::ActiveToolsChange)
        }
        crate::SessionEntryType::Compaction => deserialize_raw(raw).map(SessionEntry::Compaction),
        crate::SessionEntryType::BranchSummary => {
            deserialize_raw(raw).map(SessionEntry::BranchSummary)
        }
        crate::SessionEntryType::Custom => deserialize_raw(raw).map(SessionEntry::Custom),
        crate::SessionEntryType::ContextEdit => deserialize_raw(raw).map(SessionEntry::ContextEdit),
    }
}

fn decode_provisioned_entry(raw: &RawValue) -> Result<ProvisionedEntry, serde_json::Error> {
    let head: ProvisionedEntryHead = deserialize_raw(raw)?;
    Ok(ProvisionedEntry {
        id: head.id,
        entry: Arc::new(decode_session_entry(raw)?),
    })
}

fn decode_operation_intent(raw: &RawValue) -> Result<crate::OperationIntent, serde_json::Error> {
    #[derive(Deserialize)]
    struct Head {
        kind: crate::OperationKind,
    }

    match deserialize_raw::<Head>(raw)?.kind {
        crate::OperationKind::Run => {
            let fields: RunIntentFields = deserialize_raw(raw)?;
            let initial_messages = fields
                .initial_messages
                .iter()
                .map(|message| decode_provisioned_entry(message))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(crate::OperationIntent::Run {
                original_prompt: fields.original_prompt,
                initial_messages,
                system_prompt_override: fields.system_prompt_override,
                resume_data: fields.resume_data,
            })
        }
        crate::OperationKind::Compaction => {
            let fields: CompactionIntentFields = deserialize_raw(raw)?;
            Ok(crate::OperationIntent::Compaction {
                custom_instructions: fields.custom_instructions,
                result_entry_id: fields.result_entry_id,
            })
        }
        crate::OperationKind::Navigation => {
            let fields: NavigationIntentFields = deserialize_raw(raw)?;
            Ok(crate::OperationIntent::Navigation {
                target_id: fields.target_id,
                summarize: fields.summarize,
                custom_instructions: fields.custom_instructions,
                label: fields.label,
                summary_entry_id: fields.summary_entry_id,
            })
        }
    }
}

fn decode_usage_record(raw: &RawValue) -> Result<crate::UsageRecord, serde_json::Error> {
    let head: UsageHead = deserialize_raw(raw)?;
    let attribution = match head.cause {
        UsageCause::Assistant => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::UsageAttribution::Assistant {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::Compaction => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::UsageAttribution::Compaction {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::BranchSummary => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::UsageAttribution::BranchSummary {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::DeferredFetch => {
            let fields: AttemptUsageFields = deserialize_raw(raw)?;
            crate::UsageAttribution::DeferredFetch {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                attempt: fields.attempt,
                stop_reason: fields.stop_reason,
            }
        }
        UsageCause::Tool => {
            let fields: ToolUsageFields = deserialize_raw(raw)?;
            crate::UsageAttribution::Tool {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                tool_call_id: fields.tool_call_id,
            }
        }
        UsageCause::Hook => {
            let fields: HookUsageFields = deserialize_raw(raw)?;
            crate::UsageAttribution::Hook {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
            }
        }
        UsageCause::Adjustment => {
            let fields: AdjustmentUsageFields = deserialize_raw(raw)?;
            crate::UsageAttribution::Adjustment {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
                details: fields.details,
            }
        }
    };
    Ok(crate::UsageRecord {
        usage: head.usage,
        attribution,
    })
}

fn decode_lane_record_entry(raw: &RawValue) -> Result<LaneRecordEntry, serde_json::Error> {
    let head: RecordHead = deserialize_raw(raw)?;
    match head.record_type {
        crate::LaneRecordType::OperationStarted => {
            let fields: OperationStartedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::OperationStarted {
                source_leaf_id: fields.source_leaf_id,
                intent: decode_operation_intent(&fields.intent)?,
            })
        }
        crate::LaneRecordType::AbortRequested => {
            let fields: AbortRequestedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::AbortRequested {
                run_id: fields.run_id,
            })
        }
        crate::LaneRecordType::OperationFinished => {
            let fields: OperationFinishedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::OperationFinished {
                run_id: fields.run_id,
                outcome: fields.outcome,
                error: fields.error,
            })
        }
        crate::LaneRecordType::StepAttempt => {
            let fields: StepAttemptFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::StepAttempt {
                run_id: fields.run_id,
                step: fields.step,
                attempt: fields.attempt,
                result_entry_id: fields.result_entry_id,
                compaction_reason: fields.compaction_reason,
            })
        }
        crate::LaneRecordType::ToolStarted => {
            let fields: ToolStartedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::ToolStarted {
                run_id: fields.run_id,
                assistant_entry_id: fields.assistant_entry_id,
                tool_index: fields.tool_index,
                tool_call_id: fields.tool_call_id,
                tool_name: fields.tool_name,
                effective_args: fields.effective_args,
                result_entry_id: fields.result_entry_id,
                replay: fields.replay,
            })
        }
        crate::LaneRecordType::QueueEnqueued => {
            let fields: QueueEnqueuedFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::QueueEnqueued {
                queue: fields.queue,
                run_id: fields.run_id,
                target: decode_provisioned_entry(&fields.target)?,
            })
        }
        crate::LaneRecordType::QueueCancelled => {
            let fields: QueueCancelledFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::QueueCancelled {
                run_id: fields.run_id,
                entry_id: fields.entry_id,
            })
        }
        crate::LaneRecordType::WriteDeferred => {
            let fields: WriteDeferredFields = deserialize_raw(raw)?;
            Ok(LaneRecordEntry::WriteDeferred {
                run_id: fields.run_id,
                target: decode_provisioned_entry(&fields.target)?,
            })
        }
        crate::LaneRecordType::Usage => decode_usage_record(raw).map(LaneRecordEntry::Usage),
    }
}

pub fn decode_session_record(raw: Arc<RawValue>) -> Result<SessionRecord, serde_json::Error> {
    let fields: EntryMutationFields = deserialize_raw(&raw)?;
    let entry = decode_session_entry(&raw)?;
    Ok(SessionRecord {
        id: fields.id,
        seq: fields.seq,
        parent_id: fields.parent_id,
        timestamp_ms: fields.timestamp_ms,
        entry: Arc::new(entry),
        raw: Some(raw),
    })
}

enum MutationDecodeError {
    Json(serde_json::Error),
}

impl MutationDecodeError {
    fn is_torn_json(&self) -> bool {
        matches!(self, Self::Json(error) if error.is_syntax() || error.is_eof())
    }

    fn message(self) -> String {
        match self {
            Self::Json(error) => error.to_string(),
        }
    }
}

pub fn decode_mutation_raw(raw: Arc<RawValue>) -> Result<SessionMutation, serde_json::Error> {
    let head: MutationHead = deserialize_raw(&raw)?;
    match head.kind {
        MutationKind::Entry => {
            let fields: EntryMutationFields = deserialize_raw(&raw)?;
            let lane = fields.lane;
            Ok(SessionMutation::Entry {
                lane,
                record: Arc::new(decode_session_record(raw)?),
            })
        }
        MutationKind::Record => {
            let fields: RecordMutationFields = deserialize_raw(&raw)?;
            let record = decode_lane_record_entry(&raw)?;
            Ok(SessionMutation::Record {
                record: Arc::new(LaneRecord {
                    id: fields.id,
                    seq: fields.seq,
                    lane: fields.lane,
                    timestamp_ms: fields.timestamp_ms,
                    record: Arc::new(record),
                }),
            })
        }
        MutationKind::Lane => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct LaneFields {
                seq: u64,
                lane: String,
                #[serde(deserialize_with = "crate::types::required_nullable::deserialize")]
                leaf_id: Option<String>,
            }
            let fields: LaneFields = deserialize_raw(&raw)?;
            Ok(SessionMutation::Lane {
                seq: fields.seq,
                lane: fields.lane,
                leaf_id: fields.leaf_id,
            })
        }
        MutationKind::Fact => {
            #[derive(Deserialize)]
            struct FactFields {
                seq: u64,
                #[serde(flatten)]
                fact: crate::SessionFact,
            }
            let fields: FactFields = deserialize_raw(&raw)?;
            Ok(SessionMutation::Fact {
                seq: fields.seq,
                fact: fields.fact,
            })
        }
    }
}

fn decode_mutation(
    line: &[u8],
    _source: &Arc<[u8]>,
) -> Result<SessionMutation, MutationDecodeError> {
    let raw: Arc<RawValue> = deserialize_shallow(line).map_err(MutationDecodeError::Json)?;
    decode_mutation_raw(raw).map_err(MutationDecodeError::Json)
}

fn deserialize_shallow<'de, T>(line: &'de [u8]) -> Result<T, serde_json::Error>
where
    T: Deserialize<'de>,
{
    let mut deserializer = serde_json::Deserializer::from_slice(line);
    deserializer.disable_recursion_limit();
    let value = T::deserialize(serde_stacker::Deserializer::new(&mut deserializer))?;
    deserializer.end()?;
    Ok(value)
}

#[derive(Clone, Copy)]
enum ReadMode {
    Complete,
    Transcript,
}

impl ReadMode {
    fn decode(
        self,
        line: &[u8],
        source: &Arc<[u8]>,
    ) -> Result<SessionMutation, MutationDecodeError> {
        if matches!(self, Self::Transcript)
            && let Ok(custom) = crate::transcript::decode_custom_mutation(line)
        {
            return Ok(custom);
        }
        decode_mutation(line, source)
    }
}

fn decode_mutations_parallel(
    lines: &[&[u8]],
    source: &Arc<[u8]>,
    mode: ReadMode,
) -> Vec<Result<SessionMutation, MutationDecodeError>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(PARALLEL_REPLAY_MAX_WORKERS)
        .min(lines.len());
    if workers <= 1 {
        return lines.iter().map(|line| mode.decode(line, source)).collect();
    }

    let chunk_size = lines.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles = lines
            .chunks(chunk_size)
            .map(|chunk| {
                let source = Arc::clone(source);
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|line| mode.decode(line, &source))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        let mut decoded = Vec::with_capacity(lines.len());
        for handle in handles {
            match handle.join() {
                Ok(mut chunk) => decoded.append(&mut chunk),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        decoded
    })
}

fn replay_capacities(lines: &[&[u8]]) -> (usize, usize) {
    let mut entries = 0usize;
    let mut records = 0usize;
    let mut unclassified = 0usize;
    for line in lines {
        if line.starts_with(br#"{"kind":"entry","#) {
            entries += 1;
        } else if line.starts_with(br#"{"kind":"record","#) {
            records += 1;
        } else if !line.starts_with(br#"{"kind":"lane","#)
            && !line.starts_with(br#"{"kind":"fact","#)
        {
            unclassified += 1;
        }
    }
    (
        entries + unclassified.div_ceil(2),
        records + unclassified / 2,
    )
}

/// Decodes a complete Pi v4 JSONL byte stream in memory (with parallel replay
/// on large logs and torn-tail detection).
pub fn decode_jsonl_bytes(bytes: Arc<[u8]>) -> Result<DecodedJsonl, HistoryError> {
    let (header, state, tail_repair) = load_bytes(bytes, ReadMode::Complete)?;
    Ok(DecodedJsonl {
        header,
        state: DecodedSessionState { state },
        tail_repair,
    })
}

/// Decodes a Pi v4 JSONL byte stream directly into a display-oriented
/// [`SessionTranscript`], skipping opaque custom payloads.
pub fn decode_jsonl_transcript_bytes(bytes: Arc<[u8]>) -> Result<SessionTranscript, HistoryError> {
    let (header, state, _repair) = load_bytes(bytes, ReadMode::Transcript)?;
    state.into_transcript(header)
}

fn load_bytes(
    bytes: Arc<[u8]>,
    mode: ReadMode,
) -> Result<(SessionHeader, SessionState, JsonlTailRepair), HistoryError> {
    if bytes.is_empty() {
        return Err(HistoryError::MissingHeader);
    }
    let mut lines = bytes.split(|byte| *byte == b'\n').collect::<Vec<_>>();
    let terminated = bytes.ends_with(b"\n");
    if terminated {
        lines.pop();
    }
    let Some(header_line) = lines.first() else {
        return Err(HistoryError::MissingHeader);
    };
    let header = decode_header_line(header_line, 1)?;

    let mutation_count = lines.len().saturating_sub(1);
    let (entry_capacity, record_capacity) = replay_capacities(&lines[1..]);
    let mut state =
        SessionState::with_replay_capacities(mutation_count, entry_capacity, record_capacity);
    let mut offset = header_line.len() + usize::from(lines.len() > 1 || terminated);
    let mut decoded = (lines.len().saturating_sub(1) >= PARALLEL_REPLAY_MIN_MUTATIONS
        && bytes.len() >= PARALLEL_REPLAY_MIN_BYTES)
        .then(|| decode_mutations_parallel(&lines[1..], &bytes, mode).into_iter());
    for (index, line) in lines.iter().enumerate().skip(1) {
        let line_number = index + 1;
        let is_last = index == lines.len() - 1;
        let result = decoded.as_mut().map_or_else(
            || mode.decode(line, &bytes),
            |decoded| {
                decoded
                    .next()
                    .expect("parallel replay decoder preserves line count")
            },
        );
        let mutation = match result {
            Ok(mutation) => mutation,
            Err(error) if is_last && error.is_torn_json() => {
                return Ok((header, state, JsonlTailRepair::TruncateTo(offset)));
            }
            Err(error) => {
                return Err(HistoryError::InvalidJson {
                    line: line_number,
                    message: error.message(),
                });
            }
        };
        validate_ambiguous_optional_fields(line, &mutation, line_number)?;
        validate_mutation_shape(&mutation, line_number)?;
        state
            .apply_mutation(mutation)
            .map_err(|error| HistoryError::InvalidJson {
                line: line_number,
                message: error.to_string(),
            })?;
        offset = offset.saturating_add(line.len() + usize::from(!is_last || terminated));
    }
    let repair = if terminated {
        JsonlTailRepair::None
    } else {
        JsonlTailRepair::AppendNewline
    };
    Ok((header, state, repair))
}

fn validate_ambiguous_optional_fields(
    line_bytes: &[u8],
    mutation: &SessionMutation,
    line: usize,
) -> Result<(), HistoryError> {
    let field = match mutation {
        SessionMutation::Entry { lane: None, .. } => Some("lane"),
        SessionMutation::Fact {
            fact: SessionFact::Name { name: None },
            ..
        } => Some("name"),
        SessionMutation::Fact {
            fact: SessionFact::Label { label: None, .. },
            ..
        } => Some("label"),
        _ => None,
    };
    let Some(field) = field else {
        return Ok(());
    };
    #[derive(Deserialize)]
    struct LaneField {
        #[serde(
            default,
            deserialize_with = "crate::types::strict_optional::deserialize"
        )]
        lane: Option<String>,
    }
    #[derive(Deserialize)]
    struct NameField {
        #[serde(
            default,
            deserialize_with = "crate::types::strict_optional::deserialize"
        )]
        name: Option<String>,
    }
    #[derive(Deserialize)]
    struct LabelField {
        #[serde(
            default,
            deserialize_with = "crate::types::strict_optional::deserialize"
        )]
        label: Option<String>,
    }

    let result = match field {
        "lane" => deserialize_shallow::<LaneField>(line_bytes).map(|field| field.lane),
        "name" => deserialize_shallow::<NameField>(line_bytes).map(|field| field.name),
        "label" => deserialize_shallow::<LabelField>(line_bytes).map(|field| field.label),
        _ => unreachable!("optional field match is exhaustive"),
    };
    let _ = result.map_err(|error| HistoryError::InvalidJson {
        line,
        message: error.to_string(),
    })?;
    Ok(())
}

pub fn validate_header(header: &SessionHeader) -> Result<(), HistoryError> {
    header.initial_active_tools()?;
    if header.version != SESSION_SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(header.version));
    }
    if header.created_at < 0
        || u64::try_from(header.created_at).is_ok_and(|value| value > MAX_SAFE_INTEGER)
    {
        return Err(HistoryError::InvalidPayload(
            "header createdAt must be a non-negative safe integer".to_string(),
        ));
    }
    Ok(())
}

pub fn decode_header_line(line_bytes: &[u8], line: usize) -> Result<SessionHeader, HistoryError> {
    let raw: Arc<RawValue> =
        deserialize_shallow(line_bytes).map_err(|error| HistoryError::InvalidJson {
            line,
            message: error.to_string(),
        })?;
    if pi_core::json::raw_value_kind(&raw) != pi_core::json::JsonKind::Object {
        return Err(HistoryError::MissingHeader);
    }
    let header: SessionHeader =
        deserialize_raw(&raw).map_err(|error| HistoryError::InvalidJson {
            line,
            message: error.to_string(),
        })?;
    validate_header(&header)?;
    Ok(header)
}

pub(crate) fn validate_mutation_shape(
    mutation: &SessionMutation,
    line: usize,
) -> Result<(), HistoryError> {
    if mutation.seq() == 0 || mutation.seq() > MAX_SAFE_INTEGER {
        return Err(HistoryError::InvalidJson {
            line,
            message: "session mutation has invalid seq".to_string(),
        });
    }
    let timestamp = match mutation {
        SessionMutation::Entry { record, .. } => Some(record.timestamp_ms),
        SessionMutation::Record { record } => Some(record.timestamp_ms),
        SessionMutation::Lane { .. } | SessionMutation::Fact { .. } => None,
    };
    if timestamp.is_some_and(|timestamp| {
        timestamp < 0 || u64::try_from(timestamp).is_ok_and(|value| value > MAX_SAFE_INTEGER)
    }) {
        return Err(HistoryError::InvalidJson {
            line,
            message: "session mutation has invalid timestamp".to_string(),
        });
    }
    Ok(())
}

/// Encodes a [`SessionHeader`] as a single `\n`-terminated Pi v4 JSONL line.
pub fn encode_header_line(header: &SessionHeader) -> Result<Vec<u8>, HistoryError> {
    encode_json_line(header, 1)
}

/// Encodes a [`SessionMutation`] as a single `\n`-terminated Pi v4 JSONL line.
pub fn encode_mutation_line(
    mutation: &SessionMutation,
    line: usize,
) -> Result<Vec<u8>, HistoryError> {
    encode_json_line(mutation, line)
}

/// Encodes a batch of [`SessionMutation`]s as `\n`-terminated Pi v4 JSONL bytes.
pub fn encode_mutations_jsonl(mutations: &[SessionMutation]) -> Result<Vec<u8>, HistoryError> {
    let mut encoded = Vec::new();
    for (index, mutation) in mutations.iter().enumerate() {
        encoded.extend_from_slice(&encode_mutation_line(mutation, index + 2)?);
    }
    Ok(encoded)
}

/// Encodes a complete [`SessionDocument`] (header + mutations) as Pi v4 JSONL UTF-8 text.
pub fn encode_session_jsonl(
    header: &SessionHeader,
    mutations: &[SessionMutation],
) -> Result<String, HistoryError> {
    let mut bytes = encode_header_line(header)?;
    bytes.extend_from_slice(&encode_mutations_jsonl(mutations)?);
    String::from_utf8(bytes)
        .map_err(|error| HistoryError::Storage(format!("encoded JSONL was not UTF-8: {error}")))
}

fn encode_json_line<T: Serialize>(value: &T, line: usize) -> Result<Vec<u8>, HistoryError> {
    let mut encoded = serde_json::to_vec(value).map_err(|error| HistoryError::InvalidJson {
        line,
        message: error.to_string(),
    })?;
    encoded.push(b'\n');
    Ok(encoded)
}

pub fn write_json_line<T: Serialize>(
    writer: &mut impl Write,
    value: &T,
    line: usize,
) -> Result<(), HistoryError> {
    serde_json::to_writer(&mut *writer, value).map_err(|error| HistoryError::InvalidJson {
        line,
        message: error.to_string(),
    })?;
    writer.write_all(b"\n")?;
    Ok(())
}

pub fn normalize_entry_for_commit(
    entry: &SharedSessionEntry,
    timestamp_ms: i64,
) -> Result<SharedSessionEntry, HistoryError> {
    let SessionEntry::Compaction(compaction) = entry.as_ref() else {
        return Ok(Arc::clone(entry));
    };
    let Some(system) = &compaction.system_message else {
        return Ok(Arc::clone(entry));
    };
    if system.timestamp_ms() == Some(timestamp_ms) {
        return Ok(Arc::clone(entry));
    }

    let mut normalized = entry.as_ref().clone();
    let SessionEntry::Compaction(compaction) = &mut normalized else {
        unreachable!("bounded copy preserves the session entry variant");
    };
    let system = compaction
        .system_message
        .as_ref()
        .expect("checked compaction system message");
    compaction.system_message = Some(
        system
            .with_timestamp(timestamp_ms)
            .map_err(HistoryError::from)?,
    );
    Ok(Arc::new(normalized))
}
