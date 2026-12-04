//! Interactive Ratatui frontend owning terminal presentation, input routing, and event loop orchestration.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use pi_coding::ProjectTrustService;
use pi_session::{PiSession, SessionInput, SessionResetReason, SessionUpdate};
use ratatui::layout::Rect;

use crate::cli::AuthCommand;
use crate::commands::auth;
use crate::modes::InteractiveRequestReceivers;

mod bench_harness;
mod bottom_pane;
pub(crate) mod clipboard;
mod components;
mod controller;
pub(crate) mod diff;
pub(crate) mod extensions;
pub(crate) mod footer;
mod input;
pub(crate) mod keybindings;
mod layout_cache;
mod message;
mod session_catalog;
pub(crate) mod settings_view;
mod slash_commands;
mod state;
mod terminal;
pub(crate) mod text_selection;
pub(crate) mod theme;
pub(crate) mod tool_renderers;
mod transcript;
mod view;

#[cfg(test)]
mod tests;

pub(crate) use bench_harness::bench_support;
use bottom_pane::activate_bottom_view_for_command;
use clipboard::{ClipboardWriter, SystemClipboard};
use components::ComposerInput;
use controller::{
    KeyUi, can_paste_to_composer, handle_copy_command, handle_copy_shortcut, handle_key,
    handle_mouse_event, paste_into_composer, submit_editor,
};
use input::InputStream as EventStream;
use message::AppMessage;
use slash_commands::{EffectMode, spawn_effect};
use state::{
    App, AuthOperation, AuthRequest, InputHistory, RegisteredPluginInventory, SessionRebindScope,
    app_for_session,
};
use terminal::{
    RgbColor, TerminalSession, TuiTerminal, UiPalette, background_from_colorfgbg, markdown_theme,
};
pub(crate) use terminal::{
    TerminalAppearance, install_terminal_panic_hook_once, mark_raw_terminal_active,
    select_project_trust, take_active_terminal_fullscreen,
};
use text_selection::ScreenTextSurface;
use transcript::{EditPreviewDone, TranscriptItem, compute_tool_edit_preview};
pub(crate) use transcript::{ShellState, ToolState};
use view::{UiAreas, draw_with_areas};

const ACTIVITY_ANIMATION_INTERVAL: Duration = Duration::from_millis(80);
const MIN_FRAME_INTERVAL: Duration = Duration::from_nanos(8_333_334);
const ACTIVITY_FRAME_COUNT: usize = 11;
const STATUS_DOT: &str = "•";
const PAGE_SCROLL_OVERLAP: usize = 4;
const COMPOSER_TEXT_OFFSET: u16 = 2;

pub(crate) async fn run(
    session_handle: PiSession,
    fullscreen: bool,
    initial_prompt: Option<SessionInput>,
    project_trust: ProjectTrustService,
    interactive_requests: InteractiveRequestReceivers,
    agent_dir: PathBuf,
) -> Result<(), String> {
    let palette = UiPalette::detect();
    let mut terminal = TerminalSession::new(fullscreen).map_err(|error| error.to_string())?;
    let result = run_loop(
        &mut terminal,
        session_handle,
        initial_prompt,
        palette,
        project_trust,
        interactive_requests,
        agent_dir,
    )
    .await;
    terminal.finish().map_err(|error| error.to_string())?;
    result
}

fn render_tui_frame(
    terminal: &mut TuiTerminal,
    app: &App,
    palette: UiPalette,
) -> Result<(ScreenTextSurface, u16), String> {
    app.extension_surface.begin_frame();
    let mut areas = UiAreas::default();
    let completed = terminal
        .draw(|frame| {
            areas = draw_with_areas(frame, app, palette);
        })
        .map_err(|error| error.to_string())?;
    let result = (
        ScreenTextSurface::capture(completed.buffer),
        areas.transcript.height,
    );
    let paint = app.extension_surface.prepare_frame(completed.buffer);
    paint.emit(terminal).map_err(|error| error.to_string())?;
    Ok(result)
}

fn is_cwd_trusted(project_trust: &ProjectTrustService, cwd: &Path) -> bool {
    matches!(
        project_trust.evaluate(cwd),
        Ok(pi_coding::ProjectTrustEvaluation::Known(true))
    )
}

