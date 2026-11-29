use std::io::Write;
use std::path::Path;

use super::decode::{
    DecodedSessionLine, DecodedSessionStream, LineFraming, SessionCodecError, SessionLineCodec,
};

pub(super) fn encode_noop_stream(
    writer: &mut impl Write,
    session: &DecodedSessionStream,
) -> Result<(), SessionCodecError> {
    let policy = session_stream_policy(session);
    let total = std::iter::once(&session.header)
        .chain(&session.records)
        .try_fold(0_u64, |total, line| {
            checked_add_line(total, line, policy.max_output_bytes, policy)
        })?;
    if total > policy.max_output_bytes {
        return Err(SessionCodecError::stream_limit(policy, 0));
    }
    write_exact_line(writer, &session.header)?;
    for record in &session.records {
        write_exact_line(writer, record)?;
    }
    Ok(())
}

pub(super) fn append_batch_jsonl(
    codec: &SessionLineCodec,
    writer: &mut impl Write,
    records: &[&[u8]],
) -> Result<(), SessionCodecError> {
    let mut decoded = Vec::with_capacity(records.len());
    let mut total = 0_u64;
    let stream_policy = codec.policies().stream;
    for (index, record) in records.iter().enumerate() {
        let line = codec.decode_record_slice(record)?;
        total = checked_add_value_line(
            total,
            &line,
            stream_policy.max_output_bytes,
            stream_policy,
            index + 1,
        )?;
        decoded.push(line);
    }
    for line in &decoded {
        writer
            .write_all(line.document.as_document_bytes())
            .map_err(SessionCodecError::io)?;
        writer.write_all(b"\n").map_err(SessionCodecError::io)?;
    }
    Ok(())
}

pub(super) fn write_main_branch_jsonl<P, H>(
    codec: &SessionLineCodec,
    path: P,
    header: H,
    records: &[Vec<u8>],
) -> Result<(), SessionCodecError>
where
    P: AsRef<Path>,
    H: AsRef<[u8]>,
{
    let header = codec.decode_header_slice(header.as_ref())?;
    let stream_policy = codec.policies().stream;
    let mut total =
        checked_add_value_line(0, &header, stream_policy.max_output_bytes, stream_policy, 1)?;
    let mut decoded = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        let line = codec.decode_record_slice(record)?;
        total = checked_add_value_line(
            total,
            &line,
            stream_policy.max_output_bytes,
            stream_policy,
            index + 2,
        )?;
        decoded.push(line);
    }
    if total > stream_policy.max_output_bytes {
        return Err(SessionCodecError::stream_limit(stream_policy, 0));
    }

    // Every line and the complete output stream are validated before the target is created.
    let mut file = std::fs::File::create(path).map_err(SessionCodecError::io)?;
    write_value_line(&mut file, &header)?;
    for line in &decoded {
        write_value_line(&mut file, line)?;
    }
    file.flush().map_err(SessionCodecError::io)
}

fn session_stream_policy(session: &DecodedSessionStream) -> &'static pi_core::json::JsonPolicy {
    session.stream_policy
}

fn checked_add_line(
    total: u64,
    line: &DecodedSessionLine,
    limit: u64,
    policy: &'static pi_core::json::JsonPolicy,
) -> Result<u64, SessionCodecError> {
    let bytes = u64::try_from(line.document.byte_len())
        .expect("session line length must fit u64 on supported targets")
        .checked_add(line.framing.byte_len())
        .ok_or_else(|| SessionCodecError::stream_limit(policy, 0))?;
    let next = total
        .checked_add(bytes)
        .ok_or_else(|| SessionCodecError::stream_limit(policy, 0))?;
    if next > limit {
        Err(SessionCodecError::stream_limit(policy, 0))
    } else {
        Ok(next)
    }
}

fn checked_add_value_line(
    total: u64,
    line: &DecodedSessionLine,
    limit: u64,
    policy: &'static pi_core::json::JsonPolicy,
    line_number: usize,
) -> Result<u64, SessionCodecError> {
    let bytes = u64::try_from(line.document.as_value_bytes().len())
        .expect("session value length must fit u64 on supported targets")
        .checked_add(1)
        .ok_or_else(|| SessionCodecError::stream_limit(policy, line_number))?;
    let next = total
        .checked_add(bytes)
        .ok_or_else(|| SessionCodecError::stream_limit(policy, line_number))?;
    if next > limit {
        Err(SessionCodecError::stream_limit(policy, line_number))
    } else {
        Ok(next)
    }
}

fn write_exact_line(
    writer: &mut impl Write,
    line: &DecodedSessionLine,
) -> Result<(), SessionCodecError> {
    writer
        .write_all(line.document.as_document_bytes())
        .map_err(SessionCodecError::io)?;
    if !matches!(line.framing, LineFraming::Unterminated) {
        writer.write_all(b"\n").map_err(SessionCodecError::io)?;
    }
    Ok(())
}

fn write_value_line(
    writer: &mut impl Write,
    line: &DecodedSessionLine,
) -> Result<(), SessionCodecError> {
    writer
        .write_all(line.document.as_value_bytes())
        .map_err(SessionCodecError::io)?;
    writer.write_all(b"\n").map_err(SessionCodecError::io)
}
