use super::{
    JsonBudget, JsonBuffer, JsonDocument, JsonError, JsonErrorKind, JsonFragment, JsonKind,
    JsonMember, JsonSyntaxCode,
};

const DEADLINE_CHECK_INTERVAL: usize = 4 * 1024;

/// Iterative JSON builder which publishes only complete validated output.
pub struct JsonWriter {
    budget: JsonBudget,
    output: Vec<u8>,
    stack: Vec<Frame>,
    root_kind: Option<JsonKind>,
    poisoned: Option<JsonError>,
}

impl JsonWriter {
    /// Starts an empty writer under the supplied operation budget.
    pub fn new(budget: JsonBudget) -> Self {
        Self {
            budget,
            output: Vec::new(),
            stack: Vec::new(),
            root_kind: None,
            poisoned: None,
        }
    }

    /// Begins an object value.
    pub fn begin_object(&mut self) -> Result<(), JsonError> {
        self.begin_container(
            JsonKind::Object,
            b'{',
            Frame::Object {
                members: 0,
                expecting_name: true,
            },
        )
    }

    /// Ends the current object value.
    pub fn end_object(&mut self) -> Result<(), JsonError> {
        self.ensure_active()?;
        match self.stack.last() {
            Some(Frame::Object {
                expecting_name: true,
                ..
            }) => {}
            _ => return self.fail(JsonError::new(JsonErrorKind::InvalidWriterState, None)),
        }
        self.append(b"}")?;
        self.stack.pop();
        Ok(())
    }

    /// Begins an array value.
    pub fn begin_array(&mut self) -> Result<(), JsonError> {
        self.begin_container(JsonKind::Array, b'[', Frame::Array { elements: 0 })
    }

    /// Ends the current array value.
    pub fn end_array(&mut self) -> Result<(), JsonError> {
        self.ensure_active()?;
        if !matches!(self.stack.last(), Some(Frame::Array { .. })) {
            return self.fail(JsonError::new(JsonErrorKind::InvalidWriterState, None));
        }
        self.append(b"]")?;
        self.stack.pop();
        Ok(())
    }

    /// Writes the next object member name.
    pub fn member_name(&mut self, name: &str) -> Result<(), JsonError> {
        self.ensure_active()?;
        let members = match self.stack.last() {
            Some(Frame::Object {
                members,
                expecting_name: true,
            }) => *members,
            _ => return self.fail(JsonError::new(JsonErrorKind::InvalidWriterState, None)),
        };
        let leading = if members > 0 { b",".as_slice() } else { b"" };
        let encoded = match encode_json_string(name, leading, b":", &mut self.budget) {
            Ok(encoded) => encoded,
            Err(error) => return self.fail(error),
        };
        self.append_pre_admitted(&encoded)?;
        if let Some(Frame::Object { expecting_name, .. }) = self.stack.last_mut() {
            *expecting_name = false;
        }
        Ok(())
    }

    /// Writes JSON `null`.
    pub fn null(&mut self) -> Result<(), JsonError> {
        self.scalar(JsonKind::Null, b"null")
    }

    /// Writes a JSON boolean.
    pub fn bool(&mut self, value: bool) -> Result<(), JsonError> {
        self.scalar(JsonKind::Bool, if value { b"true" } else { b"false" })
    }

    /// Writes and escapes a JSON string.
    pub fn string(&mut self, value: &str) -> Result<(), JsonError> {
        self.ensure_active()?;
        let encoded = match encode_json_string(value, b"", b"", &mut self.budget) {
            Ok(encoded) => encoded,
            Err(error) => return self.fail(error),
        };
        self.prepare_value(JsonKind::String)?;
        self.append_pre_admitted(&encoded)
    }

    /// Writes an already-lexical JSON number after validating its exact lexeme.
    pub fn number_lexeme(&mut self, value: &str) -> Result<(), JsonError> {
        self.ensure_active()?;
        if !is_valid_number_lexeme(value.as_bytes()) {
            return self.fail(JsonError::new(
                JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
                None,
            ));
        }
        self.prepare_value(JsonKind::Number)?;
        self.append(value.as_bytes())
    }

    /// Copies a previously validated raw value exactly.
    pub fn raw_value(&mut self, value: JsonFragment<'_>) -> Result<(), JsonError> {
        self.ensure_active()?;
        self.prepare_value(value.kind())?;
        self.append(value.as_bytes())
    }

