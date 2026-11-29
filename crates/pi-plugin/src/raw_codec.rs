use std::time::{Duration, Instant};

use pi_core::json::{JsonBudget, JsonDocument, JsonError, JsonMember, JsonPolicy, JsonWriter};

const MIB: u64 = 1024 * 1024;

static STANDARD_ARGUMENT: JsonPolicy = JsonPolicy::new(
    "tool.raw.standard.argument",
    64 * MIB,
    0,
    Duration::from_secs(10),
);
static STANDARD_RESULT_VALUE: JsonPolicy = JsonPolicy::new(
    "tool.raw.standard.result-value",
    64 * MIB,
    0,
    Duration::from_secs(10),
);
static STANDARD_RESULT_ENVELOPE: JsonPolicy = JsonPolicy::new(
    "tool.raw.standard.result-envelope",
    128 * MIB,
    0,
    Duration::from_secs(10),
);
static STANDARD_CONTEXT: JsonPolicy = JsonPolicy::new(
    "tool.raw.standard.context",
    16 * MIB,
    0,
    Duration::from_secs(10),
);
static STANDARD_PLUGIN_VALUE: JsonPolicy = JsonPolicy::new(
    "plugin.raw.standard.value",
    128 * MIB,
    0,
    Duration::from_secs(30),
);
static STANDARD_OVERHEAD: JsonPolicy = JsonPolicy::new(
    "plugin.raw.standard.context-and-framing",
    0,
    16 * MIB,
    Duration::from_secs(30),
);
static STANDARD_FRAME: JsonPolicy = JsonPolicy::new(
    "plugin.raw.standard.frame",
    0,
    512 * MIB,
    Duration::from_secs(30),
);
static STANDARD_SINGLE_FRAME: JsonPolicy = JsonPolicy::new(
    "tool.raw.standard.single-input-frame",
    0,
    512 * MIB,
    Duration::from_secs(30),
);
static STANDARD_RESULT_FRAME: JsonPolicy = JsonPolicy::new(
    "tool.raw.standard.result-frame",
    0,
    512 * MIB,
    Duration::from_secs(30),
);

static CODEMODE_ARGUMENT: JsonPolicy = JsonPolicy::new(
    "tool.raw.codemode.argument",
    512 * MIB,
    0,
    Duration::from_secs(10),
);
static CODEMODE_RESULT_VALUE: JsonPolicy = JsonPolicy::new(
    "tool.raw.codemode.result-value",
    512 * MIB,
    0,
    Duration::from_secs(10),
);
static CODEMODE_RESULT_ENVELOPE: JsonPolicy = JsonPolicy::new(
    "tool.raw.codemode.result-envelope",
    512 * MIB,
    0,
    Duration::from_secs(10),
);
static CODEMODE_CONTEXT: JsonPolicy = JsonPolicy::new(
    "tool.raw.codemode.context",
    16 * MIB,
    0,
    Duration::from_secs(10),
);
static CODEMODE_PLUGIN_VALUE: JsonPolicy = JsonPolicy::new(
    "plugin.raw.codemode.value",
    512 * MIB,
    0,
    Duration::from_secs(30),
);
static CODEMODE_OVERHEAD: JsonPolicy = JsonPolicy::new(
    "plugin.raw.codemode.context-and-framing",
    0,
    16 * MIB,
    Duration::from_secs(30),
);
static CODEMODE_FRAME: JsonPolicy = JsonPolicy::new(
    "plugin.raw.codemode.frame",
    0,
    512 * MIB,
    Duration::from_secs(30),
);
static CODEMODE_SINGLE_FRAME: JsonPolicy = JsonPolicy::new(
    "tool.raw.codemode.single-input-frame",
    0,
    528 * MIB,
    Duration::from_secs(30),
);
static CODEMODE_RESULT_FRAME: JsonPolicy = JsonPolicy::new(
    "tool.raw.codemode.result-frame",
    0,
    1_040 * MIB,
    Duration::from_secs(30),
);

/// Selected by the Rust host from registered tool metadata. This type never
/// crosses the plugin or JavaScript boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostToolFrameClass {
    Standard,
    CodemodeNested,
}

#[derive(Clone, Copy)]
pub(crate) struct RawToolPolicies {
    argument: &'static JsonPolicy,
    result_value: &'static JsonPolicy,
    result_envelope: &'static JsonPolicy,
    context: &'static JsonPolicy,
    plugin_value: &'static JsonPolicy,
    overhead: &'static JsonPolicy,
    aggregate_frame: &'static JsonPolicy,
    single_input_frame: &'static JsonPolicy,
    tool_result_frame: &'static JsonPolicy,
}

