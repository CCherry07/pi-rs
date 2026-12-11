//! Lightweight `pi attach` Ratatui console over `daemon.sock` and `--takeover` local worktree resume handoff.

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use pi_coding::{SessionHeaderWorkspaceExt, WorkspaceSpec};
use pi_core::{ContentBlock, Message};
use pi_daemon::{
    DaemonError, DaemonIpcClient, DaemonLiveEvent, DaemonSessionEventStream, DaemonSessionSnapshot,
    DaemonSessionSummary, PendingApproval,
};
use pi_plugin::channel::ThreadKey;
use pi_plugin::{
    EmptyActivityLookup, PresentationPreferences, PresentationRegistry, ToolPresentationContext,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::cli::Cli;
use crate::markdown::{MarkdownRenderOptions, MarkdownTheme, render_with_options};
use crate::tui::theme::{FgToken, Theme};
use crate::tui::tool_renderers::{ToolRenderInput, render_tool_card_with_images};
use crate::tui::{InputStream, TerminalSession, ToolState, render_standalone_tool_presentation};

/// Resolved local `--resume` handoff target returned after releasing a daemon session lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TakeoverResumeTarget {
    pub(crate) session_id: String,
    pub(crate) thread: ThreadKey,
    pub(crate) worktree_cwd: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) session_jsonl_path: PathBuf,
}

/// Terminal outcome of a `pi attach` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AttachExit {
    /// Cleanly detached from `daemon.sock`, leaving the background daemon session alive.
    Detached,
    /// Released the daemon lease and requested an in-process local `--resume` in `worktree_cwd`.
    Takeover(TakeoverResumeTarget),
}

/// Pure UI/IPC action emitted by [`AttachApp::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AttachCommand {
    Subscribe {
        target: String,
    },
    Approve {
        approval_id: String,
    },
    Reject {
        approval_id: String,
        reason: Option<String>,
    },
    Dismiss {
        approval_id: String,
    },
    Revise {
        approval_id: String,
        instruction: String,
    },
    Steer {
        target: String,
        text: String,
    },
    Interrupt {
        target: String,
    },
    Takeover {
        target: String,
    },
    Detach,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApprovalModalMode {
    Choice,
    ReviseInput { draft: String },
}

#[derive(Debug, Clone)]
enum TranscriptEntry {
    User {
        text: String,
    },
    Assistant {
        text: String,
        error_message: Option<String>,
    },
    Tool {
        tool_call_id: String,
        tool_name: String,
        args_json: String,
        output: Option<String>,
        state: ToolState,
        duration_ms: Option<f64>,
    },
    Notice {
        text: String,
        is_error: bool,
    },
}

struct AttachSelectorView {
    sessions: Vec<DaemonSessionSummary>,
    selected: usize,
    takeover_on_select: bool,
}

struct AttachSessionView {
    session_id: String,
    thread: ThreadKey,
    workspace: Option<String>,
    cwd: PathBuf,
    worktree_path: Option<PathBuf>,
    branch: Option<String>,
    is_running: bool,
    entries: Vec<TranscriptEntry>,
    streaming_assistant: String,
    pending_approvals: Vec<PendingApproval>,
    modal_mode: ApprovalModalMode,
    composer: String,
    tools_expanded: bool,
    scroll_from_bottom: usize,
    last_viewport_height: usize,
}

impl AttachSessionView {
    fn from_snapshot(snapshot: DaemonSessionSnapshot) -> Self {
        let mut view = Self {
            session_id: snapshot.session_id,
            thread: snapshot.thread,
            workspace: snapshot.workspace,
            cwd: snapshot.cwd,
            worktree_path: snapshot.worktree_path,
            branch: snapshot.branch,
            is_running: snapshot.is_running,
            entries: Vec::new(),
            streaming_assistant: String::new(),
            pending_approvals: snapshot.pending_approvals,
            modal_mode: ApprovalModalMode::Choice,
            composer: String::new(),
            tools_expanded: false,
            scroll_from_bottom: 0,
            last_viewport_height: 20,
        };
        for message in &snapshot.messages {
            view.ingest_message(message);
        }
        view
    }

    fn effective_worktree_display(&self) -> String {
        self.worktree_path
            .as_ref()
            .unwrap_or(&self.cwd)
            .display()
            .to_string()
    }

    fn ingest_message(&mut self, message: &Message) {
        match message {
            Message::System(_) => {}
            Message::User(user) => {
                let text = blocks_to_display_text(&user.content);
                if !text.trim().is_empty() {
                    self.entries.push(TranscriptEntry::User { text });
                }
            }
            Message::Custom(custom) => {
                if custom.display {
                    let blocks = custom.content.to_blocks();
                    let text = blocks_to_display_text(&blocks);
                    if !text.trim().is_empty() {
                        self.entries.push(TranscriptEntry::Notice {
                            text,
                            is_error: false,
                        });
                    }
                }
            }
            Message::Assistant(assistant) => {
                self.streaming_assistant.clear();
                let text = blocks_to_display_text(&assistant.content);
                if !text.trim().is_empty() || assistant.error_message.is_some() {
                    self.entries.push(TranscriptEntry::Assistant {
                        text,
                        error_message: assistant.error_message.clone(),
                    });
                }
                for block in &assistant.content {
                    if let ContentBlock::ToolCall(call) = block {
                        let call_id = call.id.to_string();
                        let raw_args = call.arguments.get().to_owned();
                        if let Some(TranscriptEntry::Tool { args_json, .. }) = self
                            .entries
                            .iter_mut()
                            .rev()
                            .find(|entry| matches!(entry, TranscriptEntry::Tool { tool_call_id, .. } if tool_call_id == &call_id))
                        {
                            if args_json.is_empty() || args_json == "{}" {
                                *args_json = raw_args;
                            }
                        } else {
                            self.entries.push(TranscriptEntry::Tool {
                                tool_call_id: call_id,
                                tool_name: call.name.clone(),
                                args_json: raw_args,
                                output: None,
                                state: ToolState::Pending,
                                duration_ms: None,
                            });
                        }
                    }
                }
            }
            Message::ToolResult(result) => {
                let output_text = blocks_to_display_text(&result.content);
                let next_state = if result.is_error {
                    ToolState::Failed(output_text.clone())
                } else {
                    ToolState::Succeeded
                };
                let call_id = result.tool_call_id.to_string();
                let dur = result.duration_ms.map(|ms| ms as f64);
                if let Some(TranscriptEntry::Tool {
                    output,
                    state,
                    duration_ms,
                    ..
                }) = self.entries.iter_mut().rev().find(|entry| {
                    matches!(entry, TranscriptEntry::Tool { tool_call_id, .. } if tool_call_id == &call_id)
                }) {
                    *output = (!output_text.is_empty()).then_some(output_text);
                    *state = next_state;
                    if dur.is_some() {
                        *duration_ms = dur;
                    }
                } else {
                    self.entries.push(TranscriptEntry::Tool {
                        tool_call_id: call_id,
                        tool_name: result.tool_name.clone(),
                        args_json: "{}".to_owned(),
                        output: (!output_text.is_empty()).then_some(output_text),
                        state: next_state,
                        duration_ms: dur,
                    });
                }
            }
        }
    }

    fn remove_pending_approval(&mut self, approval_id: &str) {
        self.pending_approvals
            .retain(|appr| appr.approval_id != approval_id);
        if self.pending_approvals.is_empty() {
            self.modal_mode = ApprovalModalMode::Choice;
        }
    }

    fn scroll_up(&mut self, lines: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
    }
}

enum AttachScreen {
    Selector(AttachSelectorView),
    Session(Box<AttachSessionView>),
}

#[derive(Debug, Clone)]
struct StatusBanner {
    text: String,
    is_error: bool,
}

/// Decoupled lightweight Ratatui view state machine for `pi attach`.
pub(crate) struct AttachApp {
    screen: AttachScreen,
    theme: Theme,
    presenters: PresentationRegistry,
    status: Option<StatusBanner>,
}

impl AttachApp {
    pub(crate) fn from_snapshot(snapshot: DaemonSessionSnapshot) -> Self {
        Self {
            screen: AttachScreen::Session(Box::new(AttachSessionView::from_snapshot(snapshot))),
            theme: Theme::builtin_dark(),
            presenters: pi_coding::builtin_tool_presenters(),
            status: None,
        }
    }

    pub(crate) fn from_selector(
        sessions: Vec<DaemonSessionSummary>,
        takeover_on_select: bool,
    ) -> Self {
        Self {
            screen: AttachScreen::Selector(AttachSelectorView {
                sessions,
                selected: 0,
                takeover_on_select,
            }),
            theme: Theme::builtin_dark(),
            presenters: pi_coding::builtin_tool_presenters(),
            status: None,
        }
    }

    pub(crate) fn set_snapshot(&mut self, snapshot: DaemonSessionSnapshot) {
        self.screen = AttachScreen::Session(Box::new(AttachSessionView::from_snapshot(snapshot)));
        self.status = None;
    }

    pub(crate) fn set_status_notice(&mut self, message: impl Into<String>) {
        self.status = Some(StatusBanner {
            text: message.into(),
            is_error: false,
        });
    }

