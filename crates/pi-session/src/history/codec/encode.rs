use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use pi_core::json::{JsonErrorKind, JsonPolicy};

use super::decode::{
    DecodedSessionLine, DecodedSessionStream, LineFraming, SessionCodecError, SessionLineCodec,
};

type EncodeClock = dyn Fn() -> Instant + Send + Sync;

struct EncodeBudget {
    policy: &'static JsonPolicy,
    deadline: Instant,
    output_used: u64,
    work_used: u64,
    clock: Arc<EncodeClock>,
}

impl EncodeBudget {
    fn start(
        policy: &'static JsonPolicy,
        inherited_deadline: Option<Instant>,
        clock: Arc<EncodeClock>,
        line: usize,
    ) -> Result<Self, SessionCodecError> {
        let now = clock();
        let policy_deadline = now
            .checked_add(policy.max_elapsed)
            .expect("JsonPolicy max_elapsed must fit the monotonic clock");
        let deadline =
            inherited_deadline.map_or(policy_deadline, |inherited| inherited.min(policy_deadline));
        if now >= deadline {
            return Err(deadline_error(policy, line));
        }
        Ok(Self {
            policy,
            deadline,
            output_used: 0,
            work_used: 0,
            clock,
        })
    }

    fn checkpoint(&self, line: usize) -> Result<(), SessionCodecError> {
        if (self.clock)() >= self.deadline {
            Err(deadline_error(self.policy, line))
        } else {
            Ok(())
        }
    }

    fn admit_line(&mut self, bytes: u64, line: usize) -> Result<(), SessionCodecError> {
        self.checkpoint(line)?;
        let output_used = self
            .output_used
            .checked_add(bytes)
            .ok_or_else(|| output_limit_error(self.policy, line))?;
        if output_used > self.policy.max_output_bytes {
            return Err(output_limit_error(self.policy, line));
        }
        let work = bytes
            .checked_add(1)
            .ok_or_else(|| work_limit_error(self.policy, line))?;
        let work_used = self
            .work_used
            .checked_add(work)
            .ok_or_else(|| work_limit_error(self.policy, line))?;
        if work_used > self.policy.max_work_units {
            return Err(work_limit_error(self.policy, line));
        }
        self.output_used = output_used;
        self.work_used = work_used;
        self.checkpoint(line)
    }
}

pub(super) fn encode_noop_stream(
    writer: &mut impl Write,
    session: &DecodedSessionStream,
) -> Result<(), SessionCodecError> {
    encode_noop_stream_with_clock_inner(writer, session, Arc::new(Instant::now))
}

#[cfg(test)]
pub(super) fn encode_noop_stream_with_clock<F>(
    writer: &mut impl Write,
    session: &DecodedSessionStream,
    clock: F,
) -> Result<(), SessionCodecError>
where
    F: Fn() -> Instant + Send + Sync + 'static,
{
    encode_noop_stream_with_clock_inner(writer, session, Arc::new(clock))
}

fn encode_noop_stream_with_clock_inner(
    writer: &mut impl Write,
    session: &DecodedSessionStream,
    clock: Arc<EncodeClock>,
) -> Result<(), SessionCodecError> {
    let mut stream_budget = EncodeBudget::start(session.policies.stream, None, clock.clone(), 1)?;
    preflight_exact_line(
        &session.header,
        session.policies.header,
        &mut stream_budget,
        clock.clone(),
        1,
    )?;
    for (index, record) in session.records.iter().enumerate() {
        preflight_exact_line(
            record,
            session.policies.record,
            &mut stream_budget,
            clock.clone(),
            index + 2,
        )?;
    }
    stream_budget.checkpoint(session.records.len() + 1)?;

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
    append_batch_jsonl_with_clock_inner(codec, writer, records, Arc::new(Instant::now))
}

#[cfg(test)]
pub(super) fn append_batch_jsonl_with_clock<F>(
    codec: &SessionLineCodec,
    writer: &mut impl Write,
    records: &[&[u8]],
    clock: F,
) -> Result<(), SessionCodecError>
where
    F: Fn() -> Instant + Send + Sync + 'static,
{
    append_batch_jsonl_with_clock_inner(codec, writer, records, Arc::new(clock))
}