    /// Projects an existing Serde JSON value without recursive traversal.
    ///
    /// This is intentionally one-way: raw documents never materialize as a
    /// `serde_json::Value`. Provider compatibility adapters use it to preserve
    /// the current map order and scalar spelling while charging one raw-output
    /// operation before publication.
    pub fn serde_value(&mut self, value: &serde_json::Value) -> Result<(), JsonError> {
        let mut actions = vec![SerdeValueAction::Value(value)];
        while let Some(action) = actions.pop() {
            match action {
                SerdeValueAction::Value(serde_json::Value::Null) => self.null()?,
                SerdeValueAction::Value(serde_json::Value::Bool(value)) => self.bool(*value)?,
                SerdeValueAction::Value(serde_json::Value::Number(value)) => {
                    self.number_lexeme(&value.to_string())?;
                }
                SerdeValueAction::Value(serde_json::Value::String(value)) => self.string(value)?,
                SerdeValueAction::Value(serde_json::Value::Array(values)) => {
                    self.begin_array()?;
                    actions.push(SerdeValueAction::Array(values.iter()));
                }
                SerdeValueAction::Value(serde_json::Value::Object(values)) => {
                    self.begin_object()?;
                    actions.push(SerdeValueAction::Object(values.iter()));
                }
                SerdeValueAction::Array(mut values) => match values.next() {
                    Some(value) => {
                        actions.push(SerdeValueAction::Array(values));
                        actions.push(SerdeValueAction::Value(value));
                    }
                    None => self.end_array()?,
                },
                SerdeValueAction::Object(mut values) => match values.next() {
                    Some((name, value)) => {
                        self.member_name(name)?;
                        actions.push(SerdeValueAction::Object(values));
                        actions.push(SerdeValueAction::Value(value));
                    }
                    None => self.end_object()?,
                },
            }
        }
        Ok(())
    }

    /// Copies a previously validated complete object member exactly.
    pub fn raw_member(&mut self, member: JsonMember<'_>) -> Result<(), JsonError> {
        self.ensure_active()?;
        let members = match self.stack.last() {
            Some(Frame::Object {
                members,
                expecting_name: true,
            }) => *members,
            _ => return self.fail(JsonError::new(JsonErrorKind::InvalidWriterState, None)),
        };
        if members > 0 {
            self.append_parts(&[b",", member.as_bytes()])?;
        } else {
            self.append(member.as_bytes())?;
        }
        if let Some(Frame::Object { members, .. }) = self.stack.last_mut() {
            *members += 1;
        }
        Ok(())
    }

    /// Finishes one complete JSON document or returns the first writer error.
    pub fn finish(self) -> Result<JsonDocument, JsonError> {
        self.finish_with_budget().map(|(document, _)| document)
    }

    /// Finishes a document and returns the same charged operation budget.
    ///
    /// Multi-stage owners use this to continue one work/deadline allowance
    /// across intermediate raw fragments and the final aggregate.
    pub fn finish_with_budget(self) -> Result<(JsonDocument, JsonBudget), JsonError> {
        let root_kind = self.complete_root()?;
        self.budget.checkpoint()?;
        let length = self.output.len();
        let document = JsonDocument::from_validated_parts(
            JsonBuffer::from_vec(self.output),
            0..length,
            0..length,
            root_kind,
        );
        Ok((document, self.budget))
    }

    /// Finishes one complete JSONL physical line under this same budget.
    ///
    /// The line feed is charged and copied before any bytes are returned, so a
    /// caller can publish the returned buffer atomically without exposing a
    /// partial JSON document.
    pub fn finish_line(mut self) -> Result<Vec<u8>, JsonError> {
        self.complete_root()?;
        self.append(b"\n")?;
        self.budget.checkpoint()?;
        Ok(self.output)
    }

    fn complete_root(&self) -> Result<JsonKind, JsonError> {
        if let Some(error) = &self.poisoned {
            return Err(error.clone());
        }
        let Some(root_kind) = self.root_kind else {
            return Err(JsonError::new(JsonErrorKind::InvalidWriterState, None));
        };
        if !self.stack.is_empty() {
            return Err(JsonError::new(JsonErrorKind::InvalidWriterState, None));
        }
        Ok(root_kind)
    }

