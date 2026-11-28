use super::{
    JsonBudget, JsonBuffer, JsonDocument, JsonError, JsonErrorKind, JsonFragment, JsonKind,
    JsonMember, JsonSyntaxCode,
};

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
        let mut encoded = Vec::new();
        if members > 0 {
            encoded.push(b',');
        }
        encode_json_string(name, &mut encoded);
        encoded.push(b':');
        self.append(&encoded)?;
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
        let mut encoded = Vec::new();
        encode_json_string(value, &mut encoded);
        self.prepare_value(JsonKind::String)?;
        self.append(&encoded)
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
        if let Some(error) = self.poisoned {
            return Err(error);
        }
        let Some(root_kind) = self.root_kind else {
            return Err(JsonError::new(JsonErrorKind::InvalidWriterState, None));
        };
        if !self.stack.is_empty() {
            return Err(JsonError::new(JsonErrorKind::InvalidWriterState, None));
        }
        let length = self.output.len();
        Ok(JsonDocument::from_validated_parts(
            JsonBuffer::from_vec(self.output),
            0..length,
            0..length,
            root_kind,
        ))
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
        if let Err(error) = self.budget.charge_work(1) {
            return self.fail(error);
        }
        if let Err(error) = self.budget.checkpoint() {
            return self.fail(error);
        }
        for part in parts {
            for chunk in part.chunks(4 * 1024) {
                if let Err(error) = self
                    .budget
                    .charge_work(u64::try_from(chunk.len()).expect("chunk length fits u64"))
                {
                    return self.fail(error);
                }
                if let Err(error) = self.budget.checkpoint() {
                    return self.fail(error);
                }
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

pub(crate) fn encode_json_string(value: &str, output: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    output.push(b'"');
    for character in value.chars() {
        match character {
            '"' => output.extend_from_slice(br#"\""#),
            '\\' => output.extend_from_slice(br#"\\"#),
            '\u{0008}' => output.extend_from_slice(br#"\b"#),
            '\u{000c}' => output.extend_from_slice(br#"\f"#),
            '\n' => output.extend_from_slice(br#"\n"#),
            '\r' => output.extend_from_slice(br#"\r"#),
            '\t' => output.extend_from_slice(br#"\t"#),
            control if control <= '\u{001f}' => {
                let value = control as u32;
                output.extend_from_slice(b"\\u00");
                output.push(HEX[((value >> 4) & 0x0f) as usize]);
                output.push(HEX[(value & 0x0f) as usize]);
            }
            other => {
                let mut bytes = [0_u8; 4];
                output.extend_from_slice(other.encode_utf8(&mut bytes).as_bytes());
            }
        }
    }
    output.push(b'"');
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