fn append_batch_jsonl_with_clock_inner(
    codec: &SessionLineCodec,
    writer: &mut impl Write,
    records: &[&[u8]],
    clock: Arc<EncodeClock>,
) -> Result<(), SessionCodecError> {
    let policies = codec.policies();
    let mut stream_budget = EncodeBudget::start(policies.stream, None, clock.clone(), 1)?;
    let mut decoded = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        let line_number = index + 1;
        stream_budget.checkpoint(line_number)?;
        let line =
            codec.decode_record_slice_at(record, line_number, line_number == records.len())?;
        preflight_lf_line(
            &line,
            policies.record,
            &mut stream_budget,
            clock.clone(),
            line_number,
        )?;
        decoded.push(line);
    }
    stream_budget.checkpoint(records.len().max(1))?;

    for line in &decoded {
        write_lf_line(writer, line)?;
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
    write_main_branch_jsonl_inner(
        codec,
        path.as_ref(),
        header.as_ref(),
        records,
        Arc::new(Instant::now),
        open_atomic_stage,
    )
}

#[cfg(test)]
pub(super) fn write_main_branch_jsonl_with_clock<P, H, F>(
    codec: &SessionLineCodec,
    path: P,
    header: H,
    records: &[Vec<u8>],
    clock: F,
) -> Result<(), SessionCodecError>
where
    P: AsRef<Path>,
    H: AsRef<[u8]>,
    F: Fn() -> Instant + Send + Sync + 'static,
{
    write_main_branch_jsonl_inner(
        codec,
        path.as_ref(),
        header.as_ref(),
        records,
        Arc::new(clock),
        open_atomic_stage,
    )
}

fn write_main_branch_jsonl_inner<F>(
    codec: &SessionLineCodec,
    path: &Path,
    header: &[u8],
    records: &[Vec<u8>],
    clock: Arc<EncodeClock>,
    open_stage: F,
) -> Result<(), SessionCodecError>
where
    F: FnOnce(&Path) -> io::Result<Box<dyn StagedFile>>,
{
    let policies = codec.policies();
    let mut stream_budget = EncodeBudget::start(policies.stream, None, clock.clone(), 1)?;
    stream_budget.checkpoint(1)?;
    let header = codec.decode_header_slice(header)?;
    preflight_lf_line(
        &header,
        policies.header,
        &mut stream_budget,
        clock.clone(),
        1,
    )?;

    let mut decoded = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        let line_number = index + 2;
        stream_budget.checkpoint(line_number)?;
        let line = codec.decode_record_slice_at(record, line_number, index + 1 == records.len())?;
        preflight_lf_line(
            &line,
            policies.record,
            &mut stream_budget,
            clock.clone(),
            line_number,
        )?;
        decoded.push(line);
    }
    stream_budget.checkpoint(decoded.len() + 1)?;

    // Resource and shape failures are complete before a sibling staging file is opened.
    let mut stage = open_stage(path).map_err(SessionCodecError::io)?;
    write_lf_line(&mut stage, &header)?;
    for line in &decoded {
        write_lf_line(&mut stage, line)?;
    }
    stage.flush().map_err(SessionCodecError::io)?;
    stage.sync_all().map_err(SessionCodecError::io)?;
    stage.publish(path).map_err(SessionCodecError::io)
}

fn preflight_exact_line(
    line: &DecodedSessionLine,
    line_policy: &'static JsonPolicy,
    stream_budget: &mut EncodeBudget,
    clock: Arc<EncodeClock>,
    line_number: usize,
) -> Result<(), SessionCodecError> {
    let bytes = exact_line_len(line, line_number, stream_budget.policy)?;
    preflight_line(bytes, line_policy, stream_budget, clock, line_number)
}

fn preflight_lf_line(
    line: &DecodedSessionLine,
    line_policy: &'static JsonPolicy,
    stream_budget: &mut EncodeBudget,
    clock: Arc<EncodeClock>,
    line_number: usize,
) -> Result<(), SessionCodecError> {
    let bytes = document_len(line, line_number, stream_budget.policy)?
        .checked_add(1)
        .ok_or_else(|| output_limit_error(stream_budget.policy, line_number))?;
    preflight_line(bytes, line_policy, stream_budget, clock, line_number)
}

fn preflight_line(
    bytes: u64,
    line_policy: &'static JsonPolicy,
    stream_budget: &mut EncodeBudget,
    clock: Arc<EncodeClock>,
    line_number: usize,
) -> Result<(), SessionCodecError> {
    stream_budget.checkpoint(line_number)?;
    let mut line_budget = EncodeBudget::start(
        line_policy,
        Some(stream_budget.deadline),
        clock,
        line_number,
    )?;
    line_budget.admit_line(bytes, line_number)?;
    stream_budget.admit_line(bytes, line_number)
}

