use std::fmt::{Debug, Formatter};
use std::time::{Duration, Instant};

use pi_core::json::{JsonBudget, JsonDocument, JsonError, JsonMember, JsonPolicy, JsonWriter};

const MIB: u64 = 1024 * 1024;

static STANDARD_ARGUMENT: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.argument",
    64 * MIB,
    0,
    Duration::from_secs(10),
);
static STANDARD_VALUE: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.value",
    128 * MIB,
    0,
    Duration::from_secs(30),
);
static STANDARD_RESULT: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.result-envelope",
    128 * MIB,
    0,
    Duration::from_secs(10),
);
static STANDARD_CONTEXT: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.context",
    16 * MIB,
    0,
    Duration::from_secs(30),
);
static STANDARD_OVERHEAD: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.context-and-framing",
    0,
    16 * MIB,
    Duration::from_secs(30),
);
static STANDARD_FRAME: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.frame",
    512 * MIB,
    512 * MIB,
    Duration::from_secs(30),
);
static STANDARD_SINGLE_FRAME: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.single-input-frame",
    512 * MIB,
    512 * MIB,
    Duration::from_secs(30),
);
static STANDARD_RESULT_FRAME: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.standard.tool-result-frame",
    512 * MIB,
    512 * MIB,
    Duration::from_secs(30),
);

