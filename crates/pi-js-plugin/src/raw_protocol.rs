use std::fmt::{Debug, Formatter};
use std::sync::Arc;

use pi_core::json::{JsonError, parse_raw_value};
use serde_json::value::RawValue;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawInvocationFrameKind {
    Aggregate,
    SingleInput,
    ToolResult,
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
    Present(&'a RawValue),
}

pub(crate) enum RawCallbackResult {
    Absent,
    Present(Arc<RawValue>),
}

impl Debug for RawCallbackResult {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => formatter.write_str("Absent"),
            Self::Present(value) => formatter
                .debug_tuple("Present")
                .field(&value.get().len())
                .finish(),
        }
    }
}

pub(crate) struct RawJsFrame {
    document: Arc<RawValue>,
}

impl RawJsFrame {
    pub(crate) fn as_value_bytes(&self) -> &[u8] {
        self.document.get().as_bytes()
    }

    pub(crate) fn as_document_bytes(&self) -> &[u8] {
        self.document.get().as_bytes()
    }

    pub(crate) fn byte_len(&self) -> usize {
        self.document.get().len()
    }

    fn document(&self) -> &RawValue {
        &self.document
    }
}

impl Debug for RawJsFrame {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RawJsFrame")
            .field("bytes", &self.document.get().len())
            .finish()
    }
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
    #[error("callback result contains more than one value member")]
    DuplicateCallbackValue,
    #[error("callback result must be exactly an empty object or one value member")]
    InvalidCallbackResultShape,
    #[error("{frame} must be a JSON object")]
    ExpectedObject { frame: &'static str },
}

pub(crate) struct RawJsProtocol;

impl RawJsProtocol {
    pub(crate) const fn standard() -> Self {
        Self
    }

    pub(crate) fn parse_argument(&self, bytes: Vec<u8>) -> Result<Arc<RawValue>, RawProtocolError> {
        parse(bytes)
    }

    pub(crate) fn parse_value(&self, bytes: Vec<u8>) -> Result<Arc<RawValue>, RawProtocolError> {
        parse(bytes)
    }

    pub(crate) fn parse_result_envelope(
        &self,
        bytes: Vec<u8>,
    ) -> Result<Arc<RawValue>, RawProtocolError> {
        parse(bytes)
    }

    pub(crate) fn parse_context(&self, bytes: Vec<u8>) -> Result<Arc<RawValue>, RawProtocolError> {
        parse(bytes)
    }

    pub(crate) fn build_prepare_payload(
        &self,
        input: &RawValue,
        context: &RawValue,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let document = build_object(&[Field::Raw("input", input), Field::Raw("context", context)])?;
        Ok(RawJsFrame { document })
    }

    pub(crate) fn build_execute_payload(
        &self,
        context: &RawValue,
        input: &RawValue,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let document = build_object(&[Field::Raw("context", context), Field::Raw("input", input)])?;
        Ok(RawJsFrame { document })
    }

    pub(crate) fn build_tool_call_event(
        &self,
        call_id: &str,
        tool_name: &str,
        input: &RawValue,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let document = build_object(&[
            Field::String("type", "tool_call"),
            Field::String("toolCallId", call_id),
            Field::String("toolName", tool_name),
            Field::Raw("input", input),
        ])?;
        Ok(RawJsFrame { document })
    }

    pub(crate) fn build_tool_result_event(
        &self,
        call_id: &str,
        tool_name: &str,
        input: &RawValue,
        result: &RawValue,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let members = object_members(result, "JS tool-result envelope")?;
        let document = build_object_with_members(
            &[
                Field::String("type", "tool_result"),
                Field::String("toolCallId", call_id),
                Field::String("toolName", tool_name),
                Field::Raw("input", input),
            ],
            &members,
        )?;
        Ok(RawJsFrame { document })
    }

    pub(crate) fn build_update(
        &self,
        content: &RawValue,
        details: RawCallbackPresence<'_>,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let mut fields = vec![Field::Raw("content", content)];
        if let RawCallbackPresence::Present(details) = details {
            fields.push(Field::Raw("details", details));
        }
        let document = build_object(&fields)?;
        Ok(RawJsFrame { document })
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
        let document = build_object(&fields)?;
        Ok(RawJsFrame { document })
    }

