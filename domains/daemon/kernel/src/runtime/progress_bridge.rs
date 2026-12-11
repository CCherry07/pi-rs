use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pi_core::{ContentBlock, Message, StopReason, StreamEvent};
use pi_plugin::channel::{LiveProgressTarget, RunProgressStage, RunProgressView, ThreadKey};
use pi_plugin::{
    AbortHandle, AbortSignal, FrameStyle, Presentation, SemanticColor, StatusIcon, ViewBlock,
    ViewLine, ViewSpan, ViewStyle,
};
use tokio::sync::mpsc;

use super::EngineSharedState;
use super::ipc::DaemonLiveEvent;

const MAX_ASSISTANT_PREVIEW_CHARS: usize = 16_000;
const MAX_RECENT_TOOL_CARDS: usize = 6;
const MAX_THINKING_PREVIEW_CHARS: usize = 400;
const PROGRESS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
const MAX_PROGRESS_CALL_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_PROGRESS_CALL_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) struct AbortOnDrop(pub(super) AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct TrackedToolCard {
    tool_call_id: String,
    args_snippet: String,
    card: Presentation,
    running: bool,
}

struct TrackedRunProgress {
    target: LiveProgressTarget,
    started_at: Instant,
    last_flushed_at: Instant,
    stage: RunProgressStage,
    headline: Option<String>,
    thinking_preview: String,
    assistant_preview: String,
    recent_tools: VecDeque<TrackedToolCard>,
    latest_stream_event: Option<StreamEvent>,
    total_tokens: u64,
    interrupt_action_id: Option<String>,
    interrupted: bool,
    last_assistant_error: Option<String>,
    dirty: bool,
}

impl TrackedRunProgress {
    fn new(
        session_id: &str,
        thread: ThreadKey,
        run_id: String,
        external_message_id: Option<String>,
    ) -> Self {
        let now = Instant::now();
        Self {
            target: LiveProgressTarget {
                thread,
                external_message_id,
                run_id,
            },
            started_at: now,
            last_flushed_at: now,
            stage: RunProgressStage::Starting,
            headline: Some("Starting...".to_owned()),
            thinking_preview: String::new(),
            assistant_preview: String::new(),
            recent_tools: VecDeque::new(),
            latest_stream_event: None,
            total_tokens: 0,
            interrupt_action_id: Some(session_id.to_owned()),
            interrupted: false,
            last_assistant_error: None,
            dirty: true,
        }
    }

    fn append_thinking(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.thinking_preview.push_str(text);
        if self.thinking_preview.len() > MAX_THINKING_PREVIEW_CHARS {
            let char_count = self.thinking_preview.chars().count();
            if char_count > MAX_THINKING_PREVIEW_CHARS {
                let skip = char_count - MAX_THINKING_PREVIEW_CHARS;
                if let Some((byte_idx, _)) = self.thinking_preview.char_indices().nth(skip) {
                    self.thinking_preview = self.thinking_preview[byte_idx..].to_owned();
                }
            }
        }
    }

    fn append_preview(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.assistant_preview.push_str(text);
        if self.assistant_preview.len() > MAX_ASSISTANT_PREVIEW_CHARS {
            let char_count = self.assistant_preview.chars().count();
            if char_count > MAX_ASSISTANT_PREVIEW_CHARS {
                let skip = char_count - MAX_ASSISTANT_PREVIEW_CHARS;
                if let Some((byte_idx, _)) = self.assistant_preview.char_indices().nth(skip) {
                    let tail = self.assistant_preview[byte_idx..].to_owned();
                    self.assistant_preview = format!("…{tail}");
                }
            }
        }
    }

    fn to_view(&self) -> RunProgressView {
        RunProgressView {
            stage: self.stage,
            headline: self.headline.clone(),
            assistant_preview: (!self.assistant_preview.is_empty())
                .then(|| self.assistant_preview.clone()),
            recent_tool_cards: self
                .recent_tools
                .iter()
                .map(|entry| entry.card.clone())
                .collect(),
            latest_stream_event: self.latest_stream_event.clone(),
            elapsed_ms: u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            total_tokens: self.total_tokens,
            interrupt_action_id: self.interrupt_action_id.clone(),
        }
    }
}

pub(super) async fn run_live_progress_bridge(
    state: Arc<EngineSharedState>,
    mut live_rx: mpsc::UnboundedReceiver<DaemonLiveEvent>,
    bridge_stop_signal: AbortSignal,
) {
    let mut active_runs: HashMap<String, TrackedRunProgress> = HashMap::new();
    let period = state
        .options
        .progress_throttle_interval
        .max(Duration::from_millis(10));
    let mut throttle_interval = tokio::time::interval(period);
    throttle_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            () = bridge_stop_signal.wait() => {
                break;
            }
            recv = live_rx.recv() => {
                match recv {
                    Some(event) => {
                        handle_live_progress_event(&state, &mut active_runs, event).await;
                    }
                    None => break,
                }
            }
            _ = throttle_interval.tick() => {
                // Drain any already-queued events (especially `RunFinished`) before flushing
                // non-terminal progress so a stale tick never races ahead of terminal settlement.
                while let Ok(event) = live_rx.try_recv() {
                    handle_live_progress_event(&state, &mut active_runs, event).await;
                }
                flush_dirty_runs(&state, &mut active_runs, &bridge_stop_signal).await;
            }
        }
    }

    // Drain every remaining queued event losslessly so terminal transitions aren't dropped.
    while let Ok(event) = live_rx.try_recv() {
        handle_live_progress_event(&state, &mut active_runs, event).await;
    }

    // Close any still-open non-terminal runs on shutdown without clobbering already-flushed
    // `AwaitingApproval` cards.
    for (_, mut run) in active_runs.drain() {
        if run.stage == RunProgressStage::AwaitingApproval && !run.dirty {
            continue;
        }
        run.stage = RunProgressStage::Interrupted;
        run.headline = Some("Interrupted".to_owned());
        run.interrupt_action_id = None;
        flush_terminal_progress(&state, &mut run).await;
    }
}