static CODEMODE_ARGUMENT: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.argument",
    512 * MIB,
    0,
    Duration::from_secs(10),
);
static CODEMODE_VALUE: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.value",
    512 * MIB,
    0,
    Duration::from_secs(30),
);
static CODEMODE_RESULT: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.result-envelope",
    512 * MIB,
    0,
    Duration::from_secs(10),
);
static CODEMODE_CONTEXT: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.context",
    16 * MIB,
    0,
    Duration::from_secs(30),
);
static CODEMODE_OVERHEAD: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.context-and-framing",
    0,
    16 * MIB,
    Duration::from_secs(30),
);
static CODEMODE_FRAME: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.frame",
    512 * MIB,
    512 * MIB,
    Duration::from_secs(30),
);
static CODEMODE_SINGLE_FRAME: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.single-input-frame",
    528 * MIB,
    528 * MIB,
    Duration::from_secs(30),
);
static CODEMODE_RESULT_FRAME: JsonPolicy = JsonPolicy::new(
    "js-plugin.raw.codemode.tool-result-frame",
    1_040 * MIB,
    1_040 * MIB,
    Duration::from_secs(30),
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawJsFrameClass {
    Standard,
    CodemodeNested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawInvocationFrameKind {
    Aggregate,
    SingleInput,
    ToolResult,
}

#[derive(Clone, Copy)]
pub(crate) struct RawJsPolicies {
    argument: &'static JsonPolicy,
    value: &'static JsonPolicy,
    result_envelope: &'static JsonPolicy,
    context: &'static JsonPolicy,
    overhead: &'static JsonPolicy,
    aggregate_frame: &'static JsonPolicy,
    single_input_frame: &'static JsonPolicy,
    tool_result_frame: &'static JsonPolicy,
}

impl RawJsPolicies {
    #[allow(clippy::too_many_arguments)]
    pub(crate) const fn injected(
        argument: &'static JsonPolicy,
        value: &'static JsonPolicy,
        result_envelope: &'static JsonPolicy,
        context: &'static JsonPolicy,
        overhead: &'static JsonPolicy,
        aggregate_frame: &'static JsonPolicy,
        single_input_frame: &'static JsonPolicy,
        tool_result_frame: &'static JsonPolicy,
    ) -> Self {
        Self {
            argument,
            value,
            result_envelope,
            context,
            overhead,
            aggregate_frame,
            single_input_frame,
            tool_result_frame,
        }
    }

    const fn for_host(class: RawJsFrameClass) -> Self {
        match class {
            RawJsFrameClass::Standard => Self::injected(
                &STANDARD_ARGUMENT,
                &STANDARD_VALUE,
                &STANDARD_RESULT,
                &STANDARD_CONTEXT,
                &STANDARD_OVERHEAD,
                &STANDARD_FRAME,
                &STANDARD_SINGLE_FRAME,
                &STANDARD_RESULT_FRAME,
            ),
            RawJsFrameClass::CodemodeNested => Self::injected(
                &CODEMODE_ARGUMENT,
                &CODEMODE_VALUE,
                &CODEMODE_RESULT,
                &CODEMODE_CONTEXT,
                &CODEMODE_OVERHEAD,
                &CODEMODE_FRAME,
                &CODEMODE_SINGLE_FRAME,
                &CODEMODE_RESULT_FRAME,
            ),
        }
    }

    const fn frame(self, kind: RawInvocationFrameKind) -> &'static JsonPolicy {
        match kind {
            RawInvocationFrameKind::Aggregate => self.aggregate_frame,
            RawInvocationFrameKind::SingleInput => self.single_input_frame,
            RawInvocationFrameKind::ToolResult => self.tool_result_frame,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawInvocationKind {
    Tool,
    UserBash,
    ToolPrepareArguments,
    Command,
    AgentHook,
    ProviderHook,
    SessionHook,
}

impl RawInvocationKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::UserBash => "userBash",
            Self::ToolPrepareArguments => "toolPrepareArguments",
            Self::Command => "command",
            Self::AgentHook => "agentHook",
            Self::ProviderHook => "providerHook",
            Self::SessionHook => "sessionHook",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RawCallbackPresence<'a> {
    Absent,
    Present(&'a JsonDocument),
}

pub(crate) enum RawCallbackResult {
    Absent,
    Present(JsonDocument),
}

impl Debug for RawCallbackResult {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => formatter.write_str("Absent"),
            Self::Present(value) => formatter
                .debug_tuple("Present")
                .field(&value.as_value_bytes().len())
                .finish(),
        }
    }
}

/// A complete private frame plus its cumulative context/identifier/framing
/// charge. Nested wrappers carry this charge forward instead of reopening the
/// 16 MiB reserve at every layer.
pub(crate) struct RawJsFrame {
    document: JsonDocument,
    overhead_bytes: u64,
}

impl RawJsFrame {
    pub(crate) fn as_value_bytes(&self) -> &[u8] {
        self.document.as_value_bytes()
    }

    pub(crate) fn as_document_bytes(&self) -> &[u8] {
        self.document.as_document_bytes()
    }

    pub(crate) fn byte_len(&self) -> usize {
        self.document.byte_len()
    }

    fn document(&self) -> &JsonDocument {
        &self.document
    }
}

impl Debug for RawJsFrame {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RawJsFrame")
            .field("bytes", &self.document.byte_len())
            .field("overhead_bytes", &self.overhead_bytes)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawJsLimits {
    pub(crate) argument_bytes: u64,
    pub(crate) value_bytes: u64,
    pub(crate) result_envelope_bytes: u64,
    pub(crate) context_and_framing_bytes: u64,
    pub(crate) aggregate_frame_bytes: u64,
    pub(crate) single_input_frame_bytes: u64,
    pub(crate) tool_result_frame_bytes: u64,
}

/// A dispatch captures this list once. Registration changes can affect the next
/// dispatch but cannot change ordering in the current one.
pub(crate) struct HookSnapshot {
    callbacks: Vec<String>,
}

impl HookSnapshot {
    pub(crate) fn capture(callbacks: &[String]) -> Self {
        Self {
            callbacks: callbacks.to_vec(),
        }
    }

    pub(crate) fn dispatch(&self, mut invoke: impl FnMut(&str)) {
        for callback in &self.callbacks {
            invoke(callback);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RawProtocolError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("raw protocol value is {actual} bytes; limit is {limit}")]
    ValueLimit { actual: u64, limit: u64 },
    #[error("{frame} frame is {actual} bytes; limit is {limit}")]
    FrameLimit {
        frame: &'static str,
        actual: u64,
        limit: u64,
    },
    #[error("{frame} frame size overflow")]
    FrameSizeOverflow { frame: &'static str },
    #[error("callback result contains more than one value member")]
    DuplicateCallbackValue,
    #[error("callback result must be exactly an empty object or one value member")]
    InvalidCallbackResultShape,
}

pub(crate) struct RawJsProtocol {
    policies: RawJsPolicies,
    inherited_deadline: Option<Instant>,
}

impl RawJsProtocol {
    pub(crate) const fn standard() -> Self {
        Self::for_host(RawJsFrameClass::Standard)
    }

    pub(crate) const fn for_host(class: RawJsFrameClass) -> Self {
        Self::with_policies(RawJsPolicies::for_host(class))
    }

    pub(crate) const fn with_policies(policies: RawJsPolicies) -> Self {
        Self {
            policies,
            inherited_deadline: None,
        }
    }

    pub(crate) const fn limits(&self) -> RawJsLimits {
        RawJsLimits {
            argument_bytes: self.policies.argument.max_input_bytes,
            value_bytes: self.policies.value.max_input_bytes,
            result_envelope_bytes: self.policies.result_envelope.max_input_bytes,
            context_and_framing_bytes: self.policies.overhead.max_output_bytes,
            aggregate_frame_bytes: self.policies.aggregate_frame.max_output_bytes,
            single_input_frame_bytes: self.policies.single_input_frame.max_output_bytes,
            tool_result_frame_bytes: self.policies.tool_result_frame.max_output_bytes,
        }
    }

    pub(crate) const fn with_inherited_deadline(
        mut self,
        inherited_deadline: Option<Instant>,
    ) -> Self {
        self.inherited_deadline = inherited_deadline;
        self
    }

    pub(crate) fn parse_argument(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawProtocolError> {
        parse(bytes, self.policies.argument, self.inherited_deadline)
    }

    pub(crate) fn parse_value(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawProtocolError> {
        parse(bytes, self.policies.value, self.inherited_deadline)
    }

    pub(crate) fn parse_result_envelope(
        &self,
        bytes: Vec<u8>,
    ) -> Result<JsonDocument, RawProtocolError> {
        parse(
            bytes,
            self.policies.result_envelope,
            self.inherited_deadline,
        )
    }

    pub(crate) fn parse_context(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawProtocolError> {
        parse(bytes, self.policies.context, self.inherited_deadline)
    }

    pub(crate) fn build_prepare_payload(
        &self,
        input: &JsonDocument,
        context: &JsonDocument,
    ) -> Result<RawJsFrame, RawProtocolError> {
        self.ensure_document(input, self.policies.argument)?;
        self.ensure_document(context, self.policies.context)?;
        self.ensure_overhead(&[Field::Null("input"), Field::Raw("context", context)])?;
        let document = build_object(
            self.policies.single_input_frame,
            self.inherited_deadline,
            &[Field::Raw("input", input), Field::Raw("context", context)],
        )?;
        self.finish_frame(document, root_len("JS prepare input", input)?)
    }

    pub(crate) fn build_execute_payload(
        &self,
        context: &JsonDocument,
        input: &JsonDocument,
    ) -> Result<RawJsFrame, RawProtocolError> {
        self.ensure_document(context, self.policies.context)?;
        self.ensure_document(input, self.policies.argument)?;
        self.ensure_overhead(&[Field::Raw("context", context), Field::Null("input")])?;
        let document = build_object(
            self.policies.single_input_frame,
            self.inherited_deadline,
            &[Field::Raw("context", context), Field::Raw("input", input)],
        )?;
        self.finish_frame(document, root_len("JS execute input", input)?)
    }

    pub(crate) fn build_tool_call_event(
        &self,
        call_id: &str,
        tool_name: &str,
        input: &JsonDocument,
    ) -> Result<RawJsFrame, RawProtocolError> {
        self.ensure_document(input, self.policies.argument)?;
        self.ensure_overhead(&[
            Field::String("type", "tool_call"),
            Field::String("toolCallId", call_id),
            Field::String("toolName", tool_name),
            Field::Null("input"),
        ])?;
        let document = build_object(
            self.policies.single_input_frame,
            self.inherited_deadline,
            &[
                Field::String("type", "tool_call"),
                Field::String("toolCallId", call_id),
                Field::String("toolName", tool_name),
                Field::Raw("input", input),
            ],
        )?;
        self.finish_frame(document, root_len("JS tool-call input", input)?)
    }

    pub(crate) fn build_tool_result_event(
        &self,
        call_id: &str,
        tool_name: &str,
        input: &JsonDocument,
        result: &JsonDocument,
    ) -> Result<RawJsFrame, RawProtocolError> {
        self.ensure_document(input, self.policies.argument)?;
        self.ensure_document(result, self.policies.result_envelope)?;
        let mut budget = JsonBudget::start(self.policies.result_envelope, self.inherited_deadline)?;
        let mut cursor = result.object(&mut budget)?;
        let mut members = Vec::new();
        let mut raw_result_bytes = 0_u64;
        let mut result_member_count = 0_u64;
        while let Some(member) = cursor.next_member()? {
            let member_bytes = u64::try_from(member.as_bytes().len()).map_err(|_| {
                RawProtocolError::FrameSizeOverflow {
                    frame: "JS tool-result members",
                }
            })?;
            raw_result_bytes = raw_result_bytes.checked_add(member_bytes).ok_or(
                RawProtocolError::FrameSizeOverflow {
                    frame: "JS tool-result members",
                },
            )?;
            result_member_count =
                result_member_count
                    .checked_add(1)
                    .ok_or(RawProtocolError::FrameSizeOverflow {
                        frame: "JS tool-result members",
                    })?;
            members.push(member);
        }
        self.ensure_overhead(&[
            Field::String("type", "tool_result"),
            Field::String("toolCallId", call_id),
            Field::String("toolName", tool_name),
            Field::Null("input"),
            Field::Null("result"),
        ])?;
        let raw_result_separators = result_member_count.saturating_sub(1);
        let raw_payload_bytes = root_len("JS tool-result input", input)?
            .checked_add(raw_result_bytes)
            .and_then(|value| value.checked_add(raw_result_separators))
            .ok_or(RawProtocolError::FrameSizeOverflow {
                frame: "JS tool-result payload",
            })?;
        let document = build_object_with_members(
            self.policies.tool_result_frame,
            self.inherited_deadline,
            &[
                Field::String("type", "tool_result"),
                Field::String("toolCallId", call_id),
                Field::String("toolName", tool_name),
                Field::Raw("input", input),
            ],
            &members,
        )?;
        self.finish_frame(document, raw_payload_bytes)
    }

    pub(crate) fn build_update(
        &self,
        content: &JsonDocument,
        details: RawCallbackPresence<'_>,
    ) -> Result<RawJsFrame, RawProtocolError> {
        self.ensure_document(content, self.policies.value)?;
        let mut raw_payload_bytes = root_len("JS update content", content)?;
        let mut fields = vec![Field::Raw("content", content)];
        if let RawCallbackPresence::Present(details) = details {
            self.ensure_document(details, self.policies.value)?;
            raw_payload_bytes = raw_payload_bytes
                .checked_add(root_len("JS update details", details)?)
                .ok_or(RawProtocolError::FrameSizeOverflow { frame: "JS update" })?;
            fields.push(Field::Raw("details", details));
        }
        let document = build_object(
            self.policies.aggregate_frame,
            self.inherited_deadline,
            &fields,
        )?;
        self.finish_frame(document, raw_payload_bytes)
    }

    pub(crate) fn build_snapshot_request(
        &self,
        generation_id: &str,
        hook: &str,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let fields = [
            Field::String("type", "snapshotHooks"),
            Field::String("generationId", generation_id),
            Field::String("hook", hook),
        ];
        self.ensure_overhead(&fields)?;
        let document = build_object(
            self.policies.aggregate_frame,
            self.inherited_deadline,
            &fields,
        )?;
        self.finish_frame(document, 0)
    }

    pub(crate) fn build_provider_hook(
        &self,
        context: &JsonDocument,
        payload: &JsonDocument,
    ) -> Result<RawJsFrame, RawProtocolError> {
        self.ensure_document(context, self.policies.context)?;
        self.ensure_document(payload, self.policies.value)?;
        let event = build_object(
            self.policies.aggregate_frame,
            self.inherited_deadline,
            &[
                Field::String("type", "before_provider_request"),
                Field::Raw("payload", payload),
            ],
        )?;
        self.ensure_overhead(&[
            Field::String("hook", "before_provider_request"),
            Field::Raw("context", context),
            Field::Null("event"),
        ])?;
        let document = build_object(
            self.policies.aggregate_frame,
            self.inherited_deadline,
            &[
                Field::String("hook", "before_provider_request"),
                Field::Raw("context", context),
                Field::Raw("event", &event),
            ],
        )?;
        self.finish_frame(document, root_len("JS provider payload", payload)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_invocation(
        &self,
        invocation_id: &str,
        generation_id: &str,
        callback_id: &str,
        kind: RawInvocationKind,
        frame_kind: RawInvocationFrameKind,
        payload: &RawJsFrame,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let frame_policy = self.policies.frame(frame_kind);
        self.ensure_frame_document("JS invocation payload", payload.document(), frame_policy)?;
        self.ensure_overhead(&[
            Field::String("invocationId", invocation_id),
            Field::String("generationId", generation_id),
            Field::String("callbackId", callback_id),
            Field::String("kind", kind.as_str()),
            Field::Null("payload"),
        ])?;
        let document = build_object(
            frame_policy,
            self.inherited_deadline,
            &[
                Field::String("invocationId", invocation_id),
                Field::String("generationId", generation_id),
                Field::String("callbackId", callback_id),
                Field::String("kind", kind.as_str()),
                Field::Raw("payload", payload.document()),
            ],
        )?;
        self.wrap_frame(document, payload)
    }

    pub(crate) fn build_invoke_operation(
        &self,
        invocation: &RawJsFrame,
        frame_kind: RawInvocationFrameKind,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let frame_policy = self.policies.frame(frame_kind);
        self.ensure_frame_document("JS invocation", invocation.document(), frame_policy)?;
        self.ensure_overhead(&[Field::String("type", "invoke"), Field::Null("invocation")])?;
        let document = build_object(
            frame_policy,
            self.inherited_deadline,
            &[
                Field::String("type", "invoke"),
                Field::Raw("invocation", invocation.document()),
            ],
        )?;
        self.wrap_frame(document, invocation)
    }

    pub(crate) fn encode_callback_result(
        &self,
        value: RawCallbackPresence<'_>,
    ) -> Result<RawJsFrame, RawProtocolError> {
        self.encode_callback_result_for_frame(value, RawInvocationFrameKind::Aggregate)
    }

    pub(crate) fn encode_callback_result_for_frame(
        &self,
        value: RawCallbackPresence<'_>,
        frame_kind: RawInvocationFrameKind,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let frame_policy = self.policies.frame(frame_kind);
        match value {
            RawCallbackPresence::Absent => {
                let document = build_object(frame_policy, self.inherited_deadline, &[])?;
                self.finish_frame(document, 0)
            }
            RawCallbackPresence::Present(value) => {
                self.ensure_document(value, self.policies.value)?;
                let document = build_object(
                    frame_policy,
                    self.inherited_deadline,
                    &[Field::Raw("value", value)],
                )?;
                self.finish_frame(document, root_len("JS callback value", value)?)
            }
        }
    }

    pub(crate) fn decode_callback_result(
        &self,
        bytes: Vec<u8>,
    ) -> Result<RawCallbackResult, RawProtocolError> {
        self.decode_callback_result_for_frame(bytes, RawInvocationFrameKind::Aggregate)
    }

    pub(crate) fn decode_callback_result_for_frame(
        &self,
        bytes: Vec<u8>,
        frame_kind: RawInvocationFrameKind,
    ) -> Result<RawCallbackResult, RawProtocolError> {
        let frame_policy = self.policies.frame(frame_kind);
        let frame = parse(bytes, frame_policy, self.inherited_deadline)?;
        let mut budget = JsonBudget::start(frame_policy, self.inherited_deadline)?;
        let mut cursor = frame.object(&mut budget)?;
        let mut members = Vec::new();
        while let Some(member) = cursor.next_member()? {
            members.push(member);
        }
        drop(cursor);

        if members.is_empty() {
            return Ok(RawCallbackResult::Absent);
        }
        if members.len() != 1 {
            let mut name_budget = JsonBudget::start(frame_policy, self.inherited_deadline)?;
            let value_members = members.iter().try_fold(0_u8, |count, member| {
                if member.name().eq_decoded("value", &mut name_budget)? {
                    count
                        .checked_add(1)
                        .ok_or(RawProtocolError::DuplicateCallbackValue)
                } else {
                    Ok(count)
                }
            })?;
            return if value_members > 1 {
                Err(RawProtocolError::DuplicateCallbackValue)
            } else {
                Err(RawProtocolError::InvalidCallbackResultShape)
            };
        }

        let member = members.pop().expect("one callback result member");
        let mut name_budget = JsonBudget::start(frame_policy, self.inherited_deadline)?;
        if !member.name().eq_decoded("value", &mut name_budget)? {
            return Err(RawProtocolError::InvalidCallbackResultShape);
        }
        Ok(RawCallbackResult::Present(
            self.parse_value(member.value().as_bytes().to_vec())?,
        ))
    }

    pub(crate) fn dispatch_callback_result<T>(
        &self,
        bytes: Vec<u8>,
        dispatch: impl FnOnce(RawCallbackResult) -> T,
    ) -> Result<T, RawProtocolError> {
        let result = self.decode_callback_result(bytes)?;
        Ok(dispatch(result))
    }

    fn finish_frame(
        &self,
        document: JsonDocument,
        raw_payload_bytes: u64,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let total = root_len("JS raw frame", &document)?;
        let overhead_bytes =
            total
                .checked_sub(raw_payload_bytes)
                .ok_or(RawProtocolError::FrameSizeOverflow {
                    frame: "JS raw frame overhead",
                })?;
        self.ensure_cumulative_overhead(overhead_bytes)?;
        Ok(RawJsFrame {
            document,
            overhead_bytes,
        })
    }

    fn wrap_frame(
        &self,
        document: JsonDocument,
        nested: &RawJsFrame,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let total = root_len("JS wrapped frame", &document)?;
        let nested_bytes = root_len("JS nested frame", nested.document())?;
        let local_overhead =
            total
                .checked_sub(nested_bytes)
                .ok_or(RawProtocolError::FrameSizeOverflow {
                    frame: "JS wrapped frame overhead",
                })?;
        let overhead_bytes = nested.overhead_bytes.checked_add(local_overhead).ok_or(
            RawProtocolError::FrameSizeOverflow {
                frame: "JS cumulative frame overhead",
            },
        )?;
        self.ensure_cumulative_overhead(overhead_bytes)?;
        Ok(RawJsFrame {
            document,
            overhead_bytes,
        })
    }

    fn ensure_cumulative_overhead(&self, actual: u64) -> Result<(), RawProtocolError> {
        let limit = self.policies.overhead.max_output_bytes;
        if actual > limit {
            return Err(RawProtocolError::FrameLimit {
                frame: self.policies.overhead.name,
                actual,
                limit,
            });
        }
        Ok(())
    }

    fn ensure_overhead(&self, fields: &[Field<'_>]) -> Result<(), RawProtocolError> {
        build_object(self.policies.overhead, self.inherited_deadline, fields)?;
        Ok(())
    }

    fn ensure_document(
        &self,
        document: &JsonDocument,
        policy: &'static JsonPolicy,
    ) -> Result<(), RawProtocolError> {
        let actual = document_len("JS raw value", document)?;
        if actual > policy.max_input_bytes {
            return Err(RawProtocolError::ValueLimit {
                actual,
                limit: policy.max_input_bytes,
            });
        }
        Ok(())
    }

    fn ensure_frame_document(
        &self,
        frame: &'static str,
        value: &JsonDocument,
        policy: &'static JsonPolicy,
    ) -> Result<(), RawProtocolError> {
        let actual = document_len(frame, value)?;
        if actual > policy.max_output_bytes {
            return Err(RawProtocolError::FrameLimit {
                frame,
                actual,
                limit: policy.max_output_bytes,
            });
        }
        Ok(())
    }
}

fn document_len(frame: &'static str, document: &JsonDocument) -> Result<u64, RawProtocolError> {
    u64::try_from(document.byte_len()).map_err(|_| RawProtocolError::FrameSizeOverflow { frame })
}

fn root_len(frame: &'static str, document: &JsonDocument) -> Result<u64, RawProtocolError> {
    u64::try_from(document.as_value_bytes().len())
        .map_err(|_| RawProtocolError::FrameSizeOverflow { frame })
}

fn parse(
    bytes: Vec<u8>,
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
) -> Result<JsonDocument, RawProtocolError> {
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
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
    fields: &[Field<'_>],
) -> Result<JsonDocument, RawProtocolError> {
    build_object_with_members(policy, inherited_deadline, fields, &[])
}

fn build_object_with_members(
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
    fields: &[Field<'_>],
    raw_members: &[JsonMember<'_>],
) -> Result<JsonDocument, RawProtocolError> {
    // One authoritative writer pass meters escaping and raw copies, inherits
    // the caller deadline, and publishes only after the complete frame fits.
    let budget = JsonBudget::start(policy, inherited_deadline)?;
    let mut writer = JsonWriter::new(budget);
    writer.begin_object()?;
    for field in fields {
        match field {
            Field::String(name, value) => {
                writer.member_name(name)?;
                writer.string(value)?;
            }
            Field::Raw(name, value) => {
                writer.member_name(name)?;
                writer.raw_value(value.root())?;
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
