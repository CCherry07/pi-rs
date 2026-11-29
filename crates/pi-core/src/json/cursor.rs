use std::ops::Range;

use super::fragment::JsonFragment;
use super::{
    JsonBudget, JsonDocument, JsonError, JsonErrorKind, JsonKind, JsonMember, JsonStringRef,
};

const DEADLINE_CHECK_INTERVAL: usize = 4 * 1024;

/// Backend-neutral iterative traversal event.
#[derive(Debug)]
pub enum JsonCursorEvent<'doc> {
    /// Start of an array.
    StartArray,
    /// End of an array.
    EndArray,
    /// Start of an object.
    StartObject,
    /// One exact object-name token.
    ObjectName(JsonStringRef<'doc>),
    /// End of an object.
    EndObject,
    /// One scalar value.
    Scalar(JsonFragment<'doc>),
}

#[derive(Clone, Debug)]
enum EventDescriptor {
    StartArray,
    EndArray,
    StartObject,
    ObjectName(Range<usize>),
    EndObject,
    Scalar { range: Range<usize>, kind: JsonKind },
}

/// Iterative event cursor over one validated document.
pub struct JsonCursor<'doc> {
    document: &'doc JsonDocument,
    budget: &'doc mut JsonBudget,
    events: Vec<EventDescriptor>,
    next: usize,
}

impl<'doc> JsonCursor<'doc> {
    /// Returns the next traversal event.
    pub fn next_event(&mut self) -> Result<Option<JsonCursorEvent<'doc>>, JsonError> {
        let Some(descriptor) = self.events.get(self.next).cloned() else {
            return Ok(None);
        };
        self.charge_event()?;
        self.next += 1;
        Ok(Some(self.materialize(descriptor)))
    }

    /// Skips exactly one value at the current cursor position.
    pub fn skip_value(&mut self) -> Result<(), JsonError> {
        if matches!(
            self.events.get(self.next),
            Some(EventDescriptor::ObjectName(_))
        ) {
            self.charge_event()?;
            self.next += 1;
        }
        let Some(first) = self.events.get(self.next) else {
            return Ok(());
        };
        match first {
            EventDescriptor::Scalar { .. } => {
                self.charge_event()?;
                self.next += 1;
                Ok(())
            }
            EventDescriptor::StartArray | EventDescriptor::StartObject => {
                let mut depth = 0_usize;
                loop {
                    let descriptor = self
                        .events
                        .get(self.next)
                        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
                    match descriptor {
                        EventDescriptor::StartArray | EventDescriptor::StartObject => depth += 1,
                        EventDescriptor::EndArray | EventDescriptor::EndObject => {
                            depth = depth
                                .checked_sub(1)
                                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
                        }
                        EventDescriptor::ObjectName(_) | EventDescriptor::Scalar { .. } => {}
                    }
                    self.charge_event()?;
                    self.next += 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
            }
            EventDescriptor::EndArray
            | EventDescriptor::EndObject
            | EventDescriptor::ObjectName(_) => {
                Err(JsonError::new(JsonErrorKind::InvalidRange, None))
            }
        }
    }

    fn materialize(&self, descriptor: EventDescriptor) -> JsonCursorEvent<'doc> {
        match descriptor {
            EventDescriptor::StartArray => JsonCursorEvent::StartArray,
            EventDescriptor::EndArray => JsonCursorEvent::EndArray,
            EventDescriptor::StartObject => JsonCursorEvent::StartObject,
            EventDescriptor::ObjectName(range) => {
                JsonCursorEvent::ObjectName(JsonStringRef::new(self.document, range))
            }
            EventDescriptor::EndObject => JsonCursorEvent::EndObject,
            EventDescriptor::Scalar { range, kind } => {
                JsonCursorEvent::Scalar(JsonFragment::new(self.document, range, kind))
            }
        }
    }

    fn charge_event(&mut self) -> Result<(), JsonError> {
        self.budget.charge_work(1)?;
        self.budget.checkpoint()
    }
}

/// Iterative convenience cursor over immediate object members.
pub struct JsonObjectCursor<'doc> {
    document: &'doc JsonDocument,
    budget: &'doc mut JsonBudget,
    members: Vec<MemberDescriptor>,
    next: usize,
}