    pub(crate) fn set_status_error(&mut self, message: impl Into<String>) {
        self.status = Some(StatusBanner {
            text: message.into(),
            is_error: true,
        });
    }

    pub(crate) fn apply_live_event(&mut self, event: DaemonLiveEvent) {
        let AttachScreen::Session(view) = &mut self.screen else {
            return;
        };
        if event.session_id() != view.session_id {
            return;
        }

        match event {
            DaemonLiveEvent::TextDelta { delta, .. } => {
                view.is_running = true;
                view.streaming_assistant.push_str(&delta);
            }
            DaemonLiveEvent::ThinkingDelta { .. } => {
                view.is_running = true;
            }
            DaemonLiveEvent::MessageAdded { message, .. } => {
                view.ingest_message(&message);
            }
            DaemonLiveEvent::ToolStart {
                tool_call_id,
                tool_name,
                args_json,
                ..
            } => {
                view.is_running = true;
                if let Some(TranscriptEntry::Tool {
                    args_json: existing_args,
                    state,
                    ..
                }) = view.entries.iter_mut().rev().find(|entry| {
                    matches!(entry, TranscriptEntry::Tool { tool_call_id: id, .. } if id == &tool_call_id)
                }) {
                    if !args_json.is_empty() {
                        *existing_args = args_json;
                    }
                    *state = ToolState::Running;
                } else {
                    view.entries.push(TranscriptEntry::Tool {
                        tool_call_id,
                        tool_name,
                        args_json,
                        output: None,
                        state: ToolState::Running,
                        duration_ms: None,
                    });
                }
            }
            DaemonLiveEvent::ToolEnd {
                tool_call_id,
                tool_name,
                output_preview,
                is_error,
                ..
            } => {
                let next_state = if is_error {
                    ToolState::Failed(output_preview.clone())
                } else {
                    ToolState::Succeeded
                };
                if let Some(TranscriptEntry::Tool { output, state, .. }) =
                    view.entries.iter_mut().rev().find(|entry| {
                        matches!(entry, TranscriptEntry::Tool { tool_call_id: id, .. } if id == &tool_call_id)
                    })
                {
                    *output = (!output_preview.is_empty()).then_some(output_preview);
                    *state = next_state;
                } else {
                    view.entries.push(TranscriptEntry::Tool {
                        tool_call_id,
                        tool_name,
                        args_json: "{}".to_owned(),
                        output: (!output_preview.is_empty()).then_some(output_preview),
                        state: next_state,
                        duration_ms: None,
                    });
                }
            }
            DaemonLiveEvent::ApprovalRequested { approval, .. } => {
                let incoming = *approval;
                if let Some(existing) = view
                    .pending_approvals
                    .iter_mut()
                    .find(|item| item.approval_id == incoming.approval_id)
                {
                    *existing = incoming;
                } else {
                    view.pending_approvals.push(incoming);
                }
            }
            DaemonLiveEvent::ApprovalResolved { approval, .. } => {
                view.remove_pending_approval(&approval.approval_id);
            }
            DaemonLiveEvent::RunStarted { .. } => {
                view.is_running = true;
            }
            DaemonLiveEvent::RunFinished {
                deferred_for_approval,
                error,
                ..
            } => {
                view.is_running = false;
                if !view.streaming_assistant.trim().is_empty() {
                    let partial = std::mem::take(&mut view.streaming_assistant);
                    view.entries.push(TranscriptEntry::Assistant {
                        text: partial,
                        error_message: None,
                    });
                } else {
                    view.streaming_assistant.clear();
                }
                if let Some(err) = error {
                    view.entries.push(TranscriptEntry::Notice {
                        text: err,
                        is_error: true,
                    });
                }
                if deferred_for_approval {
                    self.status = Some(StatusBanner {
                        text: "Run paused awaiting tool approval".to_owned(),
                        is_error: false,
                    });
                }
            }
        }
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        let sanitized = text.replace(['\r', '\n'], " ");
        let AttachScreen::Session(view) = &mut self.screen else {
            return;
        };
        if !view.pending_approvals.is_empty() {
            if let ApprovalModalMode::ReviseInput { draft } = &mut view.modal_mode {
                draft.push_str(&sanitized);
            }
            return;
        }
        view.composer.push_str(&sanitized);
    }