    pub(crate) fn build_provider_hook(
        &self,
        context: &RawValue,
        payload: &RawValue,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let event = build_object(&[
            Field::String("type", "before_provider_request"),
            Field::Raw("payload", payload),
        ])?;
        let document = build_object(&[
            Field::String("hook", "before_provider_request"),
            Field::Raw("context", context),
            Field::Raw("event", &event),
        ])?;
        Ok(RawJsFrame { document })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_invocation(
        &self,
        invocation_id: &str,
        generation_id: &str,
        callback_id: &str,
        kind: RawInvocationKind,
        _frame_kind: RawInvocationFrameKind,
        payload: &RawJsFrame,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let document = build_object(&[
            Field::String("invocationId", invocation_id),
            Field::String("generationId", generation_id),
            Field::String("callbackId", callback_id),
            Field::String("kind", kind.as_str()),
            Field::Raw("payload", payload.document()),
        ])?;
        Ok(RawJsFrame { document })
    }

    pub(crate) fn build_invoke_operation(
        &self,
        invocation: &RawJsFrame,
        _frame_kind: RawInvocationFrameKind,
    ) -> Result<RawJsFrame, RawProtocolError> {
        let document = build_object(&[
            Field::String("type", "invoke"),
            Field::Raw("invocation", invocation.document()),
        ])?;
        Ok(RawJsFrame { document })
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
        _frame_kind: RawInvocationFrameKind,
    ) -> Result<RawJsFrame, RawProtocolError> {
        match value {
            RawCallbackPresence::Absent => {
                let document = build_object(&[])?;
                Ok(RawJsFrame { document })
            }
            RawCallbackPresence::Present(value) => {
                let document = build_object(&[Field::Raw("value", value)])?;
                Ok(RawJsFrame { document })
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
        _frame_kind: RawInvocationFrameKind,
    ) -> Result<RawCallbackResult, RawProtocolError> {
        let frame = parse(bytes)?;
        let mut members = object_members(&frame, "JS callback result")?;

        if members.is_empty() {
            return Ok(RawCallbackResult::Absent);
        }
        if members.len() != 1 {
            let value_members = members.iter().try_fold(0_u8, |count, member| {
                if member.name == "value" {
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
        if member.name != "value" {
            return Err(RawProtocolError::InvalidCallbackResultShape);
        }
        Ok(RawCallbackResult::Present(
            self.parse_value(member.value.to_vec())?,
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
}

fn parse(bytes: Vec<u8>) -> Result<Arc<RawValue>, RawProtocolError> {
    Ok(parse_raw_value(&bytes)?)
}

#[derive(Clone, Copy)]
enum Field<'a> {
    String(&'static str, &'a str),
    Raw(&'static str, &'a RawValue),
}

fn build_object(fields: &[Field<'_>]) -> Result<Arc<RawValue>, RawProtocolError> {
    build_object_with_members(fields, &[])
}

fn build_object_with_members(
    fields: &[Field<'_>],
    raw_members: &[RawMember<'_>],
) -> Result<Arc<RawValue>, RawProtocolError> {
    let mut bytes = Vec::new();
    bytes.push(b'{');
    let mut has_member = false;
    for field in fields {
        if has_member {
            bytes.push(b',');
        }
        has_member = true;
        match field {
            Field::String(name, value) => {
                serde_json::to_writer(&mut bytes, name)
                    .expect("writing JSON to memory cannot fail");
                bytes.push(b':');
                serde_json::to_writer(&mut bytes, value)
                    .expect("writing JSON to memory cannot fail");
            }
            Field::Raw(name, value) => {
                serde_json::to_writer(&mut bytes, name)
                    .expect("writing JSON to memory cannot fail");
                bytes.push(b':');
                bytes.extend_from_slice(value.get().as_bytes());
            }
        }
    }
    for member in raw_members {
        if has_member {
            bytes.push(b',');
        }
        has_member = true;
        bytes.extend_from_slice(member.bytes);
    }
    bytes.push(b'}');
    Ok(parse_raw_value(&bytes)?)
}

struct RawMember<'a> {
    name: String,
    bytes: &'a [u8],
    value: &'a [u8],
}

fn object_members<'a>(
    document: &'a RawValue,
    frame: &'static str,
) -> Result<Vec<RawMember<'a>>, RawProtocolError> {
    let bytes = document.get().as_bytes();
    if bytes.first() != Some(&b'{') {
        return Err(RawProtocolError::ExpectedObject { frame });
    }
    let mut index = 1;
    let mut members = Vec::new();
    loop {
        skip_whitespace(bytes, &mut index);
        if bytes.get(index) == Some(&b'}') {
            return Ok(members);
        }
        let member_start = index;
        let name_end = scan_string(bytes, index);
        let name: String = serde_json::from_slice(&bytes[index..name_end])
            .expect("validated JSON object keys are strings");
        index = name_end;
        skip_whitespace(bytes, &mut index);
        debug_assert_eq!(bytes.get(index), Some(&b':'));
        index += 1;
        skip_whitespace(bytes, &mut index);
        let value_start = index;
        index = scan_value(bytes, index);
        let value_end = index;
        members.push(RawMember {
            name,
            bytes: &bytes[member_start..value_end],
            value: &bytes[value_start..value_end],
        });
        skip_whitespace(bytes, &mut index);
        match bytes.get(index) {
            Some(b',') => index += 1,
            Some(b'}') => return Ok(members),
            _ => unreachable!("validated JSON object has a member separator"),
        }
    }
}

fn skip_whitespace(bytes: &[u8], index: &mut usize) {
    while matches!(bytes.get(*index), Some(b' ' | b'\n' | b'\r' | b'\t')) {
        *index += 1;
    }
}

fn scan_string(bytes: &[u8], mut index: usize) -> usize {
    debug_assert_eq!(bytes.get(index), Some(&b'"'));
    index += 1;
    while let Some(byte) = bytes.get(index) {
        match byte {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    unreachable!("validated JSON string terminates")
}

fn scan_value(bytes: &[u8], mut index: usize) -> usize {
    match bytes.get(index) {
        Some(b'"') => scan_string(bytes, index),
        Some(b'{' | b'[') => {
            let mut depth = 0_u64;
            while let Some(byte) = bytes.get(index) {
                match byte {
                    b'"' => index = scan_string(bytes, index),
                    b'{' | b'[' => {
                        depth += 1;
                        index += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        index += 1;
                        if depth == 0 {
                            return index;
                        }
                    }
                    _ => index += 1,
                }
            }
            unreachable!("validated composite JSON value terminates")
        }
        Some(_) => {
            while !matches!(
                bytes.get(index),
                None | Some(b',' | b'}' | b' ' | b'\n' | b'\r' | b'\t')
            ) {
                index += 1;
            }
            index
        }
        None => unreachable!("validated JSON value is present"),
    }
}
