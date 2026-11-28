use std::io::BufRead;
use std::ops::Range;

use super::{JsonBudget, JsonError, JsonErrorKind};

const DEADLINE_CHECK_INTERVAL: usize = 4 * 1024;

/// One bounded physical JSONL line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonLine {
    /// Physical line bytes with LF removed; a CR from CRLF remains present.
    pub bytes: Vec<u8>,
    /// Consumed source byte range, including an LF terminator when present.
    pub source_range: Range<u64>,
    /// Whether the physical line ended with LF (including CRLF framing).
    pub terminated_by_newline: bool,
}

/// Reads one physical JSONL line without allocating beyond the input-byte policy.
pub fn read_json_line<R: BufRead>(
    reader: &mut R,
    source_offset: u64,
    budget: &mut JsonBudget,
) -> Result<Option<JsonLine>, JsonError> {
    budget.checkpoint()?;
    let mut bytes = Vec::new();
    let mut physical_length = 0_u64;
    let mut terminated_by_newline = false;

    loop {
        let available = reader
            .fill_buf()
            .map_err(|_| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        if available.is_empty() {
            if physical_length == 0 {
                return Ok(None);
            }
            break;
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        let amount = u64::try_from(take).expect("JSONL chunk length must fit u64");
        budget.admit_input(amount)?;
        charge_line_work(budget, take)?;
        bytes.extend_from_slice(&available[..take]);
        reader.consume(take);
        physical_length = physical_length
            .checked_add(amount)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
            terminated_by_newline = true;
            break;
        }
    }

    let source_end = source_offset
        .checked_add(physical_length)
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
    Ok(Some(JsonLine {
        bytes,
        source_range: source_offset..source_end,
        terminated_by_newline,
    }))
}

fn charge_line_work(budget: &mut JsonBudget, length: usize) -> Result<(), JsonError> {
    let mut remaining = length;
    while remaining > 0 {
        let chunk = remaining.min(DEADLINE_CHECK_INTERVAL);
        budget.charge_work(u64::try_from(chunk).expect("JSONL work chunk must fit u64"))?;
        budget.checkpoint()?;
        remaining -= chunk;
    }
    Ok(())
}