    fn begin_container(
        &mut self,
        kind: JsonKind,
        delimiter: u8,
        frame: Frame,
    ) -> Result<(), JsonError> {
        self.ensure_active()?;
        self.prepare_value(kind)?;
        self.append(&[delimiter])?;
        self.stack.push(frame);
        Ok(())
    }

    fn scalar(&mut self, kind: JsonKind, bytes: &[u8]) -> Result<(), JsonError> {
        self.ensure_active()?;
        self.prepare_value(kind)?;
        self.append(bytes)
    }

    fn prepare_value(&mut self, kind: JsonKind) -> Result<(), JsonError> {
        if self.root_kind.is_none() {
            if !self.stack.is_empty() {
                return self.fail(JsonError::new(JsonErrorKind::InvalidWriterState, None));
            }
            self.root_kind = Some(kind);
            return Ok(());
        }

        match self.stack.last_mut() {
            Some(Frame::Array { elements }) => {
                if *elements > 0 {
                    self.append(b",")?;
                }
                if let Some(Frame::Array { elements }) = self.stack.last_mut() {
                    *elements += 1;
                }
                Ok(())
            }
            Some(Frame::Object {
                members,
                expecting_name,
            }) if !*expecting_name => {
                *members += 1;
                *expecting_name = true;
                Ok(())
            }
            _ => self.fail(JsonError::new(JsonErrorKind::InvalidWriterState, None)),
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), JsonError> {
        self.append_parts(&[bytes])
    }

    fn append_pre_admitted(&mut self, bytes: &[u8]) -> Result<(), JsonError> {
        if let Err(error) = self.copy_parts(&[bytes]) {
            return self.fail(error);
        }
        Ok(())
    }

    fn append_parts(&mut self, parts: &[&[u8]]) -> Result<(), JsonError> {
        let length = parts.iter().try_fold(0_usize, |total, part| {
            total
                .checked_add(part.len())
                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidWriterState, None))
        });
        let length = match length {
            Ok(length) => length,
            Err(error) => return self.fail(error),
        };
        let amount = u64::try_from(length).expect("JSON output length must fit u64");
        if let Err(error) = self.budget.admit_output(amount) {
            return self.fail(error);
        }
        if let Err(error) = self.copy_parts(parts) {
            return self.fail(error);
        }
        Ok(())
    }

    fn copy_parts(&mut self, parts: &[&[u8]]) -> Result<(), JsonError> {
        self.budget.charge_work(1)?;
        self.budget.checkpoint()?;
        for part in parts {
            for chunk in part.chunks(DEADLINE_CHECK_INTERVAL) {
                self.budget
                    .charge_work(u64::try_from(chunk.len()).expect("chunk length fits u64"))?;
                self.budget.checkpoint()?;
                self.output.extend_from_slice(chunk);
            }
        }
        Ok(())
    }

    fn ensure_active(&mut self) -> Result<(), JsonError> {
        match &self.poisoned {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn fail<T>(&mut self, error: JsonError) -> Result<T, JsonError> {
        if self.poisoned.is_none() {
            self.poisoned = Some(error);
        }
        Err(self.poisoned.as_ref().expect("poison was set").clone())
    }
}

enum SerdeValueAction<'a> {
    Value(&'a serde_json::Value),
    Array(std::slice::Iter<'a, serde_json::Value>),
    Object(serde_json::map::Iter<'a>),
}

#[derive(Clone, Copy)]
enum Frame {
    Array {
        elements: usize,
    },
    Object {
        members: usize,
        expecting_name: bool,
    },
}

pub(crate) fn encode_json_string(
    value: &str,
    leading: &[u8],
    trailing: &[u8],
    budget: &mut JsonBudget,
) -> Result<Vec<u8>, JsonError> {
    let mut encoded_length = leading
        .len()
        .checked_add(2)
        .and_then(|length| length.checked_add(trailing.len()))
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidWriterState, None))?;
    {
        let mut input = WorkProgress::new(budget);
        for character in value.chars() {
            input.advance(character.len_utf8())?;
            encoded_length = encoded_length
                .checked_add(encoded_character_len(character))
                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidWriterState, None))?;
        }
        input.finish()?;
    }

    budget.admit_output(
        u64::try_from(encoded_length).expect("encoded JSON string length must fit u64"),
    )?;
    budget.checkpoint()?;
    let mut output = Vec::with_capacity(encoded_length);
    {
        let mut emitted = WorkProgress::new(budget);
        extend_budgeted(&mut output, leading, &mut emitted)?;
        push_budgeted(&mut output, b'"', &mut emitted)?;
        for character in value.chars() {
            emitted.advance(character.len_utf8())?;
            encode_character(character, &mut output, &mut emitted)?;
        }
        push_budgeted(&mut output, b'"', &mut emitted)?;
        extend_budgeted(&mut output, trailing, &mut emitted)?;
        emitted.finish()?;
    }
    budget.checkpoint()?;
    debug_assert_eq!(output.len(), encoded_length);
    Ok(output)
}

