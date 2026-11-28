use std::cell::RefCell;
use std::io::{Error as IoError, Read};
use std::ops::Range;

use struson::reader::{
    DuplicateNameDetection, JsonReader, JsonStreamReader, ReaderError, ReaderErrorKind,
    ReaderSettings, SyntaxErrorKind, ValueType,
};

use super::ValidatedDocument;
use crate::json::{JsonBudget, JsonError, JsonErrorKind, JsonKind, JsonSyntaxCode};

const DEADLINE_CHECK_INTERVAL: usize = 4 * 1024;
const PARSER_EVENT_WORK: u64 = 1;

#[derive(Clone, Copy)]
enum Container {
    Array,
    Object,
}

pub(super) fn validate(
    bytes: &[u8],
    budget: &mut JsonBudget,
) -> Result<ValidatedDocument, JsonError> {
    let budget_cell = RefCell::new(budget);
    let observations = RefCell::new(StreamObservations::default());
    let source = BudgetedRead::new(bytes, &budget_cell, &observations);
    let mut reader = JsonStreamReader::new_custom(source, reader_settings());
    let mut containers = Vec::new();

    parser_event(&budget_cell)?;
    let root_type = reader
        .peek()
        .map_err(|error| map_reader_error(error, bytes, &budget_cell, &observations))?;
    let value_start = reader
        .current_position(false)
        .data_pos
        .and_then(|position| usize::try_from(position).ok())
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
    let root_kind = json_kind(root_type);
    consume_peeked(
        &mut reader,
        root_type,
        &mut containers,
        bytes,
        &budget_cell,
        &observations,
    )?;

    while let Some(container) = containers.last().copied() {
        parser_event(&budget_cell)?;
        let has_next = reader
            .has_next()
            .map_err(|error| map_reader_error(error, bytes, &budget_cell, &observations))?;
        if has_next {
            if matches!(container, Container::Object) {
                parser_event(&budget_cell)?;
                reader
                    .skip_name()
                    .map_err(|error| map_reader_error(error, bytes, &budget_cell, &observations))?;
                scalar_work(&budget_cell)?;
            }
            parser_event(&budget_cell)?;
            let value_type = reader
                .peek()
                .map_err(|error| map_reader_error(error, bytes, &budget_cell, &observations))?;
            consume_peeked(
                &mut reader,
                value_type,
                &mut containers,
                bytes,
                &budget_cell,
                &observations,
            )?;
        } else {
            parser_event(&budget_cell)?;
            match container {
                Container::Array => reader
                    .end_array()
                    .map_err(|error| map_reader_error(error, bytes, &budget_cell, &observations))?,
                Container::Object => reader
                    .end_object()
                    .map_err(|error| map_reader_error(error, bytes, &budget_cell, &observations))?,
            }
            containers.pop();
            transition_work(&budget_cell)?;
        }
    }

    let value_end = reader
        .current_position(false)
        .data_pos
        .and_then(|position| usize::try_from(position).ok())
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
    parser_event(&budget_cell)?;
    reader
        .consume_trailing_whitespace()
        .map_err(|error| map_reader_error(error, bytes, &budget_cell, &observations))?;
    budget_cell.borrow().checkpoint()?;

    Ok(ValidatedDocument {
        value_range: Range {
            start: value_start,
            end: value_end,
        },
        root_kind,
    })
}

fn reader_settings() -> ReaderSettings {
    ReaderSettings {
        allow_empty_document: false,
        allow_comments: false,
        allow_trailing_comma: false,
        allow_multi_top_level_values: false,
        track_path: false,
        max_nesting_depth: None,
        restrict_number_values: false,
        duplicate_name_detection: DuplicateNameDetection::Disabled,
    }
}