async fn handle_live_progress_event(
    state: &EngineSharedState,
    active_runs: &mut HashMap<String, TrackedRunProgress>,
    event: DaemonLiveEvent,
) {
    match event {
        DaemonLiveEvent::RunStarted {
            session_id,
            claim_id,
            thread,
            reply_to_message_id,
        } => {
            let Some(target_thread) = thread.or_else(|| state.host.thread_for_session(&session_id))
            else {
                return;
            };
            let run_id = claim_id.unwrap_or_else(|| session_id.clone());
            if let Some(mut previous) = active_runs.remove(&session_id)
                && previous.target.run_id != run_id
                && !(previous.stage == RunProgressStage::AwaitingApproval && !previous.dirty)
            {
                previous.stage = RunProgressStage::Interrupted;
                previous.headline = Some("Interrupted".to_owned());
                previous.interrupt_action_id = None;
                flush_terminal_progress(state, &mut previous).await;
            }
            active_runs.insert(
                session_id.clone(),
                TrackedRunProgress::new(&session_id, target_thread, run_id, reply_to_message_id),
            );
        }
        DaemonLiveEvent::TextDelta { session_id, delta } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            run.thinking_preview.clear();
            run.append_preview(&delta);
            run.stage = RunProgressStage::StreamingResponse;
            run.headline = Some("Streaming response...".to_owned());
            run.latest_stream_event = Some(StreamEvent::TextDelta {
                content_index: 0,
                delta,
            });
            run.dirty = true;
        }
        DaemonLiveEvent::ThinkingDelta { session_id, delta } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            if run.stage == RunProgressStage::AwaitingApproval {
                return;
            }
            if delta.is_empty() {
                run.thinking_preview.clear();
                run.stage = RunProgressStage::Thinking;
                if run.headline.is_none() || run.headline.as_deref() == Some("Starting...") {
                    run.headline = Some("Thinking...".to_owned());
                }
            } else {
                run.append_thinking(&delta);
                run.stage = RunProgressStage::Thinking;
                let snippet = compact_tail_snippet(&run.thinking_preview, 180);
                run.headline = Some(if snippet.is_empty() {
                    "Thinking...".to_owned()
                } else {
                    snippet
                });
                run.latest_stream_event = Some(StreamEvent::ThinkingDelta {
                    content_index: 0,
                    delta,
                });
            }
            run.dirty = true;
        }
        DaemonLiveEvent::MessageAdded {
            session_id,
            message,
        } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            if let Message::Assistant(assistant) = message.as_ref() {
                run.total_tokens = run
                    .total_tokens
                    .saturating_add(assistant.usage.total_tokens);
                if assistant.stop_reason == StopReason::Aborted {
                    run.interrupted = true;
                    run.last_assistant_error = None;
                } else if assistant.stop_reason == StopReason::Error {
                    run.interrupted = false;
                    run.last_assistant_error = assistant
                        .error_message
                        .clone()
                        .or_else(|| Some("assistant error".to_owned()));
                } else {
                    run.interrupted = false;
                    run.last_assistant_error = None;
                }
                if run.assistant_preview.is_empty() {
                    let fallback_text: String = assistant
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    run.append_preview(&fallback_text);
                }
                run.dirty = true;
            }
        }
        DaemonLiveEvent::ToolStart {
            session_id,
            tool_call_id,
            tool_name,
            args_json,
        } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            let args_snippet = compact_snippet(&args_json, 120);
            let card = build_running_tool_card(&tool_name, &args_snippet);
            if let Some(existing) = run
                .recent_tools
                .iter_mut()
                .find(|entry| entry.tool_call_id == tool_call_id)
            {
                existing.args_snippet = args_snippet;
                existing.card = card;
                existing.running = true;
            } else {
                if run.recent_tools.len() >= MAX_RECENT_TOOL_CARDS {
                    run.recent_tools.pop_front();
                }
                run.recent_tools.push_back(TrackedToolCard {
                    tool_call_id,
                    args_snippet,
                    card,
                    running: true,
                });
            }
            run.stage = RunProgressStage::ExecutingTools;
            run.headline = Some(format!("Running {tool_name}..."));
            run.dirty = true;
        }
        DaemonLiveEvent::ToolEnd {
            session_id,
            tool_call_id,
            tool_name,
            output_preview,
            is_error,
        } => {
            let Some(run) = ensure_tracked_run(state, active_runs, &session_id, None) else {
                return;
            };
            let output_snippet = compact_snippet(&output_preview, 240);
            if let Some(existing) = run
                .recent_tools
                .iter_mut()
                .find(|entry| entry.tool_call_id == tool_call_id)
            {
                existing.card = build_finished_tool_card(
                    &tool_name,
                    &existing.args_snippet,
                    &output_snippet,
                    is_error,
                );
                existing.running = false;
            } else {
                if run.recent_tools.len() >= MAX_RECENT_TOOL_CARDS {
                    run.recent_tools.pop_front();
                }
                run.recent_tools.push_back(TrackedToolCard {
                    tool_call_id,
                    args_snippet: String::new(),
                    card: build_finished_tool_card(&tool_name, "", &output_snippet, is_error),
                    running: false,
                });
            }
            if !run.recent_tools.iter().any(|entry| entry.running) {
                run.stage = RunProgressStage::Thinking;
                run.headline = Some("Thinking...".to_owned());
            }
            run.dirty = true;
        }
        DaemonLiveEvent::ApprovalRequested {
            session_id,
            approval,
        } => {
            let Some(run) =
                ensure_tracked_run(state, active_runs, &session_id, approval.thread.clone())
            else {
                return;
            };
            run.stage = RunProgressStage::AwaitingApproval;
            run.headline = Some(format!("Awaiting approval: {}", approval.summary));
            run.interrupt_action_id = None;
            run.dirty = true;
            flush_terminal_progress(state, run).await;
        }
        DaemonLiveEvent::ApprovalResolved { .. } => {}
        DaemonLiveEvent::RunFinished {
            session_id,
            deferred_for_approval,
            error,
            ..
        } => {
            let Some(mut run) = active_runs.remove(&session_id) else {
                return;
            };
            if deferred_for_approval {
                if run.stage == RunProgressStage::AwaitingApproval && !run.dirty {
                    return;
                }
                run.stage = RunProgressStage::AwaitingApproval;
                if run.headline.is_none() {
                    run.headline = Some("Awaiting approval".to_owned());
                }
            } else if run.interrupted || error.as_deref().is_some_and(is_interrupt_error) {
                run.stage = RunProgressStage::Interrupted;
                run.headline = error.or_else(|| Some("Interrupted".to_owned()));
            } else if let Some(err_msg) = error.or_else(|| run.last_assistant_error.take()) {
                run.stage = RunProgressStage::Failed;
                run.headline = Some(err_msg);
            } else {
                run.stage = RunProgressStage::Completed;
                run.headline = Some("Completed".to_owned());
            }
            run.interrupt_action_id = None;
            flush_terminal_progress(state, &mut run).await;
        }
    }
}