fn exact_line_len(
    line: &DecodedSessionLine,
    line_number: usize,
    policy: &'static JsonPolicy,
) -> Result<u64, SessionCodecError> {
    document_len(line, line_number, policy)?
        .checked_add(line.framing.byte_len())
        .ok_or_else(|| output_limit_error(policy, line_number))
}

fn document_len(
    line: &DecodedSessionLine,
    line_number: usize,
    policy: &'static JsonPolicy,
) -> Result<u64, SessionCodecError> {
    u64::try_from(line.document.as_document_bytes().len())
        .map_err(|_| output_limit_error(policy, line_number))
}

fn deadline_error(policy: &'static JsonPolicy, line: usize) -> SessionCodecError {
    SessionCodecError::resource(
        JsonErrorKind::DeadlineExceeded {
            policy: policy.name,
        },
        line,
    )
}

fn output_limit_error(policy: &'static JsonPolicy, line: usize) -> SessionCodecError {
    SessionCodecError::resource(
        JsonErrorKind::OutputLimitExceeded {
            policy: policy.name,
            limit: policy.max_output_bytes,
        },
        line,
    )
}

fn work_limit_error(policy: &'static JsonPolicy, line: usize) -> SessionCodecError {
    SessionCodecError::resource(
        JsonErrorKind::WorkLimitExceeded {
            policy: policy.name,
            limit: policy.max_work_units,
        },
        line,
    )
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

fn write_lf_line(
    writer: &mut impl Write,
    line: &DecodedSessionLine,
) -> Result<(), SessionCodecError> {
    writer
        .write_all(line.document.as_document_bytes())
        .map_err(SessionCodecError::io)?;
    writer.write_all(b"\n").map_err(SessionCodecError::io)
}

trait StagedFile: Write {
    fn sync_all(&mut self) -> io::Result<()>;
    fn publish(self: Box<Self>, target: &Path) -> io::Result<()>;
}

struct AtomicStagedFile {
    file: tempfile::NamedTempFile,
}

impl Write for AtomicStagedFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl StagedFile for AtomicStagedFile {
    fn sync_all(&mut self) -> io::Result<()> {
        self.file.as_file().sync_all()
    }

    fn publish(self: Box<Self>, target: &Path) -> io::Result<()> {
        self.file
            .persist(target)
            .map(|_| ())
            .map_err(|error| error.error)
    }
}

fn open_atomic_stage(target: &Path) -> io::Result<Box<dyn StagedFile>> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tempfile::NamedTempFile::new_in(parent)
        .map(|file| Box::new(AtomicStagedFile { file }) as Box<dyn StagedFile>)
}

#[cfg(test)]
pub(super) fn write_main_branch_jsonl_with_fault<P, H>(
    codec: &SessionLineCodec,
    path: P,
    header: H,
    records: &[Vec<u8>],
    fail_after: usize,
) -> Result<(), SessionCodecError>
where
    P: AsRef<Path>,
    H: AsRef<[u8]>,
{
    write_main_branch_jsonl_inner(
        codec,
        path.as_ref(),
        header.as_ref(),
        records,
        Arc::new(Instant::now),
        move |target| {
            let parent = target
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let file = tempfile::NamedTempFile::new_in(parent)?;
            Ok(Box::new(FaultingStagedFile {
                file,
                remaining: fail_after,
            }))
        },
    )
}

#[cfg(test)]
struct FaultingStagedFile {
    file: tempfile::NamedTempFile,
    remaining: usize,
}

#[cfg(test)]
impl Write for FaultingStagedFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::Error::other("injected staging write failure"));
        }
        let accepted = bytes.len().min(self.remaining);
        let written = self.file.write(&bytes[..accepted])?;
        self.remaining = self.remaining.saturating_sub(written);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
impl StagedFile for FaultingStagedFile {
    fn sync_all(&mut self) -> io::Result<()> {
        self.file.as_file().sync_all()
    }

    fn publish(self: Box<Self>, target: &Path) -> io::Result<()> {
        self.file
            .persist(target)
            .map(|_| ())
            .map_err(|error| error.error)
    }
}