fn consume_peeked<R: JsonReader>(
    reader: &mut R,
    value_type: ValueType,
    containers: &mut Vec<Container>,
    bytes: &[u8],
    budget: &RefCell<&mut JsonBudget>,
    observations: &RefCell<StreamObservations>,
) -> Result<(), JsonError> {
    parser_event(budget)?;
    match value_type {
        ValueType::Array => {
            reader
                .begin_array()
                .map_err(|error| map_reader_error(error, bytes, budget, observations))?;
            containers.push(Container::Array);
            transition_work(budget)?;
        }
        ValueType::Object => {
            reader
                .begin_object()
                .map_err(|error| map_reader_error(error, bytes, budget, observations))?;
            containers.push(Container::Object);
            transition_work(budget)?;
        }
        ValueType::String | ValueType::Number => {
            reader
                .skip_value()
                .map_err(|error| map_reader_error(error, bytes, budget, observations))?;
            scalar_work(budget)?;
        }
        ValueType::Boolean => {
            reader
                .next_bool()
                .map_err(|error| map_reader_error(error, bytes, budget, observations))?;
        }
        ValueType::Null => {
            reader
                .next_null()
                .map_err(|error| map_reader_error(error, bytes, budget, observations))?;
        }
    }
    Ok(())
}

fn parser_event(budget: &RefCell<&mut JsonBudget>) -> Result<(), JsonError> {
    let mut budget = budget.borrow_mut();
    budget.checkpoint()?;
    budget.charge_work(PARSER_EVENT_WORK)
}

fn scalar_work(budget: &RefCell<&mut JsonBudget>) -> Result<(), JsonError> {
    budget.borrow_mut().charge_work(1)
}

fn transition_work(budget: &RefCell<&mut JsonBudget>) -> Result<(), JsonError> {
    budget.borrow_mut().charge_work(1)
}

fn json_kind(value_type: ValueType) -> JsonKind {
    match value_type {
        ValueType::Null => JsonKind::Null,
        ValueType::Boolean => JsonKind::Bool,
        ValueType::Number => JsonKind::Number,
        ValueType::String => JsonKind::String,
        ValueType::Array => JsonKind::Array,
        ValueType::Object => JsonKind::Object,
    }
}

#[derive(Clone, Copy, Default)]
enum NumberPrefixState {
    #[default]
    Start,
    Minus,
    Zero,
    Integer,
    Dot,
    Fraction,
    Exponent,
    ExponentSign,
    ExponentDigits,
    Invalid,
}

impl NumberPrefixState {
    fn advance(self, byte: u8) -> Self {
        use NumberPrefixState::{
            Dot, Exponent, ExponentDigits, ExponentSign, Fraction, Integer, Invalid, Minus, Start,
            Zero,
        };

        match (self, byte) {
            (Start, b'-') => Minus,
            (Start | Minus, b'0') => Zero,
            (Start | Minus, b'1'..=b'9') => Integer,
            (Integer, b'0'..=b'9') => Integer,
            (Zero | Integer, b'.') => Dot,
            (Dot | Fraction, b'0'..=b'9') => Fraction,
            (Zero | Integer | Fraction, b'e' | b'E') => Exponent,
            (Exponent, b'+' | b'-') => ExponentSign,
            (Exponent | ExponentSign, b'0'..=b'9') => ExponentDigits,
            (ExponentDigits, b'0'..=b'9') => ExponentDigits,
            _ => Invalid,
        }
    }

    fn is_incomplete(self) -> bool {
        matches!(
            self,
            Self::Minus | Self::Dot | Self::Exponent | Self::ExponentSign
        )
    }
}

#[derive(Default)]
struct StreamObservations {
    invalid_utf8_offset: Option<u64>,
    utf8_remaining: u8,
    utf8_next_min: u8,
    utf8_next_max: u8,
    utf8_sequence_start: u64,
    trailing_number: Option<NumberPrefixState>,
    trailing_number_ended: bool,
    observed_through: usize,
}

impl StreamObservations {
    fn observe(&mut self, bytes: &[u8], start_offset: usize, end_of_input: bool) {
        self.observed_through = start_offset + bytes.len();
        for (relative_offset, byte) in bytes.iter().copied().enumerate() {
            let offset = u64::try_from(start_offset + relative_offset).unwrap_or(u64::MAX);
            self.observe_utf8(byte, offset);
            self.observe_trailing_number(byte);
        }
        if end_of_input && self.utf8_remaining > 0 && self.invalid_utf8_offset.is_none() {
            self.invalid_utf8_offset = Some(self.utf8_sequence_start);
        }
    }