struct WorkProgress<'a> {
    budget: &'a mut JsonBudget,
    since_checkpoint: usize,
}

impl<'a> WorkProgress<'a> {
    fn new(budget: &'a mut JsonBudget) -> Self {
        Self {
            budget,
            since_checkpoint: 0,
        }
    }

    fn advance(&mut self, mut amount: usize) -> Result<(), JsonError> {
        while amount > 0 {
            let available = DEADLINE_CHECK_INTERVAL - self.since_checkpoint;
            let step = amount.min(available);
            self.budget
                .charge_work(u64::try_from(step).expect("work chunk length must fit u64"))?;
            self.since_checkpoint += step;
            amount -= step;
            if self.since_checkpoint == DEADLINE_CHECK_INTERVAL {
                self.budget.checkpoint()?;
                self.since_checkpoint = 0;
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(), JsonError> {
        self.budget.checkpoint()
    }
}

fn encoded_character_len(character: char) -> usize {
    match character {
        '"' | '\\' | '\u{0008}' | '\u{000c}' | '\n' | '\r' | '\t' => 2,
        control if control <= '\u{001f}' => 6,
        other => other.len_utf8(),
    }
}

fn encode_character(
    character: char,
    output: &mut Vec<u8>,
    progress: &mut WorkProgress<'_>,
) -> Result<(), JsonError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    match character {
        '"' => extend_budgeted(output, br#"\""#, progress),
        '\\' => extend_budgeted(output, br#"\\"#, progress),
        '\u{0008}' => extend_budgeted(output, br#"\b"#, progress),
        '\u{000c}' => extend_budgeted(output, br#"\f"#, progress),
        '\n' => extend_budgeted(output, br#"\n"#, progress),
        '\r' => extend_budgeted(output, br#"\r"#, progress),
        '\t' => extend_budgeted(output, br#"\t"#, progress),
        control if control <= '\u{001f}' => {
            let value = control as u32;
            let bytes = [
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[((value >> 4) & 0x0f) as usize],
                HEX[(value & 0x0f) as usize],
            ];
            extend_budgeted(output, &bytes, progress)
        }
        other => {
            let mut bytes = [0_u8; 4];
            extend_budgeted(output, other.encode_utf8(&mut bytes).as_bytes(), progress)
        }
    }
}

fn push_budgeted(
    output: &mut Vec<u8>,
    byte: u8,
    progress: &mut WorkProgress<'_>,
) -> Result<(), JsonError> {
    output.push(byte);
    progress.advance(1)
}

fn extend_budgeted(
    output: &mut Vec<u8>,
    bytes: &[u8],
    progress: &mut WorkProgress<'_>,
) -> Result<(), JsonError> {
    for chunk in bytes.chunks(DEADLINE_CHECK_INTERVAL) {
        output.extend_from_slice(chunk);
        progress.advance(chunk.len())?;
    }
    Ok(())
}

fn is_valid_number_lexeme(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    if bytes[index] == b'-' {
        index += 1;
        if index == bytes.len() {
            return false;
        }
    }
    match bytes[index] {
        b'0' => {
            index += 1;
            if matches!(bytes.get(index), Some(b'0'..=b'9')) {
                return false;
            }
        }
        b'1'..=b'9' => {
            index += 1;
            while matches!(bytes.get(index), Some(b'0'..=b'9')) {
                index += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let fraction_start = index;
        while matches!(bytes.get(index), Some(b'0'..=b'9')) {
            index += 1;
        }
        if index == fraction_start {
            return false;
        }
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exponent_start = index;
        while matches!(bytes.get(index), Some(b'0'..=b'9')) {
            index += 1;
        }
        if index == exponent_start {
            return false;
        }
    }
    index == bytes.len()
}
