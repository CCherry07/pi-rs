use std::fmt::{Display, Formatter};
use std::io::BufRead;
use std::path::PathBuf;
use std::time::Duration;

use pi_core::json::{
    JsonBudget, JsonBuffer, JsonDocument, JsonError, JsonErrorKind, JsonKind, JsonLine, JsonPolicy,
    read_json_line,
};
use serde::Deserialize;

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

pub(super) static SESSION_HEADER_POLICY: JsonPolicy = JsonPolicy::new(
    "session-header",
    1024 * 1024,
    1024 * 1024,
    Duration::from_secs(2),
);
pub(super) static SESSION_RECORD_POLICY: JsonPolicy = JsonPolicy::new(
    "session-record",
    128 * 1024 * 1024,
    128 * 1024 * 1024,
    Duration::from_secs(30),
);
pub(super) static SESSION_STREAM_POLICY: JsonPolicy = JsonPolicy::new(
    "session-stream",
    4 * 1024 * 1024 * 1024,
    4 * 1024 * 1024 * 1024,
    Duration::from_secs(5 * 60),
);

#[derive(Clone, Copy, Debug)]
pub(super) struct SessionCodecPolicies {
    pub(super) header: &'static JsonPolicy,
    pub(super) record: &'static JsonPolicy,
    pub(super) stream: &'static JsonPolicy,
}