fn ensure_tracked_run<'a>(
    state: &EngineSharedState,
    active_runs: &'a mut HashMap<String, TrackedRunProgress>,
    session_id: &str,
    fallback_thread: Option<ThreadKey>,
) -> Option<&'a mut TrackedRunProgress> {
    if !active_runs.contains_key(session_id) {
        let thread = fallback_thread.or_else(|| state.host.thread_for_session(session_id))?;
        active_runs.insert(
            session_id.to_owned(),
            TrackedRunProgress::new(session_id, thread, session_id.to_owned(), None),
        );
    }
    active_runs.get_mut(session_id)
}

fn progress_call_timeout(state: &EngineSharedState) -> Duration {
    state
        .options
        .channel_drain_timeout
        .min(MAX_PROGRESS_CALL_TIMEOUT)
        .max(MIN_PROGRESS_CALL_TIMEOUT)
}

async fn flush_dirty_runs(
    state: &EngineSharedState,
    active_runs: &mut HashMap<String, TrackedRunProgress>,
    bridge_stop_signal: &AbortSignal,
) {
    for run in active_runs.values_mut() {
        if bridge_stop_signal.is_aborted() {
            break;
        }
        let heartbeat_due = !matches!(
            run.stage,
            RunProgressStage::AwaitingApproval
                | RunProgressStage::Completed
                | RunProgressStage::Failed
                | RunProgressStage::Interrupted
        ) && run.last_flushed_at.elapsed() >= PROGRESS_HEARTBEAT_INTERVAL;
        if run.dirty || heartbeat_due {
            flush_non_terminal_progress(state, run, bridge_stop_signal.child()).await;
        }
    }
}