    fn observe_pending_utf8_completion(&mut self, following: &[u8]) {
        if self.invalid_utf8_offset.is_some() || self.utf8_remaining == 0 {
            return;
        }

        let mut remaining = self.utf8_remaining;
        let mut next_min = self.utf8_next_min;
        let mut next_max = self.utf8_next_max;
        let mut following = following.iter().copied();
        while remaining > 0 {
            let Some(byte) = following.next() else {
                self.invalid_utf8_offset = Some(self.utf8_sequence_start);
                return;
            };
            if !(next_min..=next_max).contains(&byte) {
                self.invalid_utf8_offset = Some(self.utf8_sequence_start);
                return;
            }
            remaining -= 1;
            next_min = 0x80;
            next_max = 0xbf;
        }
    }

    fn observe_utf8(&mut self, byte: u8, offset: u64) {
        if self.invalid_utf8_offset.is_some() {
            return;
        }
        if self.utf8_remaining > 0 {
            if !(self.utf8_next_min..=self.utf8_next_max).contains(&byte) {
                self.invalid_utf8_offset = Some(self.utf8_sequence_start);
                return;
            }
            self.utf8_remaining -= 1;
            self.utf8_next_min = 0x80;
            self.utf8_next_max = 0xbf;
            return;
        }

        let (remaining, next_min, next_max) = match byte {
            0x00..=0x7f => return,
            0xc2..=0xdf => (1, 0x80, 0xbf),
            0xe0 => (2, 0xa0, 0xbf),
            0xe1..=0xec | 0xee..=0xef => (2, 0x80, 0xbf),
            0xed => (2, 0x80, 0x9f),
            0xf0 => (3, 0x90, 0xbf),
            0xf1..=0xf3 => (3, 0x80, 0xbf),
            0xf4 => (3, 0x80, 0x8f),
            _ => {
                self.invalid_utf8_offset = Some(offset);
                return;
            }
        };
        self.utf8_remaining = remaining;
        self.utf8_next_min = next_min;
        self.utf8_next_max = next_max;
        self.utf8_sequence_start = offset;
    }

    fn observe_trailing_number(&mut self, byte: u8) {
        if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
            self.trailing_number_ended |= self.trailing_number.is_some();
            return;
        }
        if matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
            if self.trailing_number_ended {
                self.trailing_number = None;
                self.trailing_number_ended = false;
            }
            self.trailing_number = Some(self.trailing_number.unwrap_or_default().advance(byte));
        } else {
            self.trailing_number = None;
            self.trailing_number_ended = false;
        }
    }

    fn invalid_utf8_applies(
        &self,
        syntax_kind: SyntaxErrorKind,
        error_offset: Option<u64>,
        bytes: &[u8],
    ) -> bool {
        let Some((invalid, error)) = self.invalid_utf8_offset.zip(error_offset) else {
            return false;
        };
        if invalid <= error {
            return true;
        }
        matches!(
            syntax_kind,
            SyntaxErrorKind::InvalidLiteral | SyntaxErrorKind::TrailingDataAfterLiteral
        ) && invalid_utf8_interrupts_literal(bytes, error, invalid)
    }

    fn has_incomplete_number_suffix(&self) -> bool {
        self.trailing_number
            .is_some_and(NumberPrefixState::is_incomplete)
    }
}

struct BudgetedRead<'data, 'cell, 'budget> {
    bytes: &'data [u8],
    position: usize,
    bytes_since_deadline_check: usize,
    budget: &'cell RefCell<&'budget mut JsonBudget>,
    observations: &'cell RefCell<StreamObservations>,
}