async fn run_loop(
    terminal: &mut TerminalSession,
    session_handle: PiSession,
    initial_prompt: Option<SessionInput>,
    mut palette: UiPalette,
    project_trust: ProjectTrustService,
    interactive_requests: InteractiveRequestReceivers,
    agent_dir: PathBuf,
) -> Result<(), String> {
    let detected_palette = palette;
    let InteractiveRequestReceivers {
        project_trust: mut trust_requests,
        plugin_surface: mut surface_requests,
        ..
    } = interactive_requests;
    if let Some(selected) = surface_requests
        .theme
        .as_deref()
        .and_then(extensions::host::theme)
    {
        palette = selected;
    }
    let mut observation = session_handle.observe();
    let mut session = observation.current();
    let project_trusted = is_cwd_trusted(&project_trust, session.catalog().cwd());
    let mut app = app_for_session(
        &session,
        observation.snapshot(),
        &agent_dir,
        project_trusted,
        detected_palette.terminal_appearance,
    );
    app.has_terminal_background
        .set(detected_palette.has_background());
    app.epoch = observation.version().epoch;
    app.async_edit_previews = true;
    let (effect_sender, mut effect_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (preview_sender, mut preview_receiver) = tokio::sync::mpsc::unbounded_channel();
    let (paste_sender, mut paste_receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut paste_pending = false;
    if let Some(prompt) = initial_prompt {
        app.input_history.record(prompt.text());
        spawn_effect(
            &mut app,
            Arc::clone(&session),
            session_handle.clone(),
            prompt,
            EffectMode::Submit,
            effect_sender.clone(),
        );
    }
    let mut events = if let Some(startup) = surface_requests.take_startup() {
        app.extension_surface = startup.surface;
        let snapshot = surface_requests
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        app.input.set_text(snapshot.editor_text.clone());
        app.tools_expanded = snapshot.tools_expanded;
        startup.input
    } else {
        EventStream::new()
    };
    app.extension_surface
        .set_images_enabled(surface_requests.show_images);

    let mut clipboard = SystemClipboard::default();
    let mut animation_tick = tokio::time::interval(ACTIVITY_ANIMATION_INTERVAL);
    animation_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut generation_status_override = None;
    let (mut surface, mut transcript_viewport_height) =
        render_tui_frame(terminal.terminal_mut(), &app, palette)?;
    surface_requests.publish_regions(&mut app.extension_surface);
    let mut last_frame_at = Instant::now();
    let mut redraw_pending = false;
    while !app.quit {
        let next_frame_at = last_frame_at
            .checked_add(MIN_FRAME_INTERVAL)
            .unwrap_or(last_frame_at);
        let mouse_deadline = app.extension_surface.mouse_deadline();
        tokio::select! {
            _ = tokio::time::sleep_until(next_frame_at.into()), if redraw_pending => {
                (surface, transcript_viewport_height) =
                    render_tui_frame(terminal.terminal_mut(), &app, palette)?;
                surface_requests.publish_regions(&mut app.extension_surface);
                last_frame_at = Instant::now();
                redraw_pending = false;
                continue;
            }
            (terminal_packet, forwarded) = async {
                if let Some((event, forwarded)) = app.extension_surface.pop_input() {
                    (Some(Ok(input::InputPacket { event: Some(event), data: None })), forwarded)
                } else {
                    (events.next().await, false)
                }
            }, if app.extension_surface.can_accept_input() => {
                let snapshot = surface_requests.snapshot.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                let terminal_event = match terminal_packet {
                    Some(Ok(packet)) => {
                        if !forwarded
                            && app.trust_prompt.is_none()
                            && app.active_bottom_view().is_none()
                            && app.extension_surface.input_packet(packet.event.clone(), packet.data.as_deref(), &snapshot).consumed()
                        {
                            redraw_pending = true;
                            continue;
                        }
                        match packet.event {
                            Some(event) => Some(Ok(event)),
                            None => continue,
                        }
                    }
                    Some(Err(error)) => Some(Err(error)),
                    None => None,
                };
                match terminal_event {
                    Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                        let copied_selection = terminal.fullscreen
                            && handle_copy_shortcut(key, &mut app, &surface, &mut clipboard);
                        let paste_shortcut = app
                            .keybindings
                            .matches(key, keybindings::AppAction::PasteImage);
                        if !copied_selection && paste_shortcut && can_paste_to_composer(&app) {
                            if !paste_pending {
                                paste_pending = true;
                                let sender = paste_sender.clone();
                                let epoch = app.epoch;
                                let draft = app.input.text();
                                tokio::spawn(async move {
                                    let result = clipboard::read_clipboard_paste().await;
                                    let _ = sender.send((epoch, draft, result));
                                });
                            }
                        } else if !copied_selection {
                            app.screen_selection = None;
                            let mut ui = KeyUi {
                                clipboard: &mut clipboard,
                                transcript_viewport_height,
                            };
                            handle_key(
                                key,
                                &mut app,
                                &session,
                                &session_handle,
                                &project_trust,
                                &effect_sender,
                                &mut ui,
                            );
                        }
                    }
                    Some(Ok(Event::Mouse(mouse))) if terminal.fullscreen => {
                        handle_mouse_event(mouse, &mut app, &surface, &mut clipboard);
                    }
                    Some(Ok(Event::Paste(text))) if app.trust_prompt.is_none() => {
                        paste_into_composer(&mut app, &text);
                    }
                    Some(Ok(Event::Resize(_, _))) => app.screen_selection = None,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error.to_string()),
                    None => app.quit = true,
                }
            }
            session_update = observation.recv() => match session_update {
                Some(SessionUpdate::Event { event, .. }) => {
                    app.update(AppMessage::SessionEvent {
                        event: Box::new(event),
                        snapshot: Box::new(session.snapshot()),
                    });
                }
                Some(SessionUpdate::Reset { version, reason: SessionResetReason::Replacement, snapshot }) => {
                    session = observation.current();
                    let project_trusted = is_cwd_trusted(&project_trust, session.catalog().cwd());
                    app.rebind_session(
                        &session,
                        &snapshot,
                        &agent_dir,
                        project_trusted,
                        detected_palette.terminal_appearance,
                        SessionRebindScope::Replacement {
                            epoch: version.epoch,
                            status_override: generation_status_override.take(),
                        },
                    );
                }
                Some(SessionUpdate::Reset { reason: SessionResetReason::Lagged { .. }, snapshot, .. }) => {
                    let project_trusted = is_cwd_trusted(&project_trust, session.catalog().cwd());
                    app.rebind_session(
                        &session,
                        &snapshot,
                        &agent_dir,
                        project_trusted,
                        detected_palette.terminal_appearance,
                        SessionRebindScope::LagRecovery,
                    );
                }
                None => app.update(AppMessage::Quit),
            },
            Some(done) = effect_receiver.recv() => {
                let current_epoch = done.epoch == app.epoch;
                let refresh_transcript = done.refresh_transcript;
                app.update(AppMessage::EffectCompleted(done));
                if current_epoch && refresh_transcript {
                    let project_trusted = is_cwd_trusted(&project_trust, session.catalog().cwd());
                    app.rebind_session(
                        &session,
                        &session.snapshot(),
                        &agent_dir,
                        project_trusted,
                        detected_palette.terminal_appearance,
                        SessionRebindScope::TranscriptRefresh,
                    );
                } else if current_epoch {
                    app.sync_snapshot(&session.snapshot());
                }
            }
            Some(done) = preview_receiver.recv() => {
                app.update(AppMessage::EditPreviewCompleted(done));
            }
            Some((epoch, draft, result)) = paste_receiver.recv() => {
                paste_pending = false;
                if epoch == app.epoch && draft == app.input.text() && can_paste_to_composer(&app) {
                    match result {
                        Ok(Some(text)) => paste_into_composer(&mut app, &text),
                        Ok(None) => app.status = "Clipboard contains no image or text".to_string(),
                        Err(error) => app.status = format!("Paste failed: {error}"),
                    }
                }
            }
            Some(request) = surface_requests.recv() => {
                use extensions::Effect;
                let snapshot = surface_requests
                    .snapshot
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(effect) = app.extension_surface.handle_request(request, &snapshot) {
                    match effect {
                        Effect::ClearOwner { owner } => terminal.clear_owner(&owner)?,
                        Effect::HostOperation { owner, id, operation } => {
                            let result = extensions::host::execute(
                                operation,
                                terminal,
                                &mut clipboard,
                                session.catalog().cwd(),
                                surface_requests.external_editor.as_deref(),
                            )
                            .await;
                            app.extension_surface
                                .finish_host_operation(&owner, id, result, &snapshot);
                        }
                        Effect::Product { owner, command } => match command {
                            pi_plugin::UiProductCommand::AppAction { action } => {
                                use pi_plugin::UiAppAction as A;
                                let key = match action {
                                    A::Clear => Some((KeyCode::Char('c'), KeyModifiers::CONTROL)),
                                    A::Interrupt => Some((KeyCode::Esc, KeyModifiers::NONE)),
                                    A::Exit => Some((KeyCode::Char('d'), KeyModifiers::CONTROL)),
                                    A::Paste => Some((KeyCode::Char('v'), KeyModifiers::CONTROL)),
                                    A::FollowUp => Some((KeyCode::Enter, KeyModifiers::ALT)),
                                    _ => None,
                                };
                                if let Some((code, modifiers)) = key {
                                    app.extension_surface
                                        .forward(Event::Key(KeyEvent::new(code, modifiers)));
                                    continue;
                                }
                                match action {
                                    A::Copy => {
                                        if let Some(text) = app
                                            .screen_selection
                                            .and_then(|selection| surface.selected_text(selection))
                                        {
                                            let _ = clipboard.set_text(&text);
                                        } else {
                                            handle_copy_command(&mut app, &mut clipboard);
                                        }
                                    }
                                    A::Dequeue => {
                                        if let Ok(queue) = session.clear_queue() {
                                            let text = queue
                                                .steering
                                                .into_iter()
                                                .chain(queue.follow_up)
                                                .chain([app.input.text()])
                                                .filter(|text| !text.is_empty())
                                                .collect::<Vec<_>>()
                                                .join("\n\n");
                                            app.input.set_text(text);
                                        }
                                    }
                                    A::Tree | A::Fork | A::Resume => {
                                        let draft = app.input.text();
                                        let command = match action {
                                            A::Tree => "/tree",
                                            A::Fork => "/fork",
                                            _ => "/resume",
                                        };
                                        activate_bottom_view_for_command(&mut app, command);
                                        app.input.set_text(draft);
                                    }
                                    A::NewSession => {
                                        app.input.set_text("/new");
                                        submit_editor(
                                            &mut app,
                                            &session,
                                            &session_handle,
                                            &project_trust,
                                            &effect_sender,
                                            &mut clipboard,
                                            EffectMode::Submit,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            pi_plugin::UiProductCommand::EditorText { text, append } => {
                                if !append {
                                    app.input = ComposerInput::default();
                                }
                                app.input.insert_str(text);
                            }
                            pi_plugin::UiProductCommand::ToolsExpanded { expanded } => {
                                app.tools_expanded = expanded;
                            }
                            pi_plugin::UiProductCommand::Title { title } => {
                                extensions::host::set_title(&title)?;
                            }
                            pi_plugin::UiProductCommand::Theme { name } => {
                                if name.trim().eq_ignore_ascii_case(theme::SYSTEM_THEME_NAME) {
                                    palette = detected_palette;
                                } else if let Some(next) = extensions::host::theme(&name) {
                                    palette = next;
                                }
                                app.set_theme_by_name(&name, detected_palette.terminal_appearance);
                            }
                            pi_plugin::UiProductCommand::Progress { active } => {
                                terminal.set_progress(&owner, active)?;
                            }
                            pi_plugin::UiProductCommand::ProgramStatus {
                                state,
                                text,
                                progress,
                            } => terminal.set_program_status(&owner, state, text, progress)?,
                            pi_plugin::UiProductCommand::Submit { text } => {
                                app.input = ComposerInput::default();
                                app.input.insert_str(text);
                                app.extension_surface.forward(Event::Key(KeyEvent::new(
                                    KeyCode::Enter,
                                    KeyModifiers::NONE,
                                )));
                            }
                        },
                    }
                }
            }
            Some(request) = trust_requests.recv() => {
                app.update(AppMessage::TrustRequested(request));
            }
            _ = tokio::time::sleep_until(mouse_deadline.unwrap_or_else(Instant::now).into()), if mouse_deadline.is_some() => {
                app.extension_surface.expire_mouse();
            }
            _ = animation_tick.tick(), if app.has_active_animation() => {
                app.update(AppMessage::AnimationTick);
            }
        }
        if app.extension_surface.take_mouse_selection_reset() {
            app.screen_selection = None;
        }
        if app.trust_prompt.is_some() || app.active_bottom_view().is_some() {
            app.extension_surface.cancel_mouse();
        }
        if let Some(host_op) = app.pending_host_op.take() {
            drop(events);
            let result = extensions::host::execute(
                host_op,
                terminal,
                &mut clipboard,
                session.catalog().cwd(),
                surface_requests.external_editor.as_deref(),
            )
            .await;
            events = EventStream::new();
            match result {
                Ok(Some(updated_text)) => {
                    app.input.set_text(updated_text);
                    app.status = "Updated draft from external editor".to_string();
                }
                Ok(None) => {
                    app.status = "Resumed".to_string();
                }
                Err(error) => {
                    app.status = format!("Error: {error}");
                }
            }
        }
        if let Some(request) = app.pending_auth.take() {
            drop(events);
            let result = run_auth_request(terminal, &agent_dir, &request).await;
            events = EventStream::new();
            match result {
                Ok(status) => match session_handle.reload().await {
                    Ok(()) => {
                        let status = match app.refresh_auth_choices(&agent_dir) {
                            Ok(()) => status,
                            Err(error) => {
                                format!("Credential changed, but catalog refresh failed: {error}")
                            }
                        };
                        generation_status_override = Some(status.clone());
                        app.status = status;
                    }
                    Err(error) => {
                        app.status =
                            format!("Credential changed, but session reload failed: {error}");
                    }
                },
                Err(error) => app.status = format!("Authentication error: {error}"),
            }
        }
        let size = terminal.terminal_mut().size().map_err(|e| e.to_string())?;
        let snapshot = pi_plugin::UiSurfaceSnapshot {
            columns: size.width,
            rows: size.height,
            editor_text: app.input.text(),
            tools_expanded: app.tools_expanded,
            is_running: app.is_running || app.awaiting_assistant,
            transcript: if app.extension_surface.renders_transcript() {
                extensions::transcript_snapshot(&app)
            } else {
                Vec::new()
            },
            transcript_width: size.width,
            areas: view::extension_surface_areas(Rect::new(0, 0, size.width, size.height), &app),
            regions: app.extension_surface.region_snapshots(),
        };
        let mut shared = surface_requests
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *shared != snapshot {
            *shared = snapshot.clone();
            app.extension_surface.refresh(&snapshot);
        }
        spawn_pending_edit_previews(&mut app, &preview_sender);
        redraw_pending = true;
    }
    session.abort();
    session.abort_shell();
    Ok(())
}

fn spawn_pending_edit_previews(
    app: &mut App,
    sender: &tokio::sync::mpsc::UnboundedSender<EditPreviewDone>,
) {
    for job in app.pending_edit_preview_jobs.drain(..) {
        let tx = sender.clone();
        tokio::task::spawn_blocking(move || {
            let preview = compute_tool_edit_preview(&job.tool_name, &job.cwd, &job.args);
            let _ = tx.send(EditPreviewDone {
                epoch: job.epoch,
                tool_call_id: job.tool_call_id,
                args_key: job.args_key,
                preview,
            });
        });
    }
}

async fn run_auth_request(
    terminal: &mut TerminalSession,
    agent_dir: &Path,
    request: &AuthRequest,
) -> Result<String, String> {
    if let Err(error) = terminal.restore() {
        let _ = terminal.resume();
        return Err(format!("failed to suspend the TUI: {error}"));
    }
    let command = match request.operation {
        AuthOperation::Login => AuthCommand::Login {
            provider: Some(request.provider.clone()),
            api_key: false,
            oauth: false,
            oauth_token: false,
            token: None,
            refresh_token: None,
            expires: None,
        },
        AuthOperation::Logout => AuthCommand::Logout {
            provider: request.provider.clone(),
        },
    };
    let auth_result = auth::run(agent_dir, &command).await;
    let resume_result = terminal.resume().map_err(|error| error.to_string());
    match (auth_result, resume_result) {
        (Err(auth_error), Err(resume_error)) => Err(format!(
            "{auth_error}; additionally failed to restore the TUI: {resume_error}"
        )),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(format!("failed to restore the TUI: {error}")),
        (Ok(()), Ok(())) => Ok(match request.operation {
            AuthOperation::Login => format!("Configured authentication for {}", request.provider),
            AuthOperation::Logout => format!(
                "Removed stored credential for {} · environment and models.json credentials are unchanged",
                request.provider
            ),
        }),
    }
}