async fn flush_non_terminal_progress(
    state: &EngineSharedState,
    run: &mut TrackedRunProgress,
    signal: AbortSignal,
) {
    run.dirty = false;
    run.last_flushed_at = Instant::now();
    let supports_live_progress = state
        .channel_driver
        .capabilities(&run.target.thread.channel_id)
        .is_some_and(|caps| caps.live_progress);
    if !supports_live_progress {
        return;
    }
    let view = run.to_view();
    let _ = tokio::time::timeout(
        progress_call_timeout(state),
        state
            .channel_driver
            .update_live_progress(&run.target, &view, signal),
    )
    .await;
}

/// Flushes a terminal stage (`AwaitingApproval`, `Completed`, `Failed`, `Interrupted`) using
/// an independent fresh [`AbortHandle`] + bounded timeout so daemon shutdown cannot cancel an
/// already-started terminal close mid-flight.
async fn flush_terminal_progress(state: &EngineSharedState, run: &mut TrackedRunProgress) {
    run.dirty = false;
    let supports_live_progress = state
        .channel_driver
        .capabilities(&run.target.thread.channel_id)
        .is_some_and(|caps| caps.live_progress);
    if !supports_live_progress {
        return;
    }
    let view = run.to_view();
    let (call_abort, call_signal) = AbortHandle::new();
    if tokio::time::timeout(
        progress_call_timeout(state),
        state
            .channel_driver
            .update_live_progress(&run.target, &view, call_signal),
    )
    .await
    .is_err()
    {
        call_abort.abort();
    }
}

fn is_interrupt_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("interrupted")
        || lower.contains("aborted")
        || lower.contains("cancelled")
        || lower.contains("canceled")
}

fn compact_snippet(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_owned()
    } else {
        let truncated: String = trimmed.chars().take(max_chars).collect();
        format!("{truncated}…")
    }
}

fn compact_tail_snippet(raw: &str, max_chars: usize) -> String {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return String::new();
    }
    let count = normalized.chars().count();
    if count <= max_chars {
        normalized
    } else {
        let skip = count - max_chars;
        if let Some((byte_idx, _)) = normalized.char_indices().nth(skip) {
            format!("…{}", &normalized[byte_idx..])
        } else {
            normalized
        }
    }
}

fn build_tool_header(tool_name: &str, args_snippet: &str) -> ViewLine {
    let mut spans = vec![ViewSpan::styled(
        tool_name,
        ViewStyle::semantic(SemanticColor::ToolTitle).bold(),
    )];
    if !args_snippet.is_empty() {
        spans.push(ViewSpan::styled(
            format!(" {args_snippet}"),
            ViewStyle::semantic(SemanticColor::Muted),
        ));
    }
    ViewLine::new(spans)
}

fn build_running_tool_card(tool_name: &str, args_snippet: &str) -> Presentation {
    Presentation {
        frame: FrameStyle::Plain,
        icon: Some(StatusIcon::spinner(ViewStyle::semantic(
            SemanticColor::Accent,
        ))),
        header: build_tool_header(tool_name, args_snippet),
        body: Vec::new(),
        footer: None,
        collapsible: true,
    }
}

fn build_finished_tool_card(
    tool_name: &str,
    args_snippet: &str,
    output_snippet: &str,
    is_error: bool,
) -> Presentation {
    let icon = if is_error {
        StatusIcon::symbol("✗", ViewStyle::semantic(SemanticColor::Error))
    } else {
        StatusIcon::symbol("✓", ViewStyle::semantic(SemanticColor::Success))
    };
    let body = if output_snippet.is_empty() {
        Vec::new()
    } else {
        vec![ViewBlock::Paragraph {
            text: output_snippet.to_owned(),
            style: ViewStyle::semantic(if is_error {
                SemanticColor::Error
            } else {
                SemanticColor::ToolOutput
            }),
            max_lines: Some(3),
            tail: false,
        }]
    };
    Presentation {
        frame: FrameStyle::Plain,
        icon: Some(icon),
        header: build_tool_header(tool_name, args_snippet),
        body,
        footer: None,
        collapsible: true,
    }
}