impl<'data, 'cell, 'budget> BudgetedRead<'data, 'cell, 'budget> {
    fn new(
        bytes: &'data [u8],
        budget: &'cell RefCell<&'budget mut JsonBudget>,
        observations: &'cell RefCell<StreamObservations>,
    ) -> Self {
        Self {
            bytes,
            position: 0,
            bytes_since_deadline_check: 0,
            budget,
            observations,
        }
    }

    fn resource_error(error: JsonError) -> IoError {
        IoError::other(error)
    }
}

impl Read for BudgetedRead<'_, '_, '_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() || self.position == self.bytes.len() {
            return Ok(0);
        }
        let until_deadline_check =
            DEADLINE_CHECK_INTERVAL.saturating_sub(self.bytes_since_deadline_check);
        let count = output
            .len()
            .min(self.bytes.len() - self.position)
            .min(until_deadline_check);
        let count_u64 = u64::try_from(count).unwrap_or(u64::MAX);
        {
            let mut budget = self.budget.borrow_mut();
            budget
                .charge_work(count_u64)
                .map_err(Self::resource_error)?;
            self.bytes_since_deadline_check += count;
            if self.bytes_since_deadline_check == DEADLINE_CHECK_INTERVAL {
                budget.checkpoint().map_err(Self::resource_error)?;
                self.bytes_since_deadline_check = 0;
            }
        }
        let end = self.position + count;
        let bytes = &self.bytes[self.position..end];
        output[..count].copy_from_slice(bytes);
        {
            let mut observations = self.observations.borrow_mut();
            observations.observe(bytes, self.position, end == self.bytes.len());
            observations.observe_pending_utf8_completion(&self.bytes[end..]);
        }
        self.position = end;
        Ok(count)
    }
}

fn map_reader_error(
    error: ReaderError,
    bytes: &[u8],
    budget: &RefCell<&mut JsonBudget>,
    observations: &RefCell<StreamObservations>,
) -> JsonError {
    let offset = error.location().data_pos;
    if let ReaderErrorKind::SyntaxError(kind) = error.kind()
        && observations
            .borrow()
            .invalid_utf8_applies(*kind, offset, bytes)
    {
        return JsonError::new(JsonErrorKind::InvalidUtf8, offset);
    }

    match error.kind() {
        ReaderErrorKind::IoError(error) => error
            .get_ref()
            .and_then(|source| source.downcast_ref::<JsonError>())
            .cloned()
            .unwrap_or_else(|| {
                JsonError::new(
                    JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedToken),
                    offset,
                )
            }),
        ReaderErrorKind::InvalidUtf8Data => JsonError::new(JsonErrorKind::InvalidUtf8, offset),
        ReaderErrorKind::SyntaxError(kind) => {
            let incomplete_number_ends_at_eof = if matches!(kind, SyntaxErrorKind::MalformedNumber)
                && observations.borrow().has_incomplete_number_suffix()
            {
                let observed_through = observations.borrow().observed_through;
                match unread_suffix_contains_non_whitespace(bytes, observed_through, budget) {
                    Ok(has_non_whitespace) => !has_non_whitespace,
                    Err(error) => return error,
                }
            } else {
                false
            };
            JsonError::new(
                JsonErrorKind::Syntax(map_syntax_error(*kind, incomplete_number_ends_at_eof)),
                offset,
            )
        }
        ReaderErrorKind::UnexpectedValueType { .. }
        | ReaderErrorKind::UnexpectedStructure(_)
        | ReaderErrorKind::MaxNestingDepthExceeded { .. }
        | ReaderErrorKind::UnsupportedNumberValue { .. }
        | ReaderErrorKind::DuplicateName { .. }
        | ReaderErrorKind::InvalidIntError(_) => JsonError::new(
            JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedToken),
            offset,
        ),
        _ => JsonError::new(
            JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedToken),
            offset,
        ),
    }
}

fn invalid_utf8_interrupts_literal(bytes: &[u8], error: u64, invalid: u64) -> bool {
    let Ok(start) = usize::try_from(error) else {
        return false;
    };
    let Ok(end) = usize::try_from(invalid) else {
        return false;
    };
    let Some(prefix) = bytes.get(start..end) else {
        return false;
    };
    [b"true".as_slice(), b"false".as_slice(), b"null".as_slice()]
        .iter()
        .any(|literal| literal.starts_with(prefix))
}

