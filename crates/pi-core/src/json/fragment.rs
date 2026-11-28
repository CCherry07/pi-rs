use std::borrow::Cow;
use std::fmt::{Debug, Formatter};
use std::ops::Range;

use super::{JsonBudget, JsonDocument, JsonError, JsonErrorKind, JsonKind, JsonSyntaxCode};

const DEADLINE_CHECK_INTERVAL: u64 = 4 * 1024;

/// A validated borrowed JSON value range.
#[derive(Clone)]
pub struct JsonFragment<'doc> {
    pub(crate) document: &'doc JsonDocument,
    pub(crate) range: Range<usize>,
    pub(crate) kind: JsonKind,
}

impl<'doc> JsonFragment<'doc> {
    pub(crate) fn new(document: &'doc JsonDocument, range: Range<usize>, kind: JsonKind) -> Self {
        Self {
            document,
            range,
            kind,
        }
    }

    /// Returns the JSON type of this value.
    pub fn kind(&self) -> JsonKind {
        self.kind
    }

    /// Returns the exact validated value bytes.
    pub fn as_bytes(&self) -> &'doc [u8] {
        &self.document.source_bytes()[self.range.clone()]
    }

    /// Retains this value range as an owning shallow document handle.
    pub fn share(&self) -> JsonDocument {
        JsonDocument::from_validated_parts(
            self.document.source().clone(),
            self.range.clone(),
            self.range.clone(),
            self.kind,
        )
    }

    /// Decodes a JSON string under an explicit work/deadline budget.
    pub fn as_str<'a>(&'a self, budget: &mut JsonBudget) -> Result<Cow<'a, str>, JsonError> {
        self.require_kind(JsonKind::String)?;
        decode_json_string(self.as_bytes(), budget)
    }

    /// Returns a JSON boolean.
    pub fn as_bool(&self) -> Result<bool, JsonError> {
        self.require_kind(JsonKind::Bool)?;
        match self.as_bytes() {
            b"true" => Ok(true),
            b"false" => Ok(false),
            _ => Err(JsonError::new(
                JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedToken),
                None,
            )),
        }
    }

    /// Returns the exact number lexeme without numeric conversion.
    pub fn number_lexeme(&self) -> Result<&'doc str, JsonError> {
        self.require_kind(JsonKind::Number)?;
        std::str::from_utf8(self.as_bytes())
            .map_err(|_| JsonError::new(JsonErrorKind::InvalidUtf8, None))
    }

    /// Converts an integral number lexeme to `u64` without lossy coercion.
    pub fn as_u64(&self) -> Result<u64, JsonError> {
        self.number_lexeme()?
            .parse::<u64>()
            .map_err(|_| JsonError::new(JsonErrorKind::NumberOutOfRange, None))
    }

    /// Converts an integral number lexeme to `i64` without lossy coercion.
    pub fn as_i64(&self) -> Result<i64, JsonError> {
        self.number_lexeme()?
            .parse::<i64>()
            .map_err(|_| JsonError::new(JsonErrorKind::NumberOutOfRange, None))
    }

    fn require_kind(&self, expected: JsonKind) -> Result<(), JsonError> {
        if self.kind == expected {
            Ok(())
        } else {
            Err(JsonError::new(
                JsonErrorKind::TypeMismatch {
                    expected,
                    actual: self.kind,
                },
                None,
            ))
        }
    }
}

impl Debug for JsonFragment<'_> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsonFragment")
            .field("kind", &self.kind)
            .field("bytes", &self.range.len())
            .finish()
    }
}

/// A validated borrowed JSON string token, including its original quotes and escapes.
#[derive(Clone)]
pub struct JsonStringRef<'doc> {
    document: &'doc JsonDocument,
    range: Range<usize>,
}

impl<'doc> JsonStringRef<'doc> {
    pub(crate) fn new(document: &'doc JsonDocument, range: Range<usize>) -> Self {
        Self { document, range }
    }

    /// Returns the exact quoted JSON token.
    pub fn raw_bytes(&self) -> &'doc [u8] {
        &self.document.source_bytes()[self.range.clone()]
    }

    /// Compares the decoded string without exposing an implicit unbounded conversion.
    pub fn eq_decoded(&self, expected: &str, budget: &mut JsonBudget) -> Result<bool, JsonError> {
        let decoded = decode_json_string(self.raw_bytes(), budget)?;
        charge_scan(budget, expected.len())?;
        Ok(decoded == expected)
    }

    /// Copies the decoded string under an explicit work/deadline budget.
    pub fn copy_decoded(&self, budget: &mut JsonBudget) -> Result<String, JsonError> {
        Ok(decode_json_string(self.raw_bytes(), budget)?.into_owned())
    }
}