    pub(crate) fn handle_mouse(&mut self, mouse: MouseEvent) {
        let AttachScreen::Session(view) = &mut self.screen else {
            return;
        };
        match mouse.kind {
            MouseEventKind::ScrollUp => view.scroll_up(3),
            MouseEventKind::ScrollDown => view.scroll_down(3),
            _ => {}
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Option<AttachCommand> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match &mut self.screen {
            AttachScreen::Selector(selector) => match key.code {
                KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                    if !selector.sessions.is_empty() {
                        selector.selected = selector
                            .selected
                            .checked_sub(1)
                            .unwrap_or(selector.sessions.len() - 1);
                    }
                    None
                }
                KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                    if !selector.sessions.is_empty() {
                        selector.selected = (selector.selected + 1) % selector.sessions.len();
                    }
                    None
                }
                KeyCode::Enter => {
                    let chosen = selector.sessions.get(selector.selected)?;
                    if selector.takeover_on_select {
                        Some(AttachCommand::Takeover {
                            target: chosen.session_id.clone(),
                        })
                    } else {
                        Some(AttachCommand::Subscribe {
                            target: chosen.session_id.clone(),
                        })
                    }
                }
                KeyCode::Char('t') if ctrl => {
                    let chosen = selector.sessions.get(selector.selected)?;
                    Some(AttachCommand::Takeover {
                        target: chosen.session_id.clone(),
                    })
                }
                KeyCode::Esc => Some(AttachCommand::Detach),
                KeyCode::Char('c' | 'd') if ctrl => Some(AttachCommand::Detach),
                KeyCode::Char('q') if !ctrl && !alt => Some(AttachCommand::Detach),
                _ => None,
            },
            AttachScreen::Session(view) => {
                // `Ctrl-T` triggers local worktree takeover from any session sub-state.
                if ctrl && matches!(key.code, KeyCode::Char('t' | 'T')) {
                    return Some(AttachCommand::Takeover {
                        target: view.session_id.clone(),
                    });
                }

                if ctrl && matches!(key.code, KeyCode::Char('o' | 'O')) {
                    view.tools_expanded = !view.tools_expanded;
                    return None;
                }

                let page_step = view.last_viewport_height.saturating_sub(2).max(1);

                // Inline Approval Modal key routing when an approval is pending.
                if let Some(front_approval) = view.pending_approvals.first() {
                    let approval_id = front_approval.approval_id.clone();
                    match &mut view.modal_mode {
                        ApprovalModalMode::ReviseInput { draft } => match key.code {
                            KeyCode::Esc => {
                                view.modal_mode = ApprovalModalMode::Choice;
                                return None;
                            }
                            KeyCode::Char('c') if ctrl => {
                                if !draft.is_empty() {
                                    draft.clear();
                                } else {
                                    view.modal_mode = ApprovalModalMode::Choice;
                                }
                                return None;
                            }
                            KeyCode::Char('u') if ctrl => {
                                draft.clear();
                                return None;
                            }
                            KeyCode::Backspace => {
                                draft.pop();
                                return None;
                            }
                            KeyCode::Enter => {
                                let trimmed = draft.trim().to_owned();
                                if trimmed.is_empty() {
                                    return None;
                                }
                                view.modal_mode = ApprovalModalMode::Choice;
                                return Some(AttachCommand::Revise {
                                    approval_id,
                                    instruction: trimmed,
                                });
                            }
                            KeyCode::Char(ch) if !ctrl && !alt => {
                                draft.push(ch);
                                return None;
                            }
                            _ => return None,
                        },
                        ApprovalModalMode::Choice => match key.code {
                            KeyCode::Char('y' | 'Y') if !ctrl && !alt => {
                                return Some(AttachCommand::Approve { approval_id });
                            }
                            KeyCode::Char('n' | 'N') if !ctrl && !alt => {
                                return Some(AttachCommand::Reject {
                                    approval_id,
                                    reason: None,
                                });
                            }
                            KeyCode::Char('x' | 'X') if !ctrl && !alt => {
                                return Some(AttachCommand::Dismiss { approval_id });
                            }
                            KeyCode::Char('r' | 'R') if !ctrl && !alt => {
                                view.modal_mode = ApprovalModalMode::ReviseInput {
                                    draft: String::new(),
                                };
                                return None;
                            }
                            KeyCode::Up => {
                                view.scroll_up(1);
                                return None;
                            }
                            KeyCode::Down => {
                                view.scroll_down(1);
                                return None;
                            }
                            KeyCode::PageUp => {
                                view.scroll_up(page_step);
                                return None;
                            }
                            KeyCode::PageDown => {
                                view.scroll_down(page_step);
                                return None;
                            }
                            KeyCode::Char('c') if ctrl => {
                                if view.is_running {
                                    return Some(AttachCommand::Interrupt {
                                        target: view.session_id.clone(),
                                    });
                                }
                                return Some(AttachCommand::Detach);
                            }
                            KeyCode::Char('d') if ctrl => return Some(AttachCommand::Detach),
                            KeyCode::Esc => return Some(AttachCommand::Detach),
                            _ => return None,
                        },
                    }
                }

                // Normal transcript + prompt/steer composer routing.
                match key.code {
                    KeyCode::Up => {
                        view.scroll_up(1);
                        None
                    }
                    KeyCode::Down => {
                        view.scroll_down(1);
                        None
                    }
                    KeyCode::PageUp => {
                        view.scroll_up(page_step);
                        None
                    }
                    KeyCode::PageDown => {
                        view.scroll_down(page_step);
                        None
                    }
                    KeyCode::End if ctrl => {
                        view.scroll_from_bottom = 0;
                        None
                    }
                    KeyCode::Char('c') if ctrl => {
                        if !view.composer.is_empty() {
                            view.composer.clear();
                            None
                        } else if view.is_running {
                            Some(AttachCommand::Interrupt {
                                target: view.session_id.clone(),
                            })
                        } else {
                            Some(AttachCommand::Detach)
                        }
                    }
                    KeyCode::Char('d') if ctrl => {
                        if view.composer.is_empty() {
                            Some(AttachCommand::Detach)
                        } else {
                            None
                        }
                    }
                    KeyCode::Char('u') if ctrl => {
                        view.composer.clear();
                        None
                    }
                    KeyCode::Esc => Some(AttachCommand::Detach),
                    KeyCode::Backspace => {
                        view.composer.pop();
                        None
                    }
                    KeyCode::Enter => {
                        let text = view.composer.trim().to_owned();
                        if text.is_empty() {
                            return None;
                        }
                        view.composer.clear();
                        view.scroll_from_bottom = 0;
                        Some(AttachCommand::Steer {
                            target: view.session_id.clone(),
                            text,
                        })
                    }
                    KeyCode::Char(ch) if !ctrl && !alt => {
                        view.composer.push(ch);
                        None
                    }
                    _ => None,
                }
            }
        }
    }

    pub(crate) async fn dispatch_command(
        &mut self,
        command: AttachCommand,
        client: &DaemonIpcClient,
    ) -> Result<Option<AttachExit>, String> {
        let sock = client.socket_path();
        match command {
            AttachCommand::Detach => Ok(Some(AttachExit::Detached)),
            AttachCommand::Takeover { target } => {
                let resume = execute_takeover_handshake(client, &target).await?;
                Ok(Some(AttachExit::Takeover(resume)))
            }
            AttachCommand::Subscribe { target } => {
                let (snapshot, _stream) = client
                    .subscribe_session(&target)
                    .await
                    .map_err(|err| format_ipc_error(sock, err))?;
                self.set_snapshot(snapshot);
                Ok(None)
            }
            AttachCommand::Approve { approval_id } => {
                client
                    .approve(&approval_id, Some("attach:owner".to_owned()))
                    .await
                    .map_err(|err| format_ipc_error(sock, err))?;
                if let AttachScreen::Session(view) = &mut self.screen {
                    view.remove_pending_approval(&approval_id);
                }
                self.set_status_notice(format!("Approved {approval_id}"));
                Ok(None)
            }
            AttachCommand::Reject {
                approval_id,
                reason,
            } => {
                client
                    .reject(&approval_id, reason, Some("attach:owner".to_owned()))
                    .await
                    .map_err(|err| format_ipc_error(sock, err))?;
                if let AttachScreen::Session(view) = &mut self.screen {
                    view.remove_pending_approval(&approval_id);
                }
                self.set_status_notice(format!("Rejected {approval_id}"));
                Ok(None)
            }
            AttachCommand::Dismiss { approval_id } => {
                client
                    .dismiss_approval(&approval_id, None, Some("attach:owner".to_owned()))
                    .await
                    .map_err(|err| format_ipc_error(sock, err))?;
                if let AttachScreen::Session(view) = &mut self.screen {
                    view.remove_pending_approval(&approval_id);
                }
                self.set_status_notice(format!(
                    "Dismissed {approval_id} silently (session not woken)"
                ));
                Ok(None)
            }
            AttachCommand::Revise {
                approval_id,
                instruction,
            } => {
                client
                    .revise(&approval_id, instruction, Some("attach:owner".to_owned()))
                    .await
                    .map_err(|err| format_ipc_error(sock, err))?;
                if let AttachScreen::Session(view) = &mut self.screen {
                    view.remove_pending_approval(&approval_id);
                }
                self.set_status_notice(format!("Sent revision for {approval_id}"));
                Ok(None)
            }
            AttachCommand::Steer { target, text } => {
                let report = client
                    .steer_session(&target, text)
                    .await
                    .map_err(|err| format_ipc_error(sock, err))?;
                if report.steered_live_run {
                    self.set_status_notice("Steered active run");
                } else {
                    self.set_status_notice("Queued prompt in daemon inbox");
                }
                Ok(None)
            }
            AttachCommand::Interrupt { target } => {
                let (_sid, was_running) = client
                    .interrupt_session(&target)
                    .await
                    .map_err(|err| format_ipc_error(sock, err))?;
                if was_running {
                    self.set_status_notice("Sent interrupt to active run");
                } else {
                    self.set_status_notice("Session is already idle");
                }
                Ok(None)
            }
        }
    }

    pub(crate) fn render(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        match &mut self.screen {
            AttachScreen::Selector(selector) => {
                render_selector_view(frame, area, selector, &self.theme, self.status.as_ref());
            }
            AttachScreen::Session(view) => {
                render_session_view(
                    frame,
                    area,
                    view,
                    &self.theme,
                    &self.presenters,
                    self.status.as_ref(),
                );
            }
        }
    }
}