impl<'doc> JsonObjectCursor<'doc> {
    /// Returns the next object member occurrence.
    pub fn next_member(&mut self) -> Result<Option<JsonMember<'doc>>, JsonError> {
        let Some(member) = self.members.get(self.next).cloned() else {
            return Ok(None);
        };
        self.budget.charge_work(1)?;
        self.budget.checkpoint()?;
        self.next += 1;
        Ok(Some(JsonMember::new(
            self.document,
            member.name_range,
            member.value_range,
            member.member_range,
            member.value_kind,
        )))
    }

    /// Returns the next immediate member with its name decoded under the
    /// cursor's existing operation budget.
    pub fn next_decoded_member(
        &mut self,
    ) -> Result<Option<(String, JsonFragment<'doc>)>, JsonError> {
        let Some(member) = self.next_member()? else {
            return Ok(None);
        };
        let name = member.name().copy_decoded(self.budget)?;
        Ok(Some((name, member.value())))
    }
}

/// Iterative convenience cursor over immediate array elements.
pub struct JsonArrayCursor<'doc> {
    document: &'doc JsonDocument,
    budget: &'doc mut JsonBudget,
    elements: Vec<ElementDescriptor>,
    next: usize,
}

impl<'doc> JsonArrayCursor<'doc> {
    /// Returns the next immediate array element.
    pub fn next_element(&mut self) -> Result<Option<JsonFragment<'doc>>, JsonError> {
        let Some(element) = self.elements.get(self.next).cloned() else {
            return Ok(None);
        };
        self.budget.charge_work(1)?;
        self.budget.checkpoint()?;
        self.next += 1;
        Ok(Some(JsonFragment::new(
            self.document,
            element.value_range,
            element.value_kind,
        )))
    }
}

