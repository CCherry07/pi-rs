use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::diagnostics::StderrCapture;
use crate::peer::{McpOutbound, McpPeerChannels, McpPeerError};
use crate::transport::McpTransportIncoming;

use crate::protocol::{McpIncoming, McpProtocolCodec};

use super::encode_outbound;

const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const STDIN_CLOSE_GRACE: Duration = Duration::from_millis(500);
const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(crate) enum StdioDiagnostic {
    Oversized,
    Malformed(#[allow(dead_code)] String),
    Incomplete,
}

#[derive(Debug)]
pub(crate) enum StdioLineEvent {
    Message(Box<McpIncoming>),
    Diagnostic(StdioDiagnostic),
}

pub(crate) struct StdioLineDecoder {
    codec: McpProtocolCodec,
    limit: usize,
    pending: Vec<u8>,
    discarding: bool,
}

impl StdioLineDecoder {
    pub(crate) fn with_limit(limit: usize) -> Self {
        assert!(limit > 0, "MCP stdio line limit must be non-zero");
        Self {
            codec: McpProtocolCodec::standard(),
            limit,
            pending: Vec::new(),
            discarding: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<StdioLineEvent> {
        let mut events = Vec::new();
        let mut start = 0;
        while start < bytes.len() {
            let Some(relative_lf) = bytes[start..].iter().position(|byte| *byte == b'\n') else {
                self.push_fragment(&bytes[start..], &mut events);
                break;
            };
            let end = start + relative_lf;
            self.push_fragment(&bytes[start..end], &mut events);
            if self.discarding {
                self.discarding = false;
                self.pending.clear();
            } else {
                self.decode_line(&mut events);
            }
            start = end + 1;
        }
        events
    }

    pub(crate) fn finish(&mut self) -> Vec<StdioLineEvent> {
        if self.discarding {
            self.discarding = false;
            self.pending.clear();
            return Vec::new();
        }
        if self.pending.is_empty() {
            return Vec::new();
        }
        let whitespace =
            std::str::from_utf8(&self.pending).is_ok_and(|text| text.trim().is_empty());
        self.pending.clear();
        if whitespace {
            Vec::new()
        } else {
            vec![StdioLineEvent::Diagnostic(StdioDiagnostic::Incomplete)]
        }
    }

    fn push_fragment(&mut self, fragment: &[u8], events: &mut Vec<StdioLineEvent>) {
        if self.discarding || fragment.is_empty() {
            return;
        }
        let remaining = self.limit.saturating_sub(self.pending.len());
        if fragment.len() <= remaining {
            self.pending.extend_from_slice(fragment);
            return;
        }
        self.pending.extend_from_slice(&fragment[..remaining]);
        self.discarding = true;
        events.push(StdioLineEvent::Diagnostic(StdioDiagnostic::Oversized));
    }

    fn decode_line(&mut self, events: &mut Vec<StdioLineEvent>) {
        if self.pending.last() == Some(&b'\r') {
            self.pending.pop();
        }
        let line = std::mem::take(&mut self.pending);
        if line.is_empty() || std::str::from_utf8(&line).is_ok_and(|text| text.trim().is_empty()) {
            return;
        }
        match self.codec.decode(line) {
            Ok(message) => events.push(StdioLineEvent::Message(Box::new(message))),
            Err(error) => events.push(StdioLineEvent::Diagnostic(StdioDiagnostic::Malformed(
                error.to_string(),
            ))),
        }
    }
}

pub(crate) fn frame_outbound(outbound: &McpOutbound) -> Result<Vec<u8>, McpPeerError> {
    let encoded = encode_outbound(outbound)?;
    let mut frame = Vec::with_capacity(encoded.len() + 1);
    frame.extend_from_slice(&encoded);
    frame.push(b'\n');
    Ok(frame)
}

type DiagnosticSink = Arc<dyn Fn(&StdioDiagnostic) + Send + Sync>;

pub(crate) struct StdioTransport {
    command: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    env: HashMap<String, String>,
    inherit_env: bool,
    max_line_bytes: usize,
    close_timeout: Duration,
    stderr: StderrCapture,
    diagnostics: Option<DiagnosticSink>,
    started: Option<oneshot::Sender<u32>>,
}

impl StdioTransport {
    pub(crate) fn new(command: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            command: command.into(),
            args,
            cwd: None,
            env: HashMap::new(),
            inherit_env: true,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            close_timeout: DEFAULT_CLOSE_TIMEOUT,
            stderr: StderrCapture::default(),
            diagnostics: None,
            started: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_close_timeout(mut self, timeout: Duration) -> Self {
        self.close_timeout = timeout;
        self
    }

    pub(crate) fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub(crate) fn with_env(mut self, env: HashMap<String, String>) -> Self {
        self.env = env;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_inherit_env(mut self, inherit_env: bool) -> Self {
        self.inherit_env = inherit_env;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_max_line_bytes(mut self, max_line_bytes: usize) -> Self {
        assert!(max_line_bytes > 0, "MCP stdio line limit must be non-zero");
        self.max_line_bytes = max_line_bytes;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_diagnostics(mut self, diagnostics: DiagnosticSink) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    pub(crate) fn with_stderr(mut self, stderr: StderrCapture) -> Self {
        self.stderr = stderr;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_started(mut self, started: oneshot::Sender<u32>) -> Self {
        self.started = Some(started);
        self
    }

    pub(crate) async fn run(
        mut self,
        channels: McpPeerChannels,
        inbound: mpsc::Sender<McpTransportIncoming>,
        cancellation: CancellationToken,
    ) -> Result<(), McpPeerError> {
        let mut command = Command::new(&self.command);
        command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        if !self.inherit_env {
            command.env_clear();
        }
        command.envs(&self.env);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|error| McpPeerError::Transport(format!("stdio spawn failed: {error}")))?;
        let pid = child
            .id()
            .ok_or_else(|| McpPeerError::Transport("stdio child has no process ID".to_owned()))?;
        let mut process_guard = ProcessTreeGuard::new(pid);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpPeerError::Transport("stdio child has no stdin".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpPeerError::Transport("stdio child has no stdout".to_owned()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| McpPeerError::Transport("stdio child has no stderr".to_owned()))?;
        self.stderr.start(stderr);
        if let Some(started) = self.started.take() {
            let _ = started.send(pid);
        }

        let writer_stop = CancellationToken::new();
        let reader_abort = CancellationToken::new();
        let mut writer = OwnedTask::spawn(write_loop(
            stdin,
            channels,
            cancellation.clone(),
            writer_stop.clone(),
        ));
        let mut reader = OwnedTask::spawn(read_loop(
            stdout,
            inbound,
            self.max_line_bytes,
            self.diagnostics.clone(),
            cancellation.clone(),
            reader_abort.clone(),
        ));
        let mut terminal = None;
        let mut writer_done = None;
        let mut reader_done = None;
        let mut child_reaped = false;
        let mut requested_shutdown = false;
        tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                requested_shutdown = true;
            },
            result = &mut reader => {
                reader_done = Some(join_result("stdout", result));
            }
            result = &mut writer => {
                writer_done = Some(join_result("stdin", result));
            }
            result = child.wait() => {
                match result {
                    Ok(_) => child_reaped = true,
                    Err(error) => {
                        terminal = Some(McpPeerError::Transport(format!("stdio wait failed: {error}")));
                    }
                }
            }
        }
        writer_stop.cancel();

        for result in [&reader_done, &writer_done].into_iter().flatten() {
            if let Err(error) = result
                && terminal.is_none()
            {
                terminal = Some(error.clone());
            }
        }

        let grace = STDIN_CLOSE_GRACE.min(self.close_timeout);
        let grace_started = tokio::time::Instant::now();
        if writer_done.is_none()
            && let Ok(result) = tokio::time::timeout(grace, &mut writer).await
        {
            writer_done = Some(join_result("stdin", result));
        }
        if let Some(Err(error)) = &writer_done {
            terminal = Some(error.clone());
        }
        tokio::time::sleep(grace.saturating_sub(grace_started.elapsed())).await;

        let mut reaped = child_reaped;
        if !reaped {
            match child.try_wait() {
                Ok(status) => reaped = status.is_some(),
                Err(error) if terminal.is_none() => {
                    terminal = Some(McpPeerError::Transport(format!(
                        "stdio wait failed: {error}"
                    )));
                }
                Err(_) => {}
            }
        }
        if !signal_process_tree(pid, TreeSignal::Terminate) {
            let _ = child.start_kill();
        }
        let settled = tokio::time::timeout(self.close_timeout, async {
            loop {
                if !reaped {
                    reaped = child
                        .try_wait()
                        .map_err(|error| {
                            McpPeerError::Transport(format!("stdio wait failed: {error}"))
                        })?
                        .is_some();
                }
                if reaped
                    && reader.is_finished()
                    && writer.is_finished()
                    && !process_tree_exists(pid)
                {
                    return Ok::<(), McpPeerError>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if let Ok(Err(error)) = &settled
            && terminal.is_none()
        {
            terminal = Some(error.clone());
        }
        if !matches!(settled, Ok(Ok(()))) {
            signal_process_tree(pid, TreeSignal::Kill);
            let _ = child.start_kill();
        }
        if !reaped {
            match child.wait().await {
                Ok(_) => reaped = true,
                Err(error) if terminal.is_none() => {
                    terminal = Some(McpPeerError::Transport(format!(
                        "stdio wait failed: {error}"
                    )));
                }
                Err(_) => {}
            }
        }

        writer_stop.cancel();
        if writer_done.is_none() {
            writer_done = Some(settle_task("stdin", &mut writer).await);
        }
        if reader_done.is_none() {
            reader_done = Some(
                match tokio::time::timeout(self.close_timeout, &mut reader).await {
                    Ok(result) => join_result("stdout", result),
                    Err(_) => {
                        reader_abort.cancel();
                        settle_task("stdout", &mut reader).await
                    }
                },
            );
        }
        for result in [writer_done, reader_done].into_iter().flatten() {
            if let Err(error) = result
                && terminal.is_none()
            {
                terminal = Some(error);
            }
        }
        self.stderr.finish().await;
        if reaped && !process_tree_exists(pid) {
            process_guard.disarm();
        }
        match terminal {
            Some(error) if !requested_shutdown => Err(error),
            _ => Ok(()),
        }
    }
}

async fn write_loop(
    mut stdin: ChildStdin,
    mut channels: McpPeerChannels,
    cancellation: CancellationToken,
    local: CancellationToken,
) -> Result<(), McpPeerError> {
    loop {
        let outbound = tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            () = local.cancelled() => break,
            outbound = channels.control_rx.recv() => outbound,
            outbound = channels.data_rx.recv() => outbound,
        };
        let Some(outbound) = outbound else {
            break;
        };
        if matches!(&outbound, McpOutbound::Request { dispatch, .. } if dispatch.is_cancelled()) {
            continue;
        }
        let frame = frame_outbound(&outbound)?;
        stdin
            .write_all(&frame)
            .await
            .map_err(|error| McpPeerError::Transport(format!("stdio write failed: {error}")))?;
    }
    stdin
        .shutdown()
        .await
        .map_err(|error| McpPeerError::Transport(format!("stdio close failed: {error}")))
}

async fn read_loop(
    mut stdout: ChildStdout,
    inbound: mpsc::Sender<McpTransportIncoming>,
    max_line_bytes: usize,
    diagnostics: Option<DiagnosticSink>,
    cancellation: CancellationToken,
    forced_abort: CancellationToken,
) -> Result<(), McpPeerError> {
    let mut decoder = StdioLineDecoder::with_limit(max_line_bytes);
    let mut buffer = [0_u8; 8192];
    loop {
        let read = tokio::select! {
            biased;
            () = forced_abort.cancelled() => return Ok(()),
            read = stdout.read(&mut buffer) => read,
        }
        .map_err(|error| McpPeerError::Transport(format!("stdio read failed: {error}")))?;
        if read == 0 {
            publish_events(
                decoder.finish(),
                &inbound,
                diagnostics.as_ref(),
                &cancellation,
                &forced_abort,
            )
            .await?;
            return Ok(());
        }
        publish_events(
            decoder.push(&buffer[..read]),
            &inbound,
            diagnostics.as_ref(),
            &cancellation,
            &forced_abort,
        )
        .await?;
    }
}

async fn publish_events(
    events: Vec<StdioLineEvent>,
    inbound: &mpsc::Sender<McpTransportIncoming>,
    diagnostics: Option<&DiagnosticSink>,
    cancellation: &CancellationToken,
    forced_abort: &CancellationToken,
) -> Result<(), McpPeerError> {
    for event in events {
        match event {
            StdioLineEvent::Message(message) => {
                tokio::select! {
                    biased;
                    () = forced_abort.cancelled() => return Ok(()),
                    () = cancellation.cancelled() => continue,
                    result = inbound.send(McpTransportIncoming::unassociated(*message)) => {
                        result.map_err(|_| McpPeerError::TransportClosed)?;
                    }
                }
            }
            StdioLineEvent::Diagnostic(diagnostic) => {
                if let Some(sink) = diagnostics {
                    sink(&diagnostic);
                }
            }
        }
    }
    Ok(())
}

fn join_result(
    task: &'static str,
    result: Result<Result<(), McpPeerError>, tokio::task::JoinError>,
) -> Result<(), McpPeerError> {
    result.unwrap_or_else(|error| {
        Err(McpPeerError::Transport(format!(
            "stdio {task} task failed: {error}"
        )))
    })
}

async fn settle_task(
    task: &'static str,
    handle: &mut OwnedTask<Result<(), McpPeerError>>,
) -> Result<(), McpPeerError> {
    if !handle.is_finished() {
        handle.abort();
    }
    join_result(task, handle.await)
}

struct OwnedTask<T> {
    handle: JoinHandle<T>,
}

impl<T> OwnedTask<T> {
    fn spawn(future: impl Future<Output = T> + Send + 'static) -> Self
    where
        T: Send + 'static,
    {
        Self {
            handle: tokio::spawn(future),
        }
    }

    fn abort(&self) {
        self.handle.abort();
    }

    fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

impl<T> Future for OwnedTask<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.handle).poll(context)
    }
}

impl<T> Drop for OwnedTask<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[derive(Clone, Copy)]
enum TreeSignal {
    Terminate,
    Kill,
}

struct ProcessTreeGuard {
    pid: u32,
    armed: bool,
}

impl ProcessTreeGuard {
    fn new(pid: u32) -> Self {
        Self { pid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        if self.armed {
            signal_process_tree(self.pid, TreeSignal::Kill);
        }
    }
}

#[cfg(unix)]
fn signal_process_tree(pid: u32, signal: TreeSignal) -> bool {
    let signal = match signal {
        TreeSignal::Terminate => "-TERM",
        TreeSignal::Kill => "-KILL",
    };
    let group = std::process::Command::new("kill")
        .args([signal, "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    group
        || std::process::Command::new("kill")
            .args([signal, "--", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

#[cfg(unix)]
fn process_tree_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(windows)]
fn signal_process_tree(pid: u32, _signal: TreeSignal) -> bool {
    std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(windows)]
fn process_tree_exists(_pid: u32) -> bool {
    false
}