impl Debug for JsonStringRef<'_> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsonStringRef")
            .field("bytes", &self.range.len())
            .finish()
    }
}

/// One object-member occurrence with exact name, value, and complete-member ranges.
#[derive(Clone)]
pub struct JsonMember<'doc> {
    document: &'doc JsonDocument,
    name_range: Range<usize>,
    value_range: Range<usize>,
    member_range: Range<usize>,
    value_kind: JsonKind,
}

impl<'doc> JsonMember<'doc> {
    pub(crate) fn new(
        document: &'doc JsonDocument,
        name_range: Range<usize>,
        value_range: Range<usize>,
        member_range: Range<usize>,
        value_kind: JsonKind,
    ) -> Self {
        Self {
            document,
            name_range,
            value_range,
            member_range,
            value_kind,
        }
    }

    /// Returns the member name as an exact quoted string reference.
    pub fn name(&self) -> JsonStringRef<'doc> {
        JsonStringRef::new(self.document, self.name_range.clone())
    }

    /// Returns the member value.
    pub fn value(&self) -> JsonFragment<'doc> {
        JsonFragment::new(self.document, self.value_range.clone(), self.value_kind)
    }

    /// Returns the exact complete-member bytes, excluding its comma delimiter.
    pub fn as_bytes(&self) -> &'doc [u8] {
        &self.document.source_bytes()[self.member_range.clone()]
    }

    /// Returns the absolute raw name range within the shared source.
    pub fn name_range(&self) -> Range<usize> {
        self.name_range.clone()
    }

    /// Returns the absolute raw value range within the shared source.
    pub fn value_range(&self) -> Range<usize> {
        self.value_range.clone()
    }

    /// Returns the absolute complete-member range within the shared source.
    pub fn member_range(&self) -> Range<usize> {
        self.member_range.clone()
    }
}

impl Debug for JsonMember<'_> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsonMember")
            .field("name_bytes", &self.name_range.len())
            .field("value_kind", &self.value_kind)
            .field("value_bytes", &self.value_range.len())
            .field("member_bytes", &self.member_range.len())
            .finish()
    }
}

fn decode_json_string<'a>(
    raw: &'a [u8],
    budget: &mut JsonBudget,
) -> Result<Cow<'a, str>, JsonError> {
    if raw.len() < 2 || raw.first() != Some(&b'"') || raw.last() != Some(&b'"') {
        return Err(JsonError::new(
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidString),
            None,
        ));
    }
    let inner = &raw[1..raw.len() - 1];
    let (decoded_length, escaped) = analyze_json_string(inner, budget)?;
    budget.admit_output(
        u64::try_from(decoded_length).expect("decoded JSON string length must fit u64"),
    )?;
    budget.checkpoint()?;
    let mut decoded = String::with_capacity(decoded_length);
    if escaped {
        decode_escaped_string(inner, &mut decoded, budget)?;
    } else {
        copy_plain_string(inner, &mut decoded, budget)?;
    }
    if decoded.len() != decoded_length {
        return Err(invalid_string());
    }
    budget.checkpoint()?;
    Ok(Cow::Owned(decoded))
}

struct DecodeWorkProgress<'a> {
    budget: &'a mut JsonBudget,
    since_checkpoint: usize,
}

impl<'a> DecodeWorkProgress<'a> {
    fn new(budget: &'a mut JsonBudget) -> Self {
        Self {
            budget,
            since_checkpoint: 0,
        }
    }