impl Default for SessionCodecPolicies {
    fn default() -> Self {
        Self {
            header: &SESSION_HEADER_POLICY,
            record: &SESSION_RECORD_POLICY,
            stream: &SESSION_STREAM_POLICY,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LineFraming {
    Lf,
    CrLf,
    Unterminated,
}

impl LineFraming {
    pub(super) fn byte_len(self) -> u64 {
        match self {
            Self::Lf => 1,
            Self::CrLf => 1,
            Self::Unterminated => 0,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct SessionHeaderHead {
    pub(super) version: u64,
    pub(super) id: String,
    pub(super) created_at: i64,
    pub(super) cwd: PathBuf,
    pub(super) parent_session_id: Option<String>,
    pub(super) metadata: Option<JsonDocument>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionMutationKind {
    Entry,
    Record,
    Lane,
    Fact,
}

impl SessionMutationKind {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Entry => "entry",
            Self::Record => "record",
            Self::Lane => "lane",
            Self::Fact => "fact",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct SessionMutationHead {
    pub(super) kind: SessionMutationKind,
    pub(super) seq: u64,
    pub(super) lane: Option<String>,
    pub(super) id: Option<String>,
    pub(super) parent_id: Option<String>,
    pub(super) leaf_id: Option<String>,
    pub(super) entry_type: Option<String>,
    pub(super) timestamp_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub(super) enum SessionLineHead {
    Header(SessionHeaderHead),
    Mutation(SessionMutationHead),
}

impl SessionLineHead {
    pub(super) fn as_header(&self) -> Option<&SessionHeaderHead> {
        match self {
            Self::Header(header) => Some(header),
            Self::Mutation(_) => None,
        }
    }

    pub(super) fn as_mutation(&self) -> Option<&SessionMutationHead> {
        match self {
            Self::Mutation(mutation) => Some(mutation),
            Self::Header(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct DecodedSessionLine {
    pub(super) document: JsonDocument,
    pub(super) framing: LineFraming,
    pub(super) head: SessionLineHead,
}

#[derive(Clone, Debug)]
pub(super) struct DecodedSessionStream {
    pub(super) header: DecodedSessionLine,
    pub(super) records: Vec<DecodedSessionLine>,
    pub(super) policies: SessionCodecPolicies,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SessionCodecErrorKind {
    Json(JsonErrorKind),
    Shape(&'static str),
    Semantic(&'static str),
    StreamLimit { policy: &'static str, limit: u64 },
    Io(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionCodecError {
    pub(super) kind: SessionCodecErrorKind,
    pub(super) line: usize,
    header: bool,
    final_line: bool,
}

impl SessionCodecError {
    pub(super) fn is_repairable_torn_tail(&self) -> bool {
        !self.header && self.final_line && legacy_serde_is_syntax_or_eof(&self.kind)
    }

    fn input_limit(policy: &'static JsonPolicy, line: usize, header: bool) -> Self {
        Self {
            kind: SessionCodecErrorKind::Json(JsonErrorKind::InputLimitExceeded {
                policy: policy.name,
                limit: policy.max_input_bytes,
            }),
            line,
            header,
            final_line: false,
        }
    }

    pub(super) fn io(error: std::io::Error) -> Self {
        Self {
            kind: SessionCodecErrorKind::Io(error.to_string()),
            line: 0,
            header: false,
            final_line: false,
        }
    }

    pub(super) fn stream_input_limit(policy: &'static JsonPolicy, line: usize) -> Self {
        Self {
            kind: SessionCodecErrorKind::StreamLimit {
                policy: policy.name,
                limit: policy.max_input_bytes,
            },
            line,
            header: false,
            final_line: false,
        }
    }

    pub(super) fn resource(kind: JsonErrorKind, line: usize) -> Self {
        Self {
            kind: SessionCodecErrorKind::Json(kind),
            line,
            header: false,
            final_line: false,
        }
    }

    fn json(error: JsonError, line: usize, header: bool, final_line: bool) -> Self {
        Self {
            kind: SessionCodecErrorKind::Json(error.kind),
            line,
            header,
            final_line,
        }
    }

    fn head(kind: SessionCodecErrorKind, line: usize, header: bool, final_line: bool) -> Self {
        Self {
            kind,
            line,
            header,
            final_line,
        }
    }
}

// This is the raw-parser equivalent of the existing production predicate:
// `serde_json::Error::is_syntax() || serde_json::Error::is_eof()`.
fn legacy_serde_is_syntax_or_eof(kind: &SessionCodecErrorKind) -> bool {
    matches!(
        kind,
        SessionCodecErrorKind::Json(JsonErrorKind::Syntax(_))
            | SessionCodecErrorKind::Json(JsonErrorKind::InvalidUtf8)
    )
}

impl Display for SessionCodecError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "session codec error at line {}: {:?}",
            self.line, self.kind
        )
    }
}

impl std::error::Error for SessionCodecError {}

#[derive(Clone, Copy, Debug)]
pub(super) struct SessionLineCodec {
    policies: SessionCodecPolicies,
}

impl SessionLineCodec {
    pub(super) const fn new(policies: SessionCodecPolicies) -> Self {
        Self { policies }
    }

    pub(super) fn policies(self) -> SessionCodecPolicies {
        self.policies
    }

    pub(super) fn decode_header_line(
        self,
        bytes: Vec<u8>,
    ) -> Result<DecodedSessionLine, SessionCodecError> {
        self.check_line_length(bytes.len(), self.policies.header, 1, true)?;
        self.decode_owned_line(bytes, LineFraming::Unterminated, 1, true, true)
    }

    pub(super) fn decode_header_slice(
        self,
        bytes: &[u8],
    ) -> Result<DecodedSessionLine, SessionCodecError> {
        self.check_line_length(bytes.len(), self.policies.header, 1, true)?;
        self.decode_owned_line(bytes.to_vec(), LineFraming::Unterminated, 1, true, true)
    }

    pub(super) fn decode_record_line(
        self,
        bytes: Vec<u8>,
    ) -> Result<DecodedSessionLine, SessionCodecError> {
        self.check_line_length(bytes.len(), self.policies.record, 2, false)?;
        self.decode_owned_line(bytes, LineFraming::Unterminated, 2, false, false)
    }

    pub(super) fn decode_record_slice(
        self,
        bytes: &[u8],
    ) -> Result<DecodedSessionLine, SessionCodecError> {
        self.decode_record_slice_at(bytes, 2, false)
    }

    pub(super) fn decode_record_slice_at(
        self,
        bytes: &[u8],
        line_number: usize,
        final_line: bool,
    ) -> Result<DecodedSessionLine, SessionCodecError> {
        self.check_line_length(bytes.len(), self.policies.record, line_number, false)?;
        self.decode_owned_line(
            bytes.to_vec(),
            LineFraming::Unterminated,
            line_number,
            false,
            final_line,
        )
    }

    pub(super) fn decode_stream<R: BufRead>(
        self,
        mut reader: R,
    ) -> Result<DecodedSessionStream, SessionCodecError> {
        let mut offset = 0_u64;
        let mut line_number = 1_usize;
        let mut stream_budget = JsonBudget::start(self.policies.stream, None)
            .map_err(|error| SessionCodecError::json(error, 1, true, false))?;

        let header_line = self.read_line(
            &mut reader,
            offset,
            line_number,
            true,
            stream_budget.deadline(),
        )?;
        let Some(header_line) = header_line else {
            return Err(SessionCodecError::head(
                SessionCodecErrorKind::Shape("missing session header"),
                1,
                true,
                true,
            ));
        };
        offset = header_line.source_range.end;
        self.check_stream_limit(offset, line_number)?;
        let header_final = reader.fill_buf().map_err(SessionCodecError::io)?.is_empty();
        let header = self.decode_json_line(
            header_line,
            line_number,
            true,
            header_final,
            &mut stream_budget,
        )?;

        let mut records = Vec::new();
        loop {
            line_number += 1;
            let line = self.read_line(
                &mut reader,
                offset,
                line_number,
                false,
                stream_budget.deadline(),
            )?;
            let Some(line) = line else {
                break;
            };
            offset = line.source_range.end;
            self.check_stream_limit(offset, line_number)?;
            let final_line = reader.fill_buf().map_err(SessionCodecError::io)?.is_empty();
            let record =
                self.decode_json_line(line, line_number, false, final_line, &mut stream_budget)?;
            records.push(record);
        }
        Ok(DecodedSessionStream {
            header,
            records,
            policies: self.policies,
        })
    }

    pub(super) fn decode_stream_into<R: BufRead>(
        self,
        reader: R,
        destination: &mut Vec<DecodedSessionLine>,
    ) -> Result<(), SessionCodecError> {
        let decoded = self.decode_stream(reader)?;
        destination.extend(decoded.records);
        Ok(())
    }

    fn check_line_length(
        self,
        length: usize,
        policy: &'static JsonPolicy,
        line: usize,
        header: bool,
    ) -> Result<(), SessionCodecError> {
        let length =
            u64::try_from(length).expect("session line length must fit u64 on supported targets");
        if length > policy.max_input_bytes {
            Err(SessionCodecError::input_limit(policy, line, header))
        } else {
            Ok(())
        }
    }

    fn check_stream_limit(self, consumed: u64, line: usize) -> Result<(), SessionCodecError> {
        if consumed > self.policies.stream.max_input_bytes {
            Err(SessionCodecError::stream_input_limit(
                self.policies.stream,
                line,
            ))
        } else {
            Ok(())
        }
    }

    fn read_line<R: BufRead>(
        self,
        reader: &mut R,
        offset: u64,
        line: usize,
        header: bool,
        stream_deadline: std::time::Instant,
    ) -> Result<Option<JsonLine>, SessionCodecError> {
        let policy = if header {
            self.policies.header
        } else {
            self.policies.record
        };
        let mut budget = JsonBudget::start(policy, Some(stream_deadline))
            .map_err(|error| SessionCodecError::json(error, line, header, false))?;
        read_json_line(reader, offset, &mut budget)
            .map_err(|error| SessionCodecError::json(error, line, header, false))
    }

    fn decode_json_line(
        self,
        line: JsonLine,
        line_number: usize,
        header: bool,
        final_line: bool,
        stream_budget: &mut JsonBudget,
    ) -> Result<DecodedSessionLine, SessionCodecError> {
        let framing = if line.terminated_by_newline && line.bytes.last() == Some(&b'\r') {
            LineFraming::CrLf
        } else if line.terminated_by_newline {
            LineFraming::Lf
        } else {
            LineFraming::Unterminated
        };
        let policy = if header {
            self.policies.header
        } else {
            self.policies.record
        };
        let mut line_budget = JsonBudget::start(policy, Some(stream_budget.deadline()))
            .map_err(|error| SessionCodecError::json(error, line_number, header, final_line))?;
        let source_length = line.bytes.len();
        let source = JsonBuffer::from_vec(line.bytes);
        let document =
            JsonDocument::parse_shared_range(source.clone(), 0..source_length, &mut line_budget)
                .map_err(|error| SessionCodecError::json(error, line_number, header, final_line))?;
        JsonDocument::parse_shared_range(source, 0..source_length, stream_budget)
            .map_err(|error| SessionCodecError::json(error, line_number, header, final_line))?;
        let head = if header {
            decode_header_head(&document, &mut line_budget, policy)
                .map(SessionLineHead::Header)
                .map_err(|kind| SessionCodecError::head(kind, line_number, true, final_line))?
        } else {
            decode_mutation_head(&document, &mut line_budget, policy)
                .map(SessionLineHead::Mutation)
                .map_err(|kind| SessionCodecError::head(kind, line_number, false, final_line))?
        };
        Ok(DecodedSessionLine {
            document,
            framing,
            head,
        })
    }

    fn decode_owned_line(
        self,
        bytes: Vec<u8>,
        framing: LineFraming,
        line_number: usize,
        header: bool,
        final_line: bool,
    ) -> Result<DecodedSessionLine, SessionCodecError> {
        let policy = if header {
            self.policies.header
        } else {
            self.policies.record
        };
        let mut budget = JsonBudget::start(policy, None)
            .map_err(|error| SessionCodecError::json(error, line_number, header, final_line))?;
        let document = JsonDocument::parse_owned(bytes, &mut budget)
            .map_err(|error| SessionCodecError::json(error, line_number, header, final_line))?;
        let head = if header {
            decode_header_head(&document, &mut budget, policy)
                .map(SessionLineHead::Header)
                .map_err(|kind| SessionCodecError::head(kind, line_number, true, final_line))?
        } else {
            decode_mutation_head(&document, &mut budget, policy)
                .map(SessionLineHead::Mutation)
                .map_err(|kind| SessionCodecError::head(kind, line_number, false, final_line))?
        };
        Ok(DecodedSessionLine {
            document,
            framing,
            head,
        })
    }
}

fn decode_header_head(
    document: &JsonDocument,
    scan_budget: &mut JsonBudget,
    policy: &'static JsonPolicy,
) -> Result<SessionHeaderHead, SessionCodecErrorKind> {
    let mut field_budget = JsonBudget::start(policy, Some(scan_budget.deadline()))?;
    let members = immediate_members(document, scan_budget)?;
    let mut kind = None;
    let mut version = None;
    let mut id = None;
    let mut created_at = None;
    let mut cwd = None;
    let mut parent_session_id = None;
    let mut metadata = None;
    for member in members {
        let name = member.name().copy_decoded(&mut field_budget)?;
        match name.as_str() {
            "kind" => set_once(&mut kind, member.value().share(), "duplicate header kind")?,
            "version" => set_once(
                &mut version,
                member.value().share(),
                "duplicate header version",
            )?,
            "id" => set_once(&mut id, member.value().share(), "duplicate header id")?,
            "createdAt" => set_once(
                &mut created_at,
                member.value().share(),
                "duplicate header createdAt",
            )?,
            "cwd" => set_once(&mut cwd, member.value().share(), "duplicate header cwd")?,
            "parentSessionId" => set_once(
                &mut parent_session_id,
                member.value().share(),
                "duplicate header parentSessionId",
            )?,
            "metadata" => set_once(
                &mut metadata,
                member.value().share(),
                "duplicate header metadata",
            )?,
            _ => {}
        }
    }
    let kind = string(required(kind, "missing header kind")?, &mut field_budget)?;
    if kind != "header" {
        return Err(SessionCodecErrorKind::Shape("first line is not a header"));
    }
    let version = required(version, "missing header version")?
        .root()
        .as_u64()?;
    if version != 4 {
        return Err(SessionCodecErrorKind::Semantic(
            "unsupported session schema version",
        ));
    }
    let id = string(required(id, "missing header id")?, &mut field_budget)?;
    let created_at = safe_integer(
        required(created_at, "missing header createdAt")?,
        true,
        "header createdAt must be a non-negative safe integer",
    )?;
    let cwd = PathBuf::from(string(
        required(cwd, "missing header cwd")?,
        &mut field_budget,
    )?);
    let parent_session_id = parent_session_id
        .map(|value| string(value, &mut field_budget))
        .transpose()?;
    if let Some(value) = &metadata
        && value.root_kind() != JsonKind::Object
    {
        return Err(SessionCodecErrorKind::Shape(
            "header metadata must be an object",
        ));
    }
    Ok(SessionHeaderHead {
        version,
        id,
        created_at,
        cwd,
        parent_session_id,
        metadata,
    })
}

fn decode_mutation_head(
    document: &JsonDocument,
    scan_budget: &mut JsonBudget,
    policy: &'static JsonPolicy,
) -> Result<SessionMutationHead, SessionCodecErrorKind> {
    let mut field_budget = JsonBudget::start(policy, Some(scan_budget.deadline()))?;
    let fields = immediate_members(document, scan_budget)?
        .into_iter()
        .map(|member| {
            Ok((
                member.name().copy_decoded(&mut field_budget)?,
                member.value().share(),
            ))
        })
        .collect::<Result<Vec<_>, JsonError>>()?;

    let mut kind = None;
    for (name, value) in &fields {
        if name == "kind" {
            set_once(&mut kind, value.clone(), "duplicate mutation kind")?;
        }
    }
    let kind = match string(required(kind, "missing mutation kind")?, &mut field_budget)?.as_str() {
        "entry" => SessionMutationKind::Entry,
        "record" => SessionMutationKind::Record,
        "lane" => SessionMutationKind::Lane,
        "fact" => SessionMutationKind::Fact,
        _ => return Err(SessionCodecErrorKind::Shape("unknown mutation kind")),
    };

    let mut seq = None;
    let mut lane = None;
    let mut id = None;
    let mut entry_type = None;
    let mut timestamp = None;
    let mut parent_id = None;
    let mut leaf_id = None;
    let mut fact = None;
    for (name, value) in fields {
        let destination = match (kind, name.as_str()) {
            (_, "seq") => Some((&mut seq, "duplicate mutation seq")),
            (SessionMutationKind::Entry, "lane")
            | (SessionMutationKind::Record, "lane")
            | (SessionMutationKind::Lane, "lane") => Some((&mut lane, "duplicate mutation lane")),
            (SessionMutationKind::Entry, "id") | (SessionMutationKind::Record, "id") => {
                Some((&mut id, "duplicate mutation id"))
            }
            (SessionMutationKind::Entry, "type") | (SessionMutationKind::Record, "type") => {
                Some((&mut entry_type, "duplicate mutation type"))
            }
            (SessionMutationKind::Entry, "timestamp")
            | (SessionMutationKind::Record, "timestamp") => {
                Some((&mut timestamp, "duplicate mutation timestamp"))
            }
            (SessionMutationKind::Entry, "parentId") => {
                Some((&mut parent_id, "duplicate mutation parentId"))
            }
            (SessionMutationKind::Lane, "leafId") => {
                Some((&mut leaf_id, "duplicate mutation leafId"))
            }
            (SessionMutationKind::Fact, "fact") => Some((&mut fact, "duplicate mutation fact")),
            _ => None,
        };
        if let Some((destination, message)) = destination {
            set_once(destination, value, message)?;
        }
    }
    let seq = safe_u64(
        required(seq, "missing mutation seq")?,
        false,
        "session mutation sequence must be a positive safe integer",
    )?;
    let lane = lane
        .map(|value| string(value, &mut field_budget))
        .transpose()?;
    let id = id
        .map(|value| string(value, &mut field_budget))
        .transpose()?;
    let entry_type = entry_type
        .map(|value| string(value, &mut field_budget))
        .transpose()?;
    let timestamp_ms = timestamp
        .map(|value| decode_timestamp(&value))
        .transpose()?;
    let parent_id_present = parent_id.is_some();
    let parent_id = parent_id
        .map(|value| nullable_string(value, &mut field_budget))
        .transpose()?
        .flatten();
    let leaf_id_present = leaf_id.is_some();
    let leaf_id = leaf_id
        .map(|value| nullable_string(value, &mut field_budget))
        .transpose()?
        .flatten();
    let fact = fact
        .map(|value| string(value, &mut field_budget))
        .transpose()?;
    match kind {
        SessionMutationKind::Entry => {
            require_present(id.is_some(), "entry mutation is missing id")?;
            require_present(entry_type.is_some(), "entry mutation is missing type")?;
            require_present(
                timestamp_ms.is_some(),
                "entry mutation is missing timestamp",
            )?;
            require_present(parent_id_present, "entry mutation is missing parentId")?;
            require_entry_type(entry_type.as_deref())?;
        }
        SessionMutationKind::Record => {
            require_present(id.is_some(), "lane record is missing id")?;
            require_present(lane.is_some(), "lane record is missing lane")?;
            require_present(entry_type.is_some(), "lane record is missing type")?;
            require_present(timestamp_ms.is_some(), "lane record is missing timestamp")?;
            require_lane_record_type(entry_type.as_deref())?;
        }
        SessionMutationKind::Lane => {
            require_present(lane.is_some(), "lane mutation is missing lane")?;
            require_present(leaf_id_present, "lane mutation is missing leafId")?;
        }
        SessionMutationKind::Fact => {
            require_present(fact.is_some(), "fact mutation is missing fact")?;
            require_fact_type(fact.as_deref())?;
        }
    }
    Ok(SessionMutationHead {
        kind,
        seq,
        lane,
        id,
        parent_id,
        leaf_id,
        entry_type,
        timestamp_ms,
    })
}

fn immediate_members<'a>(
    document: &'a JsonDocument,
    budget: &'a mut JsonBudget,
) -> Result<Vec<pi_core::json::JsonMember<'a>>, SessionCodecErrorKind> {
    if document.root_kind() != JsonKind::Object {
        return Err(SessionCodecErrorKind::Shape(
            "session line must be an object",
        ));
    }
    let mut cursor = document.object(budget)?;
    let mut members = Vec::new();
    while let Some(member) = cursor.next_member()? {
        members.push(member);
    }
    Ok(members)
}

fn string(
    document: JsonDocument,
    budget: &mut JsonBudget,
) -> Result<String, SessionCodecErrorKind> {
    Ok(document.root().as_str(budget)?.into_owned())
}

fn nullable_string(
    document: JsonDocument,
    budget: &mut JsonBudget,
) -> Result<Option<String>, SessionCodecErrorKind> {
    if document.root_kind() == JsonKind::Null {
        Ok(None)
    } else {
        string(document, budget).map(Some)
    }
}

fn require_entry_type(entry_type: Option<&str>) -> Result<(), SessionCodecErrorKind> {
    if matches!(
        entry_type,
        Some(
            "message"
                | "custom_message"
                | "model_change"
                | "thinking_level_change"
                | "active_tools_change"
                | "compaction"
                | "branch_summary"
                | "custom"
                | "context_edit"
        )
    ) {
        Ok(())
    } else {
        Err(SessionCodecErrorKind::Shape("unknown session entry type"))
    }
}

fn require_lane_record_type(entry_type: Option<&str>) -> Result<(), SessionCodecErrorKind> {
    if matches!(
        entry_type,
        Some(
            "operation_started"
                | "abort_requested"
                | "operation_finished"
                | "step_attempt"
                | "tool_started"
                | "queue_enqueued"
                | "queue_cancelled"
                | "write_deferred"
                | "usage"
        )
    ) {
        Ok(())
    } else {
        Err(SessionCodecErrorKind::Shape("unknown lane record type"))
    }
}

fn require_fact_type(fact: Option<&str>) -> Result<(), SessionCodecErrorKind> {
    if matches!(fact, Some("name" | "label")) {
        Ok(())
    } else {
        Err(SessionCodecErrorKind::Shape("unknown session fact type"))
    }
}

#[derive(Deserialize)]
struct TimestampValue(#[serde(with = "pi_core::session::iso_timestamp_ms")] i64);

fn decode_timestamp(document: &JsonDocument) -> Result<i64, SessionCodecErrorKind> {
    let timestamp = serde_json::from_slice::<TimestampValue>(document.as_value_bytes())
        .map(|value| value.0)
        .map_err(|_| SessionCodecErrorKind::Shape("invalid mutation timestamp"))?;
    if timestamp < 0 || u64::try_from(timestamp).is_ok_and(|value| value > MAX_SAFE_INTEGER) {
        return Err(SessionCodecErrorKind::Semantic(
            "session mutation timestamp must be a non-negative safe integer",
        ));
    }
    Ok(timestamp)
}

fn safe_integer(
    document: JsonDocument,
    allow_zero: bool,
    message: &'static str,
) -> Result<i64, SessionCodecErrorKind> {
    let value = safe_u64(document, allow_zero, message)?;
    Ok(i64::try_from(value).expect("safe integers always fit i64"))
}

fn safe_u64(
    document: JsonDocument,
    allow_zero: bool,
    message: &'static str,
) -> Result<u64, SessionCodecErrorKind> {
    let value = document
        .root()
        .as_u64()
        .map_err(|_| SessionCodecErrorKind::Semantic(message))?;
    if value > MAX_SAFE_INTEGER || (!allow_zero && value == 0) {
        Err(SessionCodecErrorKind::Semantic(message))
    } else {
        Ok(value)
    }
}

fn required<T>(value: Option<T>, message: &'static str) -> Result<T, SessionCodecErrorKind> {
    value.ok_or(SessionCodecErrorKind::Shape(message))
}

fn require_present(present: bool, message: &'static str) -> Result<(), SessionCodecErrorKind> {
    if present {
        Ok(())
    } else {
        Err(SessionCodecErrorKind::Shape(message))
    }
}

fn set_once<T>(
    destination: &mut Option<T>,
    value: T,
    message: &'static str,
) -> Result<(), SessionCodecErrorKind> {
    if destination.replace(value).is_some() {
        Err(SessionCodecErrorKind::Shape(message))
    } else {
        Ok(())
    }
}

impl From<JsonError> for SessionCodecErrorKind {
    fn from(error: JsonError) -> Self {
        Self::Json(error.kind)
    }
}