impl RawToolPolicies {
    #[allow(clippy::too_many_arguments)]
    pub(crate) const fn injected(
        argument: &'static JsonPolicy,
        result_value: &'static JsonPolicy,
        result_envelope: &'static JsonPolicy,
        context: &'static JsonPolicy,
        plugin_value: &'static JsonPolicy,
        overhead: &'static JsonPolicy,
        aggregate_frame: &'static JsonPolicy,
        single_input_frame: &'static JsonPolicy,
        tool_result_frame: &'static JsonPolicy,
    ) -> Self {
        Self {
            argument,
            result_value,
            result_envelope,
            context,
            plugin_value,
            overhead,
            aggregate_frame,
            single_input_frame,
            tool_result_frame,
        }
    }

    const fn for_host(class: HostToolFrameClass) -> Self {
        match class {
            HostToolFrameClass::Standard => Self::injected(
                &STANDARD_ARGUMENT,
                &STANDARD_RESULT_VALUE,
                &STANDARD_RESULT_ENVELOPE,
                &STANDARD_CONTEXT,
                &STANDARD_PLUGIN_VALUE,
                &STANDARD_OVERHEAD,
                &STANDARD_FRAME,
                &STANDARD_SINGLE_FRAME,
                &STANDARD_RESULT_FRAME,
            ),
            HostToolFrameClass::CodemodeNested => Self::injected(
                &CODEMODE_ARGUMENT,
                &CODEMODE_RESULT_VALUE,
                &CODEMODE_RESULT_ENVELOPE,
                &CODEMODE_CONTEXT,
                &CODEMODE_PLUGIN_VALUE,
                &CODEMODE_OVERHEAD,
                &CODEMODE_FRAME,
                &CODEMODE_SINGLE_FRAME,
                &CODEMODE_RESULT_FRAME,
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawToolLimits {
    pub(crate) argument_bytes: u64,
    pub(crate) result_value_bytes: u64,
    pub(crate) result_envelope_bytes: u64,
    pub(crate) plugin_value_bytes: u64,
    pub(crate) aggregate_frame_bytes: u64,
    pub(crate) single_input_frame_bytes: u64,
    pub(crate) tool_result_frame_bytes: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum RawPresence<'a> {
    Absent,
    Present(&'a JsonDocument),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RawCodecError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("{field} is {actual} bytes; limit is {limit}")]
    ValueLimit {
        field: &'static str,
        actual: u64,
        limit: u64,
    },
    #[error("{frame} frame is {actual} bytes; limit is {limit}")]
    FrameLimit {
        frame: &'static str,
        actual: u64,
        limit: u64,
    },
    #[error("{frame} frame size overflow")]
    FrameSizeOverflow { frame: &'static str },
}

pub(crate) fn checked_combined_bytes(
    frame: &'static str,
    limit: u64,
    parts: impl IntoIterator<Item = u64>,
) -> Result<u64, RawCodecError> {
    let mut total = 0_u64;
    for part in parts {
        total = total
            .checked_add(part)
            .ok_or(RawCodecError::FrameSizeOverflow { frame })?;
    }
    if total > limit {
        return Err(RawCodecError::FrameLimit {
            frame,
            actual: total,
            limit,
        });
    }
    Ok(total)
}

pub(crate) struct RawToolCodec {
    policies: RawToolPolicies,
    inherited_deadline: Option<Instant>,
}

impl RawToolCodec {
    pub(crate) const fn for_host(class: HostToolFrameClass) -> Self {
        Self {
            policies: RawToolPolicies::for_host(class),
            inherited_deadline: None,
        }
    }

    pub(crate) const fn with_policies(policies: RawToolPolicies) -> Self {
        Self {
            policies,
            inherited_deadline: None,
        }
    }

    pub(crate) const fn with_inherited_deadline(
        mut self,
        inherited_deadline: Option<Instant>,
    ) -> Self {
        self.inherited_deadline = inherited_deadline;
        self
    }

    pub(crate) const fn limits(&self) -> RawToolLimits {
        RawToolLimits {
            argument_bytes: self.policies.argument.max_input_bytes,
            result_value_bytes: self.policies.result_value.max_input_bytes,
            result_envelope_bytes: self.policies.result_envelope.max_input_bytes,
            plugin_value_bytes: self.policies.plugin_value.max_input_bytes,
            aggregate_frame_bytes: self.policies.aggregate_frame.max_output_bytes,
            single_input_frame_bytes: self.policies.single_input_frame.max_output_bytes,
            tool_result_frame_bytes: self.policies.tool_result_frame.max_output_bytes,
        }
    }

    pub(crate) fn parse_argument(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawCodecError> {
        parse(bytes, self.policies.argument, self.inherited_deadline)
    }

    pub(crate) fn parse_result_value(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawCodecError> {
        parse(bytes, self.policies.result_value, self.inherited_deadline)
    }

    pub(crate) fn parse_result_envelope(
        &self,
        bytes: Vec<u8>,
    ) -> Result<JsonDocument, RawCodecError> {
        let result = parse(
            bytes,
            self.policies.result_envelope,
            self.inherited_deadline,
        )?;
        self.validate_result_envelope(&result)?;
        Ok(result)
    }

    pub(crate) fn parse_context(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawCodecError> {
        parse(bytes, self.policies.context, self.inherited_deadline)
    }

    pub(crate) fn parse_plugin_value(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawCodecError> {
        parse(bytes, self.policies.plugin_value, self.inherited_deadline)
    }

    pub(crate) fn build_prepare(
        &self,
        input: &JsonDocument,
        context: &JsonDocument,
    ) -> Result<JsonDocument, RawCodecError> {
        self.ensure_document("tool argument", input, self.policies.argument)?;
        self.ensure_document("tool context", context, self.policies.context)?;
        self.ensure_overhead(&[Field::Null("input"), Field::Raw("context", context)])?;
        let fields = [Field::Raw("input", input), Field::Raw("context", context)];
        build_object(
            "tool prepare",
            self.policies.single_input_frame,
            self.inherited_deadline,
            &fields,
        )
    }

    pub(crate) fn build_execute(
        &self,
        context: &JsonDocument,
        input: &JsonDocument,
    ) -> Result<JsonDocument, RawCodecError> {
        self.ensure_document("tool context", context, self.policies.context)?;
        self.ensure_document("tool argument", input, self.policies.argument)?;
        self.ensure_overhead(&[Field::Raw("context", context), Field::Null("input")])?;
        let fields = [Field::Raw("context", context), Field::Raw("input", input)];
        build_object(
            "tool execute",
            self.policies.single_input_frame,
            self.inherited_deadline,
            &fields,
        )
    }

    pub(crate) fn build_tool_call(
        &self,
        call_id: &str,
        tool_name: &str,
        input: &JsonDocument,
        parent_call_id: Option<&str>,
    ) -> Result<JsonDocument, RawCodecError> {
        self.ensure_document("tool argument", input, self.policies.argument)?;
        let mut fields = vec![
            Field::String("type", "tool_call"),
            Field::String("toolCallId", call_id),
            Field::String("toolName", tool_name),
            Field::Raw("input", input),
        ];
        if let Some(parent_call_id) = parent_call_id {
            fields.push(Field::String("parentToolCallId", parent_call_id));
        }
        let mut overhead = vec![
            Field::String("type", "tool_call"),
            Field::String("toolCallId", call_id),
            Field::String("toolName", tool_name),
            Field::Null("input"),
        ];
        if let Some(parent_call_id) = parent_call_id {
            overhead.push(Field::String("parentToolCallId", parent_call_id));
        }
        self.ensure_overhead(&overhead)?;
        build_object(
            "tool call hook",
            self.policies.single_input_frame,
            self.inherited_deadline,
            &fields,
        )
    }

    pub(crate) fn build_update(
        &self,
        content: &JsonDocument,
        details: RawPresence<'_>,
    ) -> Result<JsonDocument, RawCodecError> {
        self.ensure_document("tool update content", content, self.policies.result_value)?;
        let mut fields = vec![Field::Raw("content", content)];
        if let RawPresence::Present(details) = details {
            self.ensure_document("tool update details", details, self.policies.result_value)?;
            fields.push(Field::Raw("details", details));
        }
        build_object(
            "tool update",
            self.policies.aggregate_frame,
            self.inherited_deadline,
            &fields,
        )
    }

    pub(crate) fn build_tool_result(
        &self,
        call_id: &str,
        tool_name: &str,
        input: &JsonDocument,
        result: &JsonDocument,
    ) -> Result<JsonDocument, RawCodecError> {
        self.ensure_document("tool argument", input, self.policies.argument)?;
        self.ensure_document(
            "tool result envelope",
            result,
            self.policies.result_envelope,
        )?;
        self.validate_result_envelope(result)?;

        let mut scan_budget =
            JsonBudget::start(self.policies.result_envelope, self.inherited_deadline)?;
        let mut cursor = result.object(&mut scan_budget)?;
        let mut result_members = Vec::new();
        while let Some(member) = cursor.next_member()? {
            result_members.push(member);
        }

        let prefix = [
            Field::String("type", "tool_result"),
            Field::String("toolCallId", call_id),
            Field::String("toolName", tool_name),
            Field::Raw("input", input),
        ];
        self.ensure_overhead(&[
            Field::String("type", "tool_result"),
            Field::String("toolCallId", call_id),
            Field::String("toolName", tool_name),
            Field::Null("input"),
            Field::Null("result"),
        ])?;
        build_object_with_members(
            "tool result hook",
            self.policies.tool_result_frame,
            self.inherited_deadline,
            &prefix,
            &result_members,
        )
    }

    fn validate_result_envelope(&self, result: &JsonDocument) -> Result<(), RawCodecError> {
        let mut scan_budget =
            JsonBudget::start(self.policies.result_envelope, self.inherited_deadline)?;
        let mut cursor = result.object(&mut scan_budget)?;
        let mut members = Vec::new();
        while let Some(member) = cursor.next_member()? {
            members.push(member);
        }
        drop(cursor);

        let mut name_budget =
            JsonBudget::start(self.policies.aggregate_frame, self.inherited_deadline)?;
        for member in members {
            let field = if member
                .name()
                .eq_decoded("structuredContent", &mut name_budget)?
            {
                Some("tool result structured_content")
            } else if member.name().eq_decoded("details", &mut name_budget)? {
                Some("tool result details")
            } else {
                None
            };
            if let Some(field) = field {
                let actual = u64::try_from(member.value().as_bytes().len()).map_err(|_| {
                    RawCodecError::FrameSizeOverflow {
                        frame: "tool result value",
                    }
                })?;
                if actual > self.policies.result_value.max_input_bytes {
                    return Err(RawCodecError::ValueLimit {
                        field,
                        actual,
                        limit: self.policies.result_value.max_input_bytes,
                    });
                }
            }
        }
        Ok(())
    }

    fn ensure_overhead(&self, fields: &[Field<'_>]) -> Result<(), RawCodecError> {
        build_object(
            "tool context and framing",
            self.policies.overhead,
            self.inherited_deadline,
            fields,
        )?;
        Ok(())
    }

    fn ensure_document(
        &self,
        field: &'static str,
        document: &JsonDocument,
        policy: &'static JsonPolicy,
    ) -> Result<(), RawCodecError> {
        let actual =
            u64::try_from(document.byte_len()).map_err(|_| RawCodecError::FrameSizeOverflow {
                frame: "JSON document",
            })?;
        if actual > policy.max_input_bytes {
            return Err(RawCodecError::ValueLimit {
                field,
                actual,
                limit: policy.max_input_bytes,
            });
        }
        Ok(())
    }
}

fn parse(
    bytes: Vec<u8>,
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
) -> Result<JsonDocument, RawCodecError> {
    let mut budget = JsonBudget::start(policy, inherited_deadline)?;
    Ok(JsonDocument::parse_owned(bytes, &mut budget)?)
}

#[derive(Clone, Copy)]
enum Field<'a> {
    String(&'static str, &'a str),
    Raw(&'static str, &'a JsonDocument),
    Null(&'static str),
}

fn build_object(
    frame: &'static str,
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
    fields: &[Field<'_>],
) -> Result<JsonDocument, RawCodecError> {
    build_object_with_members(frame, policy, inherited_deadline, fields, &[])
}

fn build_object_with_members(
    _frame: &'static str,
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
    fields: &[Field<'_>],
    raw_members: &[JsonMember<'_>],
) -> Result<JsonDocument, RawCodecError> {
    // JsonWriter is the authoritative pre-publication accounting pass. It
    // meters string escaping and raw copies cooperatively, checks the inherited
    // deadline, and returns no document until the complete frame fits.
    let budget = JsonBudget::start(policy, inherited_deadline)?;
    let mut writer = JsonWriter::new(budget);
    writer.begin_object()?;
    for field in fields {
        match field {
            Field::String(name, value) => {
                writer.member_name(name)?;
                writer.string(value)?;
            }
            Field::Raw(name, document) => {
                writer.member_name(name)?;
                writer.raw_value(document.root())?;
            }
            Field::Null(name) => {
                writer.member_name(name)?;
                writer.null()?;
            }
        }
    }
    for member in raw_members {
        writer.raw_member(member.clone())?;
    }
    writer.end_object()?;
    Ok(writer.finish()?)
}