    fn advance(&mut self, mut amount: usize) -> Result<(), JsonError> {
        while amount > 0 {
            let available = DEADLINE_CHECK_INTERVAL as usize - self.since_checkpoint;
            let step = amount.min(available);
            self.budget
                .charge_work(u64::try_from(step).expect("decode work length must fit u64"))?;
            self.since_checkpoint += step;
            amount -= step;
            if self.since_checkpoint == DEADLINE_CHECK_INTERVAL as usize {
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

fn analyze_json_string(inner: &[u8], budget: &mut JsonBudget) -> Result<(usize, bool), JsonError> {
    let mut decoded_length = 0_usize;
    let mut escaped = false;
    let mut index = 0_usize;
    let mut progress = DecodeWorkProgress::new(budget);
    progress.advance(1)?;
    while index < inner.len() {
        if inner[index] != b'\\' {
            let start = index;
            while index < inner.len() && inner[index] != b'\\' {
                index += 1;
            }
            for_utf8_chunks(&inner[start..index], |text| {
                progress.advance(text.len())?;
                decoded_length = decoded_length
                    .checked_add(text.len())
                    .ok_or_else(invalid_string)?;
                Ok(())
            })?;
            continue;
        }

        escaped = true;
        let start = index;
        index += 1;
        let character = decode_escape(inner, &mut index)?;
        progress.advance(index - start)?;
        decoded_length = decoded_length
            .checked_add(character.len_utf8())
            .ok_or_else(invalid_string)?;
    }
    progress.advance(1)?;
    progress.finish()?;
    Ok((decoded_length, escaped))
}

fn copy_plain_string(
    inner: &[u8],
    decoded: &mut String,
    budget: &mut JsonBudget,
) -> Result<(), JsonError> {
    let mut progress = DecodeWorkProgress::new(budget);
    for_utf8_chunks(inner, |text| {
        decoded.push_str(text);
        progress.advance(text.len().saturating_mul(2))
    })?;
    progress.finish()
}

fn decode_escaped_string(
    inner: &[u8],
    decoded: &mut String,
    budget: &mut JsonBudget,
) -> Result<(), JsonError> {
    let mut index = 0_usize;
    let mut progress = DecodeWorkProgress::new(budget);
    while index < inner.len() {
        if inner[index] != b'\\' {
            let start = index;
            while index < inner.len() && inner[index] != b'\\' {
                index += 1;
            }
            for_utf8_chunks(&inner[start..index], |text| {
                decoded.push_str(text);
                progress.advance(text.len().saturating_mul(2))
            })?;
            continue;
        }

        let start = index;
        index += 1;
        let character = decode_escape(inner, &mut index)?;
        decoded.push(character);
        progress.advance((index - start).saturating_add(character.len_utf8()))?;
    }
    progress.finish()
}

fn for_utf8_chunks<F>(bytes: &[u8], mut visit: F) -> Result<(), JsonError>
where
    F: FnMut(&str) -> Result<(), JsonError>,
{
    let mut start = 0_usize;
    while start < bytes.len() {
        let mut end = (start + DEADLINE_CHECK_INTERVAL as usize).min(bytes.len());
        while end < bytes.len() && bytes[end] & 0b1100_0000 == 0b1000_0000 {
            end -= 1;
        }
        if end == start {
            return Err(JsonError::new(JsonErrorKind::InvalidUtf8, None));
        }
        let text = std::str::from_utf8(&bytes[start..end])
            .map_err(|_| JsonError::new(JsonErrorKind::InvalidUtf8, None))?;
        visit(text)?;
        start = end;
    }
    Ok(())
}

fn decode_escape(bytes: &[u8], index: &mut usize) -> Result<char, JsonError> {
    let escaped = *bytes.get(*index).ok_or_else(invalid_string)?;
    *index += 1;
    match escaped {
        b'"' => Ok('"'),
        b'\\' => Ok('\\'),
        b'/' => Ok('/'),
        b'b' => Ok('\u{0008}'),
        b'f' => Ok('\u{000c}'),
        b'n' => Ok('\n'),
        b'r' => Ok('\r'),
        b't' => Ok('\t'),
        b'u' => {
            let first = decode_hex_quad(bytes, index)?;
            let scalar = if (0xd800..=0xdbff).contains(&first) {
                if bytes.get(*index..*index + 2) != Some(b"\\u") {
                    return Err(invalid_string());
                }
                *index += 2;
                let second = decode_hex_quad(bytes, index)?;
                if !(0xdc00..=0xdfff).contains(&second) {
                    return Err(invalid_string());
                }
                0x1_0000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(second) - 0xdc00)
            } else if (0xdc00..=0xdfff).contains(&first) {
                return Err(invalid_string());
            } else {
                u32::from(first)
            };
            char::from_u32(scalar).ok_or_else(invalid_string)
        }
        _ => Err(invalid_string()),
    }
}

fn decode_hex_quad(bytes: &[u8], index: &mut usize) -> Result<u16, JsonError> {
    let digits = bytes.get(*index..*index + 4).ok_or_else(invalid_string)?;
    *index += 4;
    let mut value = 0_u16;
    for digit in digits {
        let nibble = match digit {
            b'0'..=b'9' => u16::from(*digit - b'0'),
            b'a'..=b'f' => u16::from(*digit - b'a' + 10),
            b'A'..=b'F' => u16::from(*digit - b'A' + 10),
            _ => return Err(invalid_string()),
        };
        value = (value << 4) | nibble;
    }
    Ok(value)
}

fn invalid_string() -> JsonError {
    JsonError::new(JsonErrorKind::Syntax(JsonSyntaxCode::InvalidString), None)
}

pub(crate) fn charge_scan(budget: &mut JsonBudget, length: usize) -> Result<(), JsonError> {
    budget.checkpoint()?;
    let mut remaining = u64::try_from(length).expect("JSON scan length must fit u64");
    while remaining > 0 {
        let chunk = remaining.min(DEADLINE_CHECK_INTERVAL);
        budget.charge_work(chunk)?;
        remaining -= chunk;
        budget.checkpoint()?;
    }
    Ok(())
}