impl JsonDocument {
    /// Returns the validated root value.
    pub fn root(&self) -> JsonFragment<'_> {
        JsonFragment::new(self, self.value_range(), self.root_kind())
    }

    /// Creates an iterative event cursor.
    pub fn cursor<'a>(&'a self, budget: &'a mut JsonBudget) -> Result<JsonCursor<'a>, JsonError> {
        let events = collect_events(self, self.value_range(), budget)?;
        Ok(JsonCursor {
            document: self,
            budget,
            events,
            next: 0,
        })
    }

    /// Creates an immediate-member cursor for an object root.
    pub fn object<'a>(
        &'a self,
        budget: &'a mut JsonBudget,
    ) -> Result<JsonObjectCursor<'a>, JsonError> {
        if self.root_kind() != JsonKind::Object {
            return Err(type_mismatch(JsonKind::Object, self.root_kind()));
        }
        let members = collect_object_members(self, self.value_range(), budget)?;
        Ok(JsonObjectCursor {
            document: self,
            budget,
            members,
            next: 0,
        })
    }

    /// Creates an immediate-element cursor for an array root.
    pub fn array<'a>(
        &'a self,
        budget: &'a mut JsonBudget,
    ) -> Result<JsonArrayCursor<'a>, JsonError> {
        if self.root_kind() != JsonKind::Array {
            return Err(type_mismatch(JsonKind::Array, self.root_kind()));
        }
        let elements = collect_array_elements(self, self.value_range(), budget)?;
        Ok(JsonArrayCursor {
            document: self,
            budget,
            elements,
            next: 0,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MemberDescriptor {
    pub(crate) name_range: Range<usize>,
    pub(crate) value_range: Range<usize>,
    pub(crate) member_range: Range<usize>,
    pub(crate) value_kind: JsonKind,
}

#[derive(Clone, Debug)]
pub(crate) struct ElementDescriptor {
    pub(crate) value_range: Range<usize>,
    pub(crate) item_range: Range<usize>,
    pub(crate) value_kind: JsonKind,
}

pub(crate) fn collect_object_members(
    document: &JsonDocument,
    range: Range<usize>,
    budget: &mut JsonBudget,
) -> Result<Vec<MemberDescriptor>, JsonError> {
    let mut scanner = Scanner::new(document.source_bytes(), range.clone(), budget)?;
    if scanner.advance()? != b'{' {
        return Err(type_mismatch(
            JsonKind::Object,
            kind_at(document.source_bytes(), range.start)?,
        ));
    }
    let mut members = Vec::new();
    let mut member_start = scanner.position();
    loop {
        scanner.skip_whitespace()?;
        if scanner.peek() == Some(b'}') {
            scanner.advance()?;
            scanner.finish()?;
            return Ok(members);
        }

        let name_range = scanner.scan_string()?;
        scanner.skip_whitespace()?;
        if scanner.advance()? != b':' {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        scanner.skip_whitespace()?;
        let (value_range, value_kind) = scanner.scan_complete_value()?;
        scanner.skip_whitespace()?;
        let member_end = scanner.position();
        members.push(MemberDescriptor {
            name_range,
            value_range,
            member_range: member_start..member_end,
            value_kind,
        });

        match scanner.peek() {
            Some(b',') => {
                scanner.advance()?;
                member_start = scanner.position();
            }
            Some(b'}') => {
                scanner.advance()?;
                scanner.finish()?;
                return Ok(members);
            }
            _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
        }
    }
}

pub(crate) fn collect_array_elements(
    document: &JsonDocument,
    range: Range<usize>,
    budget: &mut JsonBudget,
) -> Result<Vec<ElementDescriptor>, JsonError> {
    let mut scanner = Scanner::new(document.source_bytes(), range.clone(), budget)?;
    if scanner.advance()? != b'[' {
        return Err(type_mismatch(
            JsonKind::Array,
            kind_at(document.source_bytes(), range.start)?,
        ));
    }
    let mut elements = Vec::new();
    let mut item_start = scanner.position();
    loop {
        scanner.skip_whitespace()?;
        if scanner.peek() == Some(b']') {
            scanner.advance()?;
            scanner.finish()?;
            return Ok(elements);
        }
        let (value_range, value_kind) = scanner.scan_complete_value()?;
        scanner.skip_whitespace()?;
        let item_end = scanner.position();
        elements.push(ElementDescriptor {
            value_range,
            item_range: item_start..item_end,
            value_kind,
        });
        match scanner.peek() {
            Some(b',') => {
                scanner.advance()?;
                item_start = scanner.position();
            }
            Some(b']') => {
                scanner.advance()?;
                scanner.finish()?;
                return Ok(elements);
            }
            _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
        }
    }
}

fn collect_events(
    document: &JsonDocument,
    range: Range<usize>,
    budget: &mut JsonBudget,
) -> Result<Vec<EventDescriptor>, JsonError> {
    let mut scanner = Scanner::new(document.source_bytes(), range, budget)?;
    let mut events = Vec::new();
    let mut stack = Vec::new();
    scanner.skip_whitespace()?;
    start_value(&mut scanner, &mut stack, &mut events)?;

    while let Some(state) = stack.last().map(|frame| frame.state) {
        match state {
            FrameState::ArrayValueOrEnd => {
                scanner.skip_whitespace()?;
                if scanner.peek() == Some(b']') {
                    scanner.advance()?;
                    events.push(EventDescriptor::EndArray);
                    stack.pop();
                } else {
                    stack.last_mut().expect("frame exists").state = FrameState::ArrayCommaOrEnd;
                    start_value(&mut scanner, &mut stack, &mut events)?;
                }
            }
            FrameState::ArrayCommaOrEnd => {
                scanner.skip_whitespace()?;
                match scanner.advance()? {
                    b',' => {
                        stack.last_mut().expect("frame exists").state = FrameState::ArrayValueOrEnd;
                    }
                    b']' => {
                        events.push(EventDescriptor::EndArray);
                        stack.pop();
                    }
                    _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
                }
            }
            FrameState::ObjectNameOrEnd => {
                scanner.skip_whitespace()?;
                if scanner.peek() == Some(b'}') {
                    scanner.advance()?;
                    events.push(EventDescriptor::EndObject);
                    stack.pop();
                } else {
                    let name = scanner.scan_string()?;
                    events.push(EventDescriptor::ObjectName(name));
                    stack.last_mut().expect("frame exists").state = FrameState::ObjectColon;
                }
            }
            FrameState::ObjectColon => {
                scanner.skip_whitespace()?;
                if scanner.advance()? != b':' {
                    return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
                }
                stack.last_mut().expect("frame exists").state = FrameState::ObjectValue;
            }
            FrameState::ObjectValue => {
                scanner.skip_whitespace()?;
                stack.last_mut().expect("frame exists").state = FrameState::ObjectCommaOrEnd;
                start_value(&mut scanner, &mut stack, &mut events)?;
            }
            FrameState::ObjectCommaOrEnd => {
                scanner.skip_whitespace()?;
                match scanner.advance()? {
                    b',' => {
                        stack.last_mut().expect("frame exists").state = FrameState::ObjectNameOrEnd;
                    }
                    b'}' => {
                        events.push(EventDescriptor::EndObject);
                        stack.pop();
                    }
                    _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
                }
            }
        }
    }
    scanner.skip_whitespace()?;
    scanner.finish()?;
    Ok(events)
}

fn start_value(
    scanner: &mut Scanner<'_, '_>,
    stack: &mut Vec<Frame>,
    events: &mut Vec<EventDescriptor>,
) -> Result<(), JsonError> {
    scanner.skip_whitespace()?;
    let start = scanner.position();
    match scanner
        .peek()
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?
    {
        b'[' => {
            scanner.advance()?;
            events.push(EventDescriptor::StartArray);
            stack.push(Frame {
                state: FrameState::ArrayValueOrEnd,
            });
        }
        b'{' => {
            scanner.advance()?;
            events.push(EventDescriptor::StartObject);
            stack.push(Frame {
                state: FrameState::ObjectNameOrEnd,
            });
        }
        b'"' => {
            let range = scanner.scan_string()?;
            events.push(EventDescriptor::Scalar {
                range,
                kind: JsonKind::String,
            });
        }
        byte => {
            let kind = kind_from_first(byte)?;
            scanner.scan_scalar_tail()?;
            events.push(EventDescriptor::Scalar {
                range: start..scanner.position(),
                kind,
            });
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Frame {
    state: FrameState,
}

#[derive(Clone, Copy)]
enum FrameState {
    ArrayValueOrEnd,
    ArrayCommaOrEnd,
    ObjectNameOrEnd,
    ObjectColon,
    ObjectValue,
    ObjectCommaOrEnd,
}

struct Scanner<'bytes, 'budget> {
    bytes: &'bytes [u8],
    position: usize,
    end: usize,
    since_checkpoint: usize,
    budget: &'budget mut JsonBudget,
}

impl<'bytes, 'budget> Scanner<'bytes, 'budget> {
    fn new(
        bytes: &'bytes [u8],
        range: Range<usize>,
        budget: &'budget mut JsonBudget,
    ) -> Result<Self, JsonError> {
        if range.start > range.end || range.end > bytes.len() {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        budget.checkpoint()?;
        Ok(Self {
            bytes,
            position: range.start,
            end: range.end,
            since_checkpoint: 0,
            budget,
        })
    }

    fn position(&self) -> usize {
        self.position
    }

    fn peek(&self) -> Option<u8> {
        self.bytes
            .get(self.position)
            .copied()
            .filter(|_| self.position < self.end)
    }

    fn advance(&mut self) -> Result<u8, JsonError> {
        let byte = self
            .peek()
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        self.budget.charge_work(1)?;
        self.position += 1;
        self.since_checkpoint += 1;
        if self.since_checkpoint >= DEADLINE_CHECK_INTERVAL {
            self.budget.checkpoint()?;
            self.since_checkpoint = 0;
        }
        Ok(byte)
    }

    fn skip_whitespace(&mut self) -> Result<(), JsonError> {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.advance()?;
        }
        Ok(())
    }

    fn scan_string(&mut self) -> Result<Range<usize>, JsonError> {
        let start = self.position;
        if self.advance()? != b'"' {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        let mut escaped = false;
        loop {
            let byte = self.advance()?;
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                return Ok(start..self.position);
            }
        }
    }

    fn scan_scalar_tail(&mut self) -> Result<(), JsonError> {
        while let Some(byte) = self.peek() {
            if matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}') {
                break;
            }
            self.advance()?;
        }
        Ok(())
    }

    fn scan_complete_value(&mut self) -> Result<(Range<usize>, JsonKind), JsonError> {
        let start = self.position;
        let first = self
            .peek()
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        let kind = kind_from_first(first)?;
        match first {
            b'"' => {
                self.scan_string()?;
            }
            b'[' | b'{' => {
                let mut closers = Vec::new();
                closers.push(if self.advance()? == b'[' { b']' } else { b'}' });
                while let Some(expected) = closers.last().copied() {
                    match self
                        .peek()
                        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?
                    {
                        b'"' => {
                            self.scan_string()?;
                        }
                        b'[' => {
                            self.advance()?;
                            closers.push(b']');
                        }
                        b'{' => {
                            self.advance()?;
                            closers.push(b'}');
                        }
                        byte if byte == expected => {
                            self.advance()?;
                            closers.pop();
                        }
                        _ => {
                            self.advance()?;
                        }
                    }
                }
            }
            _ => self.scan_scalar_tail()?,
        }
        Ok((start..self.position, kind))
    }

    fn finish(&mut self) -> Result<(), JsonError> {
        if self.position != self.end {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        self.budget.checkpoint()
    }
}

fn kind_at(bytes: &[u8], start: usize) -> Result<JsonKind, JsonError> {
    let first = bytes
        .get(start)
        .copied()
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
    kind_from_first(first)
}

fn kind_from_first(first: u8) -> Result<JsonKind, JsonError> {
    match first {
        b'n' => Ok(JsonKind::Null),
        b't' | b'f' => Ok(JsonKind::Bool),
        b'-' | b'0'..=b'9' => Ok(JsonKind::Number),
        b'"' => Ok(JsonKind::String),
        b'[' => Ok(JsonKind::Array),
        b'{' => Ok(JsonKind::Object),
        _ => Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
    }
}

fn type_mismatch(expected: JsonKind, actual: JsonKind) -> JsonError {
    JsonError::new(JsonErrorKind::TypeMismatch { expected, actual }, None)
}