fn render_selector_view(
    frame: &mut Frame<'_>,
    area: Rect,
    selector: &AttachSelectorView,
    theme: &Theme,
    status: Option<&StatusBanner>,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);

    let title = if selector.takeover_on_select {
        " pi attach --takeover — Select Daemon Session for Local Takeover "
    } else {
        " pi attach — Select Daemon Session "
    };
    let header_block = Block::default()
        .title(Span::styled(
            title,
            theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(theme.fg(FgToken::Border));
    let subtitle = Paragraph::new(Line::from(vec![Span::styled(
        format!(
            " {} active/persisted daemon session(s)",
            selector.sessions.len()
        ),
        theme.fg(FgToken::Muted),
    )]))
    .block(header_block);
    frame.render_widget(subtitle, chunks[0]);

    let list_block = Block::default()
        .borders(Borders::LEFT | Borders::RIGHT | Borders::BOTTOM)
        .border_style(theme.fg(FgToken::BorderMuted));
    let inner = list_block.inner(chunks[1]);
    frame.render_widget(list_block, chunks[1]);

    let mut rows = Vec::new();
    if selector.sessions.is_empty() {
        rows.push(Line::from(Span::styled(
            " No daemon sessions exist yet.",
            theme.fg(FgToken::Muted),
        )));
    } else {
        for (idx, sess) in selector.sessions.iter().enumerate() {
            let is_selected = idx == selector.selected;
            let cursor = if is_selected { " › " } else { "   " };
            let (badge, badge_style) = if sess.pending_approvals > 0 {
                (
                    format!("[APPROVAL:{}]", sess.pending_approvals),
                    theme.fg(FgToken::Warning).add_modifier(Modifier::BOLD),
                )
            } else if sess.is_running {
                (
                    "[RUNNING]".to_owned(),
                    theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
                )
            } else {
                ("[IDLE]".to_owned(), theme.fg(FgToken::Muted))
            };
            let ws_label = sess.workspace.as_deref().unwrap_or("(home)");
            let branch_label = sess.branch.as_deref().unwrap_or("-");
            let path_display = sess
                .worktree_path
                .as_ref()
                .unwrap_or(&sess.cwd)
                .display()
                .to_string();
            let row_style = if is_selected {
                theme.fg(FgToken::Text).add_modifier(Modifier::BOLD)
            } else {
                theme.fg(FgToken::Text)
            };
            rows.push(Line::from(vec![
                Span::styled(cursor, theme.fg(FgToken::Accent)),
                Span::styled(format!("{badge:<13} "), badge_style),
                Span::styled(format!("{} ", sess.session_id), row_style),
                Span::styled(format!("({}) ", sess.thread), theme.fg(FgToken::Muted)),
                Span::styled(format!("ws:{ws_label} "), theme.fg(FgToken::Dim)),
                Span::styled(
                    format!("branch:{branch_label} "),
                    theme.fg(FgToken::Success),
                ),
                Span::styled(path_display, theme.fg(FgToken::Muted)),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(rows), inner);

    let footer_line = build_footer_line(
        "[↑/↓] Select   [Enter] Attach   [Ctrl-T] Local Takeover   [Esc] Cancel",
        status,
        theme,
    );
    frame.render_widget(Paragraph::new(footer_line), chunks[2]);
}

fn render_session_view(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &mut AttachSessionView,
    theme: &Theme,
    presenters: &PresentationRegistry,
    status: Option<&StatusBanner>,
) {
    let has_modal = !view.pending_approvals.is_empty();
    let constraints = if has_modal {
        vec![
            Constraint::Length(4),
            Constraint::Min(3),
            Constraint::Length(7),
            Constraint::Length(3),
            Constraint::Length(1),
        ]
    } else {
        vec![
            Constraint::Length(4),
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(1),
        ]
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let header_area = chunks[0];
    let transcript_area = chunks[1];
    let (modal_area, composer_area, footer_area) = if has_modal {
        (Some(chunks[2]), chunks[3], chunks[4])
    } else {
        (None, chunks[2], chunks[3])
    };

    // 1. Worktree & Branch Header Bar.
    let (status_badge, status_style) = if !view.pending_approvals.is_empty() {
        (
            format!(" ● Awaiting Approval ({}) ", view.pending_approvals.len()),
            theme.fg(FgToken::Warning).add_modifier(Modifier::BOLD),
        )
    } else if view.is_running {
        (
            " ● Running ".to_owned(),
            theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
        )
    } else {
        (" ○ Idle ".to_owned(), theme.fg(FgToken::Success))
    };

    let header_block = Block::default()
        .title(Line::from(vec![
            Span::styled(
                " pi attach ",
                theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(status_badge, status_style),
        ]))
        .borders(Borders::ALL)
        .border_style(theme.fg(FgToken::Border));

    let ws_label = view.workspace.as_deref().unwrap_or("(daemon-home)");
    let branch_label = view.branch.as_deref().unwrap_or("(no-branch)");
    let wt_label = view.effective_worktree_display();

    let header_lines = vec![
        Line::from(vec![
            Span::styled(" session: ", theme.fg(FgToken::Muted)),
            Span::styled(
                view.session_id.clone(),
                theme.fg(FgToken::Text).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  │  thread: ", theme.fg(FgToken::Muted)),
            Span::styled(view.thread.to_string(), theme.fg(FgToken::Text)),
            Span::styled("  │  workspace: ", theme.fg(FgToken::Muted)),
            Span::styled(ws_label.to_owned(), theme.fg(FgToken::Accent)),
        ]),
        Line::from(vec![
            Span::styled(" branch: ", theme.fg(FgToken::Muted)),
            Span::styled(
                branch_label.to_owned(),
                theme.fg(FgToken::Success).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  │  worktree: ", theme.fg(FgToken::Muted)),
            Span::styled(wt_label, theme.fg(FgToken::Text)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(header_lines).block(header_block),
        header_area,
    );

    // 2. Historical + Live Streaming Transcript.
    let width = usize::from(transcript_area.width.max(1));
    let viewport_height = usize::from(transcript_area.height);
    view.last_viewport_height = viewport_height.max(1);

    let rendered_lines = render_transcript_lines(view, width, theme, presenters);
    let total_lines = rendered_lines.len();
    let max_scroll = total_lines.saturating_sub(viewport_height);
    view.scroll_from_bottom = view.scroll_from_bottom.min(max_scroll);
    let start = max_scroll.saturating_sub(view.scroll_from_bottom);
    let end = (start + viewport_height).min(total_lines);
    let visible: Vec<Line<'static>> = rendered_lines[start..end].to_vec();
    frame.render_widget(Paragraph::new(visible), transcript_area);

    // 3. Optional Inline Approval Modal.
    if let (Some(modal_rect), Some(approval)) = (modal_area, view.pending_approvals.first()) {
        render_approval_modal(
            frame,
            modal_rect,
            approval,
            view.pending_approvals.len(),
            &view.modal_mode,
            theme,
        );
    }

    // 4. Prompt / Steer Composer.
    let composer_title = if view.is_running {
        " Steer Active Run "
    } else {
        " Prompt Session "
    };
    let composer_border_style = if has_modal {
        theme.fg(FgToken::BorderMuted)
    } else {
        theme.fg(FgToken::Border)
    };
    let composer_block = Block::default()
        .title(Span::styled(composer_title, theme.fg(FgToken::Muted)))
        .borders(Borders::ALL)
        .border_style(composer_border_style);

    let composer_line = if has_modal {
        Line::from(Span::styled(
            " Resolve pending approval above ([y]/[n]/[x]/[r]), or press Ctrl-T for local takeover",
            theme.fg(FgToken::Dim),
        ))
    } else if view.composer.is_empty() {
        Line::from(vec![
            Span::styled(" › ", theme.fg(FgToken::Accent)),
            Span::styled(
                "Type a message and press Enter to steer/prompt...",
                theme.fg(FgToken::Dim),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(" › ", theme.fg(FgToken::Accent)),
            Span::styled(view.composer.clone(), theme.fg(FgToken::Text)),
            Span::styled("█", theme.fg(FgToken::Accent)),
        ])
    };
    frame.render_widget(
        Paragraph::new(composer_line).block(composer_block),
        composer_area,
    );

    // 5. Keybindings & Status Footer.
    let footer = build_footer_line(
        "[Enter] Send/Steer  [↑/↓/PgUp/PgDn] Scroll  [Ctrl-O] Tools  [Ctrl-T] Takeover  [Ctrl-C] Interrupt/Detach  [Esc] Detach",
        status,
        theme,
    );
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn render_approval_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    approval: &PendingApproval,
    total_pending: usize,
    mode: &ApprovalModalMode,
    theme: &Theme,
) {
    let title = format!(" Pending Approval (1/{total_pending}) — Action Required ");
    let block = Block::default()
        .title(Span::styled(
            title,
            theme.fg(FgToken::Warning).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(theme.fg(FgToken::Warning));

    let max_preview = usize::from(area.width.saturating_sub(12)).max(16);
    let summary_text = if approval.summary.trim().is_empty() {
        approval.tool_name.as_str()
    } else {
        approval.summary.as_str()
    };
    let args_preview = truncate_chars(&approval.canonical_args_json, max_preview);

    let action_line = match mode {
        ApprovalModalMode::Choice => Line::from(vec![
            Span::styled(
                " [y] Approve",
                theme.fg(FgToken::Success).add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled(
                "[n] Reject",
                theme.fg(FgToken::Error).add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled(
                "[x] Dismiss (silent)",
                theme.fg(FgToken::Warning).add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled(
                "[r] Revise",
                theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled("[Ctrl-T] Local Takeover", theme.fg(FgToken::Muted)),
            Span::raw("   "),
            Span::styled("[Esc] Detach", theme.fg(FgToken::Dim)),
        ]),
        ApprovalModalMode::ReviseInput { draft } => Line::from(vec![
            Span::styled(
                " Revise instruction: ",
                theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(draft.clone(), theme.fg(FgToken::Text)),
            Span::styled("█", theme.fg(FgToken::Accent)),
            Span::styled("   ([Enter] Send   [Esc] Back)", theme.fg(FgToken::Dim)),
        ]),
    };

    let lines = vec![
        Line::from(vec![
            Span::styled(" ID: ", theme.fg(FgToken::Muted)),
            Span::styled(
                approval.approval_id.clone(),
                theme.fg(FgToken::Text).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  │  Tool: ", theme.fg(FgToken::Muted)),
            Span::styled(
                approval.tool_name.clone(),
                theme.fg(FgToken::Warning).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(" Summary: ", theme.fg(FgToken::Muted)),
            Span::styled(summary_text.to_owned(), theme.fg(FgToken::Text)),
        ]),
        Line::from(vec![
            Span::styled(" Args: ", theme.fg(FgToken::Muted)),
            Span::styled(args_preview, theme.fg(FgToken::Dim)),
        ]),
        Line::default(),
        action_line,
    ];
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_transcript_lines(
    view: &AttachSessionView,
    width: usize,
    theme: &Theme,
    presenters: &PresentationRegistry,
) -> Vec<Line<'static>> {
    let md_theme = MarkdownTheme::from_theme(theme);
    let cwd_str = view.effective_worktree_display();
    let empty_activities = EmptyActivityLookup;
    let preferences = PresentationPreferences::default();

    let mut out: Vec<Line<'static>> = Vec::new();

    if view.entries.is_empty() && view.streaming_assistant.is_empty() {
        out.push(Line::from(Span::styled(
            " (no messages in session transcript yet)",
            theme.fg(FgToken::Dim),
        )));
        return out;
    }

    for entry in &view.entries {
        match entry {
            TranscriptEntry::User { text } => {
                if !out.is_empty() {
                    out.push(Line::default());
                }
                let md = render_with_options(
                    text,
                    false,
                    md_theme,
                    MarkdownRenderOptions {
                        width: Some(width.saturating_sub(3).max(1)),
                        default_style: Some(theme.fg(FgToken::UserMessageText)),
                        ..MarkdownRenderOptions::default()
                    },
                );
                for (idx, mut line) in md.lines.into_iter().enumerate() {
                    let prefix = if idx == 0 {
                        Span::styled(
                            " › ",
                            theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
                        )
                    } else {
                        Span::raw("   ")
                    };
                    line.spans.insert(0, prefix);
                    out.push(line);
                }
            }
            TranscriptEntry::Assistant {
                text,
                error_message,
            } => {
                if !out.is_empty() {
                    out.push(Line::default());
                }
                if !text.is_empty() {
                    let md = render_with_options(
                        text,
                        false,
                        md_theme,
                        MarkdownRenderOptions {
                            width: Some(width.saturating_sub(2).max(1)),
                            padding_x: 1,
                            ..MarkdownRenderOptions::default()
                        },
                    );
                    out.extend(md.lines);
                }
                if let Some(err) = error_message {
                    out.push(Line::from(Span::styled(
                        format!(" Error: {err}"),
                        theme.fg(FgToken::Error),
                    )));
                }
            }
            TranscriptEntry::Tool {
                tool_call_id,
                tool_name,
                args_json,
                output,
                state,
                duration_ms,
            } => {
                let parsed_args = serde_json::from_str::<serde_json::Value>(args_json)
                    .unwrap_or_else(|_| serde_json::json!({}));
                let mut rendered_via_presenter = false;
                if presenters.has_tool_presenter(tool_name) {
                    let typed_call_id = pi_core::ToolCallId::from(tool_call_id.as_str());
                    let pres_ctx = ToolPresentationContext {
                        tool_call_id: &typed_call_id,
                        tool_name,
                        args: &parsed_args,
                        fallback_detail: None,
                        fallback_output: output.as_deref(),
                        render_result: None,
                        preview: None,
                        is_pending: matches!(state, ToolState::Pending),
                        is_running: matches!(state, ToolState::Running),
                        is_error: matches!(state, ToolState::Failed(_)),
                        error_message: match state {
                            ToolState::Failed(msg) => Some(msg.as_str()),
                            _ => None,
                        },
                        duration_ms: *duration_ms,
                        cwd: &cwd_str,
                        expanded: view.tools_expanded,
                        expand_hint: "ctrl+o",
                        width,
                        activities: &empty_activities,
                        preferences,
                    };
                    if let Some(doc) = presenters.present_tool(&pres_ctx) {
                        if !out.is_empty() {
                            out.push(Line::default());
                        }
                        out.extend(render_standalone_tool_presentation(
                            &doc, width, "ctrl+o", theme,
                        ));
                        rendered_via_presenter = true;
                    }
                }
                if !rendered_via_presenter {
                    let card = render_tool_card_with_images(
                        ToolRenderInput {
                            name: tool_name,
                            args: &parsed_args,
                            fallback_output: output.as_deref(),
                            render_result: None,
                            state,
                            expanded: view.tools_expanded,
                            expand_key_hint: "ctrl+o",
                            output_pad: 1,
                            max_width: u16::try_from(width).ok(),
                            theme,
                        },
                        false,
                    );
                    out.extend(card.lines);
                }
            }
            TranscriptEntry::Notice { text, is_error } => {
                let style = if *is_error {
                    theme.fg(FgToken::Error)
                } else {
                    theme.fg(FgToken::Muted)
                };
                out.push(Line::from(Span::styled(format!(" [{text}]"), style)));
            }
        }
    }

    if !view.streaming_assistant.is_empty() {
        if !out.is_empty() {
            out.push(Line::default());
        }
        let md = render_with_options(
            &view.streaming_assistant,
            true,
            md_theme,
            MarkdownRenderOptions {
                width: Some(width.saturating_sub(2).max(1)),
                padding_x: 1,
                ..MarkdownRenderOptions::default()
            },
        );
        out.extend(md.lines);
    }

    out
}

fn build_footer_line(hints: &str, status: Option<&StatusBanner>, theme: &Theme) -> Line<'static> {
    let mut spans = Vec::new();
    if let Some(banner) = status {
        let style = if banner.is_error {
            theme.fg(FgToken::Error).add_modifier(Modifier::BOLD)
        } else {
            theme.fg(FgToken::Success)
        };
        spans.push(Span::styled(format!(" {} ", banner.text), style));
        spans.push(Span::styled(" │ ", theme.fg(FgToken::BorderMuted)));
    } else {
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(hints.to_owned(), theme.fg(FgToken::Dim)));
    Line::from(spans)
}

fn blocks_to_display_text(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) if !text.text.is_empty() => {
                parts.push(text.text.clone());
            }
            ContentBlock::Image(image) => {
                parts.push(format!("[image: {}]", image.mime_type));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let single_line = input.replace(['\r', '\n'], " ");
    let count = single_line.chars().count();
    if count <= max_chars {
        single_line
    } else {
        let kept: String = single_line
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{kept}…")
    }
}

fn resolve_agent_dir(cli: &Cli) -> Result<PathBuf, String> {
    cli.agent_dir
        .clone()
        .or_else(pi_coding::default_agent_dir)
        .ok_or_else(|| "cannot determine agent directory; pass --agent-dir".to_owned())
}

fn format_ipc_error(sock_path: &Path, err: DaemonError) -> String {
    match err {
        DaemonError::Io(io_err)
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            format!(
                "daemon is not running (socket {} unavailable: {io_err}); start it with `pi daemon start`",
                sock_path.display()
            )
        }
        other => other.to_string(),
    }
}

/// Synchronizes line 0 (`SessionHeader`) of an existing Pi v4 `.jsonl` session file to
/// `effective_cwd` when a daemon session started in `<agent_dir>/daemon/home` and later
/// promoted to an isolated Git worktree via `workspace_enter`.
fn sync_jsonl_header_cwd(jsonl_path: &Path, effective_cwd: &Path) -> Result<(), String> {
    if !jsonl_path.is_file() {
        return Ok(());
    }
    let store = pi_session_jsonl::open_jsonl_handle(jsonl_path).map_err(|e| e.to_string())?;
    let mut header = store.header();
    drop(store);

    let current_cwd = header.cwd().map_err(|e| e.to_string())?;
    let current_ws = header.workspace().map_err(|e| e.to_string())?;
    if current_cwd.as_deref() == Some(effective_cwd)
        && current_ws.as_ref().map(WorkspaceSpec::cwd) == Some(effective_cwd)
    {
        return Ok(());
    }

    header
        .set_workspace(&WorkspaceSpec::from_cwd(effective_cwd))
        .map_err(|e| e.to_string())?;

    let raw_bytes = fs::read(jsonl_path).map_err(|e| {
        format!(
            "failed reading session JSONL {} during takeover: {e}",
            jsonl_path.display()
        )
    })?;
    let tail = raw_bytes
        .iter()
        .position(|&b| b == b'\n')
        .map_or(&[][..], |idx| &raw_bytes[idx + 1..]);

    let mut tmp_name = jsonl_path
        .file_name()
        .map_or_else(|| "session.jsonl".into(), |name| name.to_os_string());
    tmp_name.push(".takeover.tmp");
    let tmp_path = jsonl_path.with_file_name(tmp_name);

    let write_res = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let mode = fs::metadata(jsonl_path)
                .map(|m| m.mode() & 0o777)
                .unwrap_or(0o600);
            opts.mode(mode);
        }
        let file = opts.open(&tmp_path).map_err(|e| e.to_string())?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        pi_session::write_json_line(&mut writer, &header, 1).map_err(|e| e.to_string())?;
        writer.write_all(tail).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
        writer.get_ref().sync_all().map_err(|e| e.to_string())?;
        drop(writer);
        fs::rename(&tmp_path, jsonl_path).map_err(|e| e.to_string())?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Releases the daemon's in-memory session lease over `daemon.sock` and prepares the exact
/// `(worktree_cwd, session_jsonl_path)` resume target for local in-process `pi` takeover.
pub(crate) async fn execute_takeover_handshake(
    client: &DaemonIpcClient,
    target: &str,
) -> Result<TakeoverResumeTarget, String> {
    let release = client
        .release_session_lease(target)
        .await
        .map_err(|err| format_ipc_error(client.socket_path(), err))?;
    let raw_cwd = release.worktree_path.unwrap_or(release.cwd);
    let worktree_cwd = fs::canonicalize(&raw_cwd).unwrap_or(raw_cwd);
    sync_jsonl_header_cwd(&release.session_jsonl_path, &worktree_cwd)?;

    Ok(TakeoverResumeTarget {
        session_id: release.session_id,
        thread: release.thread,
        worktree_cwd,
        branch: release.branch,
        session_jsonl_path: release.session_jsonl_path,
    })
}

/// Runs `pi attach [session-or-thread] [--takeover]`.
///
/// Tears down the attach terminal cleanly before returning [`AttachExit::Takeover`] so the
/// caller can transition seamlessly into the full in-process `pi` TUI.
pub(crate) async fn run_attach(
    cli: &Cli,
    target: Option<&str>,
    takeover: bool,
) -> Result<AttachExit, String> {
    let agent_dir = resolve_agent_dir(cli)?;
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let sock = client.socket_path().to_path_buf();

    let trimmed_target = target.map(str::trim).filter(|s| !s.is_empty());

    // Direct CLI `--takeover` without needing an interactive selector loop.
    if takeover {
        if let Some(explicit_target) = trimmed_target {
            let resume = execute_takeover_handshake(&client, explicit_target).await?;
            return Ok(AttachExit::Takeover(resume));
        }
        let sessions = client
            .list_sessions()
            .await
            .map_err(|err| format_ipc_error(&sock, err))?;
        if sessions.is_empty() {
            return Err("no daemon sessions exist yet".to_owned());
        }
        if sessions.len() == 1 {
            let resume = execute_takeover_handshake(&client, &sessions[0].session_id).await?;
            return Ok(AttachExit::Takeover(resume));
        }
        let app = AttachApp::from_selector(sessions, true);
        return run_attach_terminal_loop(cli.fullscreen_enabled(), app, None, &client).await;
    }

    let (app, initial_stream) = if let Some(explicit_target) = trimmed_target {
        let (snapshot, stream) = client
            .subscribe_session(explicit_target)
            .await
            .map_err(|err| format_ipc_error(&sock, err))?;
        (AttachApp::from_snapshot(snapshot), Some(stream))
    } else {
        let sessions = client
            .list_sessions()
            .await
            .map_err(|err| format_ipc_error(&sock, err))?;
        if sessions.is_empty() {
            return Err("no daemon sessions exist yet".to_owned());
        }
        (AttachApp::from_selector(sessions, false), None)
    };

    run_attach_terminal_loop(cli.fullscreen_enabled(), app, initial_stream, &client).await
}

async fn run_attach_terminal_loop(
    fullscreen: bool,
    mut app: AttachApp,
    mut stream: Option<DaemonSessionEventStream>,
    client: &DaemonIpcClient,
) -> Result<AttachExit, String> {
    let mut terminal = TerminalSession::new(fullscreen).map_err(|err| err.to_string())?;
    let loop_result = attach_event_loop(&mut terminal, &mut app, &mut stream, client).await;
    // Drop the subscription socket before restoring terminal or handing off to local takeover.
    drop(stream);
    let restored = terminal.finish().map_err(|err| err.to_string());
    match (loop_result, restored) {
        (Err(err), _) | (_, Err(err)) => Err(err),
        (Ok(exit), Ok(())) => Ok(exit),
    }
}

async fn attach_event_loop(
    terminal: &mut TerminalSession,
    app: &mut AttachApp,
    stream: &mut Option<DaemonSessionEventStream>,
    client: &DaemonIpcClient,
) -> Result<AttachExit, String> {
    let mut input = InputStream::new();
    let sock = client.socket_path().to_path_buf();

    loop {
        terminal
            .terminal_mut()
            .draw(|frame| app.render(frame))
            .map_err(|err| err.to_string())?;

        tokio::select! {
            maybe_input = input.next_native() => {
                let Some(event_res) = maybe_input else {
                    return Ok(AttachExit::Detached);
                };
                let event = event_res.map_err(|err| err.to_string())?;
                match event {
                    Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                        let Some(command) = app.handle_key(key) else {
                            continue;
                        };
                        if let AttachCommand::Subscribe { target } = command {
                            match client.subscribe_session(&target).await {
                                Ok((snapshot, new_stream)) => {
                                    app.set_snapshot(snapshot);
                                    *stream = Some(new_stream);
                                }
                                Err(err) => {
                                    app.set_status_error(format_ipc_error(&sock, err));
                                }
                            }
                            continue;
                        }
                        match app.dispatch_command(command, client).await {
                            Ok(Some(exit)) => return Ok(exit),
                            Ok(None) => {}
                            Err(err) => app.set_status_error(err),
                        }
                    }
                    Event::Paste(text) => app.handle_paste(&text),
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    Event::Resize(_, _) | Event::FocusGained | Event::FocusLost | Event::Key(_) => {}
                }
            }
            live_res = async {
                match stream.as_mut() {
                    Some(active) => active.next_event().await,
                    None => std::future::pending().await,
                }
            } => {
                match live_res {
                    Ok(Some(live_event)) => app.apply_live_event(live_event),
                    Ok(None) => {
                        *stream = None;
                        app.set_status_notice("Daemon closed live stream (Esc to detach)");
                    }
                    Err(err) => {
                        *stream = None;
                        app.set_status_error(format!("Live stream closed: {err}"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use pi_coding::{SessionHeaderWorkspaceExt, WorkspaceSpec};
    use pi_core::{
        AssistantMessage, ContentBlock, Message, ModelId, ProviderId, StopReason, TextContent,
        ToolCall, ToolCallId, ToolResultMessage, Usage, UserMessage,
    };
    use pi_daemon::{
        ApprovalResolution, ApprovalStatus, DaemonIpcClient, DaemonLiveEvent,
        DaemonSessionSnapshot, DaemonSessionSummary, DaemonSteerReport, IpcRequest, IpcResponse,
        PendingApproval, SessionLeaseRelease,
    };
    use pi_plugin::channel::ThreadKey;
    use pi_session::SessionHeader;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::value::RawValue;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    use super::{AttachApp, AttachCommand, AttachExit, execute_takeover_handshake};
    use crate::cli::{
        Cli, CliCommand, prepare_session_launch, resolve_app_config, split_extension_flags,
    };

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut lines = Vec::with_capacity(usize::from(buf.area.height));
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            lines.push(row.trim_end().to_owned());
        }
        lines.join("\n")
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn sample_pending_approval(session_id: &str, approval_id: &str) -> PendingApproval {
        PendingApproval {
            approval_id: approval_id.to_owned(),
            session_id: session_id.to_owned(),
            run_id: "run-1".to_owned(),
            tool_call_id: "call-migrate".to_owned(),
            tool_name: "bash".to_owned(),
            canonical_args_json: r#"{"command":"./scripts/migrate-prod.sh"}"#.to_owned(),
            canonical_args_hash: "hash-migrate-1".to_owned(),
            summary: "Execute database migration script".to_owned(),
            thread: Some(ThreadKey::new("feishu", "oc_payments")),
            workspace: Some("payments-svc".to_owned()),
            status: ApprovalStatus::Pending,
            created_at_ms: 1_700_000_000_000,
            expires_at_ms: 1_700_600_000_000,
            resolved_at_ms: None,
            resolved_by: None,
            resolution_note: None,
        }
    }

    fn sample_assistant_with_bash() -> Message {
        Message::assistant(AssistantMessage {
            duration_ms: Some(120),
            thinking_level: None,
            provider_thinking_level: None,
            content: vec![
                ContentBlock::Text(TextContent::new(
                    "Checked repository status in the isolated worktree.",
                )),
                ContentBlock::ToolCall(ToolCall {
                    id: ToolCallId::from("call-1"),
                    name: "bash".to_owned(),
                    arguments: Arc::from(
                        RawValue::from_string(r#"{"command":"git status --short"}"#.to_owned())
                            .unwrap(),
                    ),
                    thought_signature: None,
                    namespace: None,
                }),
            ],
            api: "openai-completions".to_owned(),
            provider: ProviderId::from("openai"),
            model: ModelId::from("gpt-4o"),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 1_700_000_000_010,
        })
    }

    #[tokio::test]
    async fn attach_view_renders_worktree_header_live_stream_and_approval_modal_actions() {
        let tmp = tempfile::Builder::new()
            .prefix("pi-att-")
            .tempdir()
            .unwrap();
        let sock_path = tmp.path().join("d.sock");
        let worktree_path = PathBuf::from("/tmp/pi-worktrees/payments-svc/9ef2a1b");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let recorded_requests: Arc<Mutex<Vec<IpcRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let session_alive = Arc::new(Mutex::new(true));
        let (live_tx, live_rx) = mpsc::unbounded_channel::<DaemonLiveEvent>();
        let shared_live_rx = Arc::new(tokio::sync::Mutex::new(Some(live_rx)));

        let server_requests = Arc::clone(&recorded_requests);
        let server_alive = Arc::clone(&session_alive);
        let server_wt = worktree_path.clone();
        let server_jsonl = tmp.path().join("sess-9ef2a1b.jsonl");
        let server_live_rx = Arc::clone(&shared_live_rx);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let reqs = Arc::clone(&server_requests);
                let alive = Arc::clone(&server_alive);
                let wt = server_wt.clone();
                let jsonl = server_jsonl.clone();
                let live_rx_holder = Arc::clone(&server_live_rx);

                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
                    reqs.lock().unwrap().push(req.clone());

                    let send_resp = |resp: &IpcResponse| {
                        let mut frame = serde_json::to_vec(resp).unwrap();
                        frame.push(b'\n');
                        frame
                    };

                    match req {
                        IpcRequest::SubscribeSession { target } => {
                            let snapshot = DaemonSessionSnapshot {
                                session_id: target.clone(),
                                thread: ThreadKey::new("feishu", "oc_payments"),
                                workspace: Some("payments-svc".to_owned()),
                                cwd: wt.clone(),
                                worktree_path: Some(wt),
                                branch: Some("pi/9ef2a1b".to_owned()),
                                session_jsonl_path: jsonl,
                                is_running: true,
                                in_memory: true,
                                messages: vec![
                                    Message::User(UserMessage::text(
                                        "Investigate payment webhook retry",
                                        1_700_000_000_000,
                                    )),
                                    sample_assistant_with_bash(),
                                    Message::tool_result(ToolResultMessage {
                                        duration_ms: Some(15),
                                        tool_call_id: ToolCallId::from("call-1"),
                                        tool_name: "bash".to_owned(),
                                        content: vec![ContentBlock::Text(TextContent::new(
                                            "M src/retry.rs",
                                        ))],
                                        details: None,
                                        usage: None,
                                        added_tool_names: None,
                                        is_error: false,
                                        timestamp_ms: 1_700_000_000_020,
                                    }),
                                ],
                                pending_approvals: vec![sample_pending_approval(
                                    &target, "appr-77",
                                )],
                            };
                            let frame = send_resp(&IpcResponse::Snapshot {
                                snapshot: Box::new(snapshot),
                            });
                            write_half.write_all(&frame).await.unwrap();
                            write_half.flush().await.unwrap();

                            if let Some(mut rx) = live_rx_holder.lock().await.take() {
                                while let Some(ev) = rx.recv().await {
                                    let frame = send_resp(&IpcResponse::LiveEvent {
                                        event: Box::new(ev),
                                    });
                                    if write_half.write_all(&frame).await.is_err() {
                                        break;
                                    }
                                    let _ = write_half.flush().await;
                                }
                            }
                        }
                        IpcRequest::Approve { approval_id, .. } => {
                            let mut resolved =
                                sample_pending_approval("sess-9ef2a1b", &approval_id);
                            resolved.status = ApprovalStatus::Approved;
                            let frame = send_resp(&IpcResponse::ApprovalResolved {
                                resolution: Box::new(ApprovalResolution {
                                    approval: resolved,
                                    grant: None,
                                }),
                                wake_receipt_id: Some("wake-1".to_owned()),
                            });
                            write_half.write_all(&frame).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        IpcRequest::SteerSession { target, .. } => {
                            let frame = send_resp(&IpcResponse::SessionSteered {
                                report: DaemonSteerReport {
                                    session_id: target,
                                    thread: ThreadKey::new("feishu", "oc_payments"),
                                    steered_live_run: true,
                                    queued_inbox_receipt_id: None,
                                },
                            });
                            write_half.write_all(&frame).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        IpcRequest::Stop | IpcRequest::ReleaseSessionLease { .. } => {
                            *alive.lock().unwrap() = false;
                        }
                        IpcRequest::ListSessions => {
                            let is_alive = *alive.lock().unwrap();
                            let sessions = if is_alive {
                                vec![DaemonSessionSummary {
                                    session_id: "sess-9ef2a1b".to_owned(),
                                    thread: ThreadKey::new("feishu", "oc_payments"),
                                    workspace: Some("payments-svc".to_owned()),
                                    cwd: wt.clone(),
                                    worktree_path: Some(wt),
                                    branch: Some("pi/9ef2a1b".to_owned()),
                                    session_jsonl_path: jsonl,
                                    is_guest_oncall: false,
                                    is_running: true,
                                    in_memory: true,
                                    pending_approvals: 0,
                                    updated_at_ms: 1_700_000_000_500,
                                }]
                            } else {
                                Vec::new()
                            };
                            let frame = send_resp(&IpcResponse::Sessions { sessions });
                            write_half.write_all(&frame).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        other => panic!("unexpected IPC request in test: {other:?}"),
                    }
                });
            }
        });

        let client = DaemonIpcClient::new(&sock_path);
        let (snapshot, mut stream) = client.subscribe_session("sess-9ef2a1b").await.unwrap();

        let mut app = AttachApp::from_snapshot(snapshot);
        let mut terminal = Terminal::new(TestBackend::new(115, 34)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let screen = buffer_text(&terminal);

        // 1. Header renders branch `pi/9ef2a1b` + worktree path + workspace + status.
        assert!(
            screen.contains("pi/9ef2a1b"),
            "expected worktree branch in header, got:\n{screen}"
        );
        assert!(
            screen.contains("/tmp/pi-worktrees/payments-svc/9ef2a1b"),
            "expected worktree path in header, got:\n{screen}"
        );
        assert!(
            screen.contains("payments-svc"),
            "expected workspace name in header, got:\n{screen}"
        );
        // Historical transcript + tool presenter rendered.
        assert!(
            screen.contains("Investigate payment webhook retry")
                && screen.contains("Checked repository status"),
            "expected historical user and assistant Markdown messages, got:\n{screen}"
        );
        assert!(
            screen.contains("git status --short"),
            "expected bash tool presenter output in transcript, got:\n{screen}"
        );
        // Inline approval modal rendered.
        assert!(
            screen.contains("appr-77")
                && screen.contains("Execute database migration script")
                && screen.contains("[y] Approve")
                && screen.contains("[n] Reject")
                && screen.contains("[r] Revise"),
            "expected inline approval modal with actions, got:\n{screen}"
        );

        // 2. Live streaming `TextDelta` updates the rendered transcript.
        live_tx
            .send(DaemonLiveEvent::TextDelta {
                session_id: "sess-9ef2a1b".to_owned(),
                delta: "Streaming live **migration** precheck...".to_owned(),
            })
            .unwrap();
        let live_ev = stream.next_event().await.unwrap().expect("live delta");
        app.apply_live_event(live_ev);
        terminal.draw(|frame| app.render(frame)).unwrap();
        let streamed_screen = buffer_text(&terminal);
        assert!(
            streamed_screen.contains("Streaming live migration precheck..."),
            "expected live streamed Markdown delta, got:\n{streamed_screen}"
        );

        // 3. Pressing `y` on pending approval emits & dispatches `Approve` frame over `daemon.sock`.
        let approve_cmd = app
            .handle_key(key(KeyCode::Char('y')))
            .expect("pressing y on pending approval should emit Approve");
        assert_eq!(
            approve_cmd,
            AttachCommand::Approve {
                approval_id: "appr-77".to_owned()
            }
        );
        let exit = app.dispatch_command(approve_cmd, &client).await.unwrap();
        assert_eq!(exit, None);

        let mut resolved_appr = sample_pending_approval("sess-9ef2a1b", "appr-77");
        resolved_appr.status = ApprovalStatus::Approved;
        live_tx
            .send(DaemonLiveEvent::ApprovalResolved {
                session_id: "sess-9ef2a1b".to_owned(),
                approval: Box::new(resolved_appr),
            })
            .unwrap();
        let resolved_ev = stream.next_event().await.unwrap().expect("resolved event");
        app.apply_live_event(resolved_ev);
        terminal.draw(|frame| app.render(frame)).unwrap();
        let post_approve_screen = buffer_text(&terminal);
        assert!(
            !post_approve_screen.contains("[y] Approve"),
            "approval modal should close once resolved, got:\n{post_approve_screen}"
        );

        // 4. Typing a message in composer and pressing `Enter` sends `SteerSession`.
        for ch in "check cargo test next".chars() {
            assert_eq!(app.handle_key(key(KeyCode::Char(ch))), None);
        }
        let steer_cmd = app
            .handle_key(key(KeyCode::Enter))
            .expect("pressing Enter with non-empty composer should emit Steer");
        assert_eq!(
            steer_cmd,
            AttachCommand::Steer {
                target: "sess-9ef2a1b".to_owned(),
                text: "check cargo test next".to_owned(),
            }
        );
        let exit = app.dispatch_command(steer_cmd, &client).await.unwrap();
        assert_eq!(exit, None);

        // 5. Detaching (`Esc`) drops subscription cleanly and leaves daemon session alive.
        let detach_cmd = app
            .handle_key(key(KeyCode::Esc))
            .expect("Esc should emit Detach");
        assert_eq!(detach_cmd, AttachCommand::Detach);
        let exit = app.dispatch_command(detach_cmd, &client).await.unwrap();
        assert_eq!(exit, Some(AttachExit::Detached));
        drop(stream);

        let remaining_sessions = client.list_sessions().await.unwrap();
        assert_eq!(remaining_sessions.len(), 1);
        assert_eq!(remaining_sessions[0].session_id, "sess-9ef2a1b");
        assert!(remaining_sessions[0].is_running);

        let seen = recorded_requests.lock().unwrap().clone();
        assert!(seen.iter().any(|r| matches!(
            r,
            IpcRequest::Approve { approval_id, .. } if approval_id == "appr-77"
        )));
        assert!(seen.iter().any(|r| matches!(
            r,
            IpcRequest::SteerSession { target, text }
                if target == "sess-9ef2a1b" && text == "check cargo test next"
        )));
        assert!(!seen.iter().any(|r| matches!(
            r,
            IpcRequest::Stop
                | IpcRequest::InterruptSession { .. }
                | IpcRequest::ReleaseSessionLease { .. }
        )));

        server_task.abort();
    }

    #[tokio::test]
    async fn attach_takeover_releases_daemon_lease_and_returns_worktree_resume_target() {
        let tmp = tempfile::Builder::new().prefix("pi-tk-").tempdir().unwrap();
        let canonical_root = fs::canonicalize(tmp.path()).unwrap();
        let agent_dir = canonical_root.join("agent");
        let daemon_home = agent_dir.join("daemon/home");
        let worktree_dir = agent_dir.join("daemon/worktrees/payments-svc/9ef2a1b");
        let sessions_dir = agent_dir.join("daemon/sessions");
        fs::create_dir_all(&daemon_home).unwrap();
        fs::create_dir_all(&worktree_dir).unwrap();
        fs::create_dir_all(&sessions_dir).unwrap();

        // Materialize a real Pi v4 JSONL session initially created in `daemon/home` before
        // `workspace_enter` promoted the session to `worktree_dir`.
        let jsonl_path = sessions_dir.join("sess-9ef2a1b.jsonl");
        let initial_header = SessionHeader::new("sess-9ef2a1b")
            .with_workspace(&WorkspaceSpec::from_cwd(&daemon_home))
            .unwrap();
        let store = pi_session_jsonl::create_jsonl(&jsonl_path, initial_header).unwrap();
        store
            .append_message(Message::User(UserMessage::text(
                "Fix retry jitter in isolated worktree",
                1_700_000_000_100,
            )))
            .unwrap();
        drop(store);

        let sock_path = canonical_root.join("d.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let expected_jsonl = jsonl_path.clone();
        let expected_home = daemon_home.clone();
        let expected_wt = worktree_dir.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(
                req,
                IpcRequest::ReleaseSessionLease {
                    target: "sess-9ef2a1b".to_owned()
                }
            );

            let resp = IpcResponse::LeaseReleased {
                release: SessionLeaseRelease {
                    session_id: "sess-9ef2a1b".to_owned(),
                    thread: ThreadKey::new("feishu", "oc_payments"),
                    session_jsonl_path: expected_jsonl,
                    cwd: expected_home,
                    worktree_path: Some(expected_wt),
                    branch: Some("pi/9ef2a1b".to_owned()),
                },
            };
            let mut bytes = serde_json::to_vec(&resp).unwrap();
            bytes.push(b'\n');
            write_half.write_all(&bytes).await.unwrap();
            write_half.flush().await.unwrap();
        });

        let client = DaemonIpcClient::new(&sock_path);
        let resume_target = execute_takeover_handshake(&client, "sess-9ef2a1b")
            .await
            .expect("ReleaseSessionLease takeover handshake should succeed");
        server.await.unwrap();

        assert_eq!(resume_target.worktree_cwd, worktree_dir);
        assert_eq!(resume_target.session_jsonl_path, jsonl_path);
        assert_eq!(resume_target.branch.as_deref(), Some("pi/9ef2a1b"));

        // Verify in-process local `--resume` launch resolves directly into `worktree_dir`
        // (not the stale `daemon/home` header) while preserving existing messages!
        let cli = Cli::try_parse_pi_from(vec![
            "--agent-dir".to_owned(),
            agent_dir.to_string_lossy().into_owned(),
            "--cwd".to_owned(),
            resume_target.worktree_cwd.to_string_lossy().into_owned(),
            "--session".to_owned(),
            resume_target
                .session_jsonl_path
                .to_string_lossy()
                .into_owned(),
        ])
        .unwrap();
        let mut config = resolve_app_config(&cli).unwrap();
        let launch = prepare_session_launch(&cli, &mut config, None).unwrap();
        assert_eq!(config.cwd, worktree_dir);
        let resumed = launch.resumed_store.expect("resumed JSONL store");
        assert_eq!(resumed.header().cwd().unwrap(), Some(worktree_dir));
        let messages = resumed
            .load()
            .unwrap()
            .context()
            .unwrap()
            .runtime_messages();
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn attach_selector_navigates_sessions_and_supports_modal_reject_revise_interrupt_and_ctrl_t() {
        let summaries = vec![
            DaemonSessionSummary {
                session_id: "sess-alpha".to_owned(),
                thread: ThreadKey::new("feishu", "oc_alpha"),
                workspace: Some("alpha".to_owned()),
                cwd: PathBuf::from("/tmp/alpha"),
                worktree_path: Some(PathBuf::from("/tmp/wt/alpha/111")),
                branch: Some("pi/111".to_owned()),
                session_jsonl_path: PathBuf::from("/tmp/sess-alpha.jsonl"),
                is_guest_oncall: false,
                is_running: true,
                in_memory: true,
                pending_approvals: 1,
                updated_at_ms: 200,
            },
            DaemonSessionSummary {
                session_id: "sess-beta".to_owned(),
                thread: ThreadKey::new("local-webhook", "default"),
                workspace: None,
                cwd: PathBuf::from("/tmp/home"),
                worktree_path: None,
                branch: None,
                session_jsonl_path: PathBuf::from("/tmp/sess-beta.jsonl"),
                is_guest_oncall: false,
                is_running: false,
                in_memory: false,
                pending_approvals: 0,
                updated_at_ms: 100,
            },
        ];

        let mut selector_app = AttachApp::from_selector(summaries, false);
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| selector_app.render(frame)).unwrap();
        let selector_screen = buffer_text(&terminal);
        assert!(
            selector_screen.contains("sess-alpha") && selector_screen.contains("sess-beta"),
            "expected session selector items, got:\n{selector_screen}"
        );
        assert_eq!(selector_app.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            selector_app.handle_key(key(KeyCode::Enter)),
            Some(AttachCommand::Subscribe {
                target: "sess-beta".to_owned()
            })
        );

        // Revise flow (`r` -> type instruction -> `Enter`), Reject (`n`), Ctrl-C interrupt, and Ctrl-T takeover.
        let snapshot = DaemonSessionSnapshot {
            session_id: "sess-alpha".to_owned(),
            thread: ThreadKey::new("feishu", "oc_alpha"),
            workspace: Some("alpha".to_owned()),
            cwd: PathBuf::from("/tmp/wt/alpha/111"),
            worktree_path: Some(PathBuf::from("/tmp/wt/alpha/111")),
            branch: Some("pi/111".to_owned()),
            session_jsonl_path: PathBuf::from("/tmp/sess-alpha.jsonl"),
            is_running: true,
            in_memory: true,
            messages: Vec::new(),
            pending_approvals: vec![sample_pending_approval("sess-alpha", "appr-99")],
        };
        let mut app = AttachApp::from_snapshot(snapshot);

        // Enter revise mode, type instruction, submit with Enter.
        assert_eq!(app.handle_key(key(KeyCode::Char('r'))), None);
        for ch in "use --dry-run first".chars() {
            assert_eq!(app.handle_key(key(KeyCode::Char(ch))), None);
        }
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AttachCommand::Revise {
                approval_id: "appr-99".to_owned(),
                instruction: "use --dry-run first".to_owned(),
            })
        );
        assert_eq!(
            app.handle_key(key(KeyCode::Char('n'))),
            Some(AttachCommand::Reject {
                approval_id: "appr-99".to_owned(),
                reason: None,
            })
        );
        assert_eq!(
            app.handle_key(key(KeyCode::Char('x'))),
            Some(AttachCommand::Dismiss {
                approval_id: "appr-99".to_owned(),
            })
        );

        // Clear approval and verify Ctrl-C clears draft first, interrupts active run when empty,
        // and detaches when idle; Ctrl-T triggers Takeover.
        let mut resolved = sample_pending_approval("sess-alpha", "appr-99");
        resolved.status = ApprovalStatus::Rejected;
        app.apply_live_event(DaemonLiveEvent::ApprovalResolved {
            session_id: "sess-alpha".to_owned(),
            approval: Box::new(resolved),
        });

        assert_eq!(app.handle_key(key(KeyCode::Char('x'))), None);
        assert_eq!(app.handle_key(ctrl('c')), None); // clears composer draft 'x'
        assert_eq!(
            app.handle_key(ctrl('c')),
            Some(AttachCommand::Interrupt {
                target: "sess-alpha".to_owned()
            })
        );
        app.apply_live_event(DaemonLiveEvent::RunFinished {
            session_id: "sess-alpha".to_owned(),
            claim_id: None,
            deferred_for_approval: false,
            error: None,
        });
        assert_eq!(app.handle_key(ctrl('c')), Some(AttachCommand::Detach));
        assert_eq!(
            app.handle_key(ctrl('t')),
            Some(AttachCommand::Takeover {
                target: "sess-alpha".to_owned()
            })
        );
    }

    #[test]
    fn attach_cli_parses_optional_target_and_takeover_flag_through_extension_splitter() {
        let (args, ext) = split_extension_flags(vec![
            "attach".to_owned(),
            "feishu:oc_payments".to_owned(),
            "--takeover".to_owned(),
        ]);
        assert!(ext.is_empty());
        let parsed = Cli::try_parse_pi_from(args).unwrap();
        assert!(matches!(
            parsed.command,
            Some(CliCommand::Attach {
                target: Some(ref t),
                takeover: true,
            }) if t == "feishu:oc_payments"
        ));

        let (args_selector, ext_selector) = split_extension_flags(vec!["attach".to_owned()]);
        assert!(ext_selector.is_empty());
        let parsed_selector = Cli::try_parse_pi_from(args_selector).unwrap();
        assert!(matches!(
            parsed_selector.command,
            Some(CliCommand::Attach {
                target: None,
                takeover: false,
            })
        ));
    }
}