fn unread_suffix_contains_non_whitespace(
    bytes: &[u8],
    observed_through: usize,
    budget: &RefCell<&mut JsonBudget>,
) -> Result<bool, JsonError> {
    let mut cursor = observed_through.min(bytes.len());
    while cursor < bytes.len() {
        let end = cursor
            .saturating_add(DEADLINE_CHECK_INTERVAL)
            .min(bytes.len());
        {
            let mut budget = budget.borrow_mut();
            budget.checkpoint()?;
            for byte in &bytes[cursor..end] {
                budget.charge_work(1)?;
                if !matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                    return Ok(true);
                }
            }
            budget.checkpoint()?;
        }
        cursor = end;
    }
    Ok(false)
}

fn map_syntax_error(kind: SyntaxErrorKind, incomplete_number_ends_at_eof: bool) -> JsonSyntaxCode {
    match kind {
        SyntaxErrorKind::IncompleteComment | SyntaxErrorKind::IncompleteDocument => {
            JsonSyntaxCode::UnexpectedEof
        }
        SyntaxErrorKind::MalformedNumber if incomplete_number_ends_at_eof => {
            JsonSyntaxCode::UnexpectedEof
        }
        SyntaxErrorKind::MalformedNumber | SyntaxErrorKind::TrailingDataAfterNumber => {
            JsonSyntaxCode::InvalidNumber
        }
        SyntaxErrorKind::NotEscapedControlCharacter
        | SyntaxErrorKind::UnknownEscapeSequence
        | SyntaxErrorKind::MalformedEscapeSequence
        | SyntaxErrorKind::UnpairedSurrogatePairEscapeSequence => JsonSyntaxCode::InvalidString,
        SyntaxErrorKind::TrailingData => JsonSyntaxCode::TrailingData,
        SyntaxErrorKind::CommentsNotEnabled
        | SyntaxErrorKind::InvalidLiteral
        | SyntaxErrorKind::TrailingDataAfterLiteral
        | SyntaxErrorKind::UnexpectedClosingBracket
        | SyntaxErrorKind::UnexpectedComma
        | SyntaxErrorKind::MissingComma
        | SyntaxErrorKind::TrailingCommaNotEnabled
        | SyntaxErrorKind::UnexpectedColon
        | SyntaxErrorKind::MissingColon
        | SyntaxErrorKind::ExpectingMemberNameOrObjectEnd
        | SyntaxErrorKind::MalformedJson => JsonSyntaxCode::UnexpectedToken,
        _ => JsonSyntaxCode::UnexpectedToken,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::time::Duration;

    use super::{BudgetedRead, DEADLINE_CHECK_INTERVAL, StreamObservations, reader_settings};
    use crate::json::{JsonBudget, JsonPolicy};

    static POLICY: JsonPolicy =
        JsonPolicy::new("test.struson-read", 16 * 1024, 0, Duration::from_secs(5));

    #[test]
    fn budgeted_reader_never_crosses_a_deadline_interval_in_one_read() {
        let interval = DEADLINE_CHECK_INTERVAL;
        let input = vec![b' '; 2 * interval];
        let mut budget = JsonBudget::start(&POLICY, None).unwrap();
        let count = {
            let budget_cell = std::cell::RefCell::new(&mut budget);
            let observations = std::cell::RefCell::new(StreamObservations::default());
            let mut reader = BudgetedRead::new(&input, &budget_cell, &observations);
            let mut output = vec![0; input.len()];
            reader.read(&mut output).unwrap()
        };

        assert_eq!(count, interval);
        assert_eq!(budget.work_used(), DEADLINE_CHECK_INTERVAL as u64);
    }

    #[test]
    fn low_level_reader_settings_disable_path_tracking() {
        assert!(!reader_settings().track_path);
    }
}
