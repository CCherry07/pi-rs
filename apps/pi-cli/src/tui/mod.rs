//! Interactive Ratatui frontend owning terminal presentation, input routing, and event loop orchestration.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use pi_coding::ProjectTrustService;
use pi_session::{PiSession, SessionInput, SessionResetReason, SessionUpdate};
use ratatui::layout::Rect;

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
mod login_dialog;
mod message;
mod pi_logo;
pub(in crate::tui) mod presentation;
pub(crate) mod ratatui_host;
mod search;
mod session_catalog;
pub(crate) mod settings_view;
mod slash_commands;
mod state;
mod system_theme;
mod terminal;
pub(crate) mod text_selection;
pub(crate) mod theme;
pub(crate) mod tool_renderers;
mod transcript;
mod view;

#[cfg(test)]
mod tests;

pub(crate) use bench_harness::bench_support;
use clipboard::{ClipboardWriter, SystemClipboard};
use components::ComposerInput;
use controller::{
    KeyUi, can_paste_to_composer, execute_app_action, handle_copy_command, handle_copy_shortcut,
    handle_key, handle_mouse_event, paste_into_composer, set_tools_expanded,
    step_selection_auto_scroll, submit_editor,
};
pub(crate) use input::InputStream;
use input::InputStream as EventStream;
use message::AppMessage;
use slash_commands::{EffectMode, spawn_effect};
use state::{
    App, AuthOperation, InputHistory, RegisteredPluginInventory, SessionRebindScope,
    app_for_session,
};
use terminal::{RgbColor, TuiTerminal, UiPalette, background_from_colorfgbg};
pub(crate) use terminal::{
    TerminalAppearance, TerminalSession, install_terminal_panic_hook_once,
    mark_raw_terminal_active, select_project_trust, take_active_terminal_fullscreen,
};
use text_selection::ScreenTextSurface;
use transcript::{EditPreviewDone, TranscriptItem, compute_tool_edit_preview};
pub(crate) use transcript::{ShellState, ToolState};
use view::{UiAreas, draw_with_areas_and_cursor_mode};

const ACTIVITY_ANIMATION_INTERVAL: Duration = Duration::from_millis(80);
const MIN_FRAME_INTERVAL: Duration = Duration::from_nanos(8_333_334);
const ACTIVITY_FRAME_COUNT: usize = 10;
const PAGE_SCROLL_OVERLAP: usize = 4;
const MAX_DRAINED_INPUT_PACKETS: usize = 256;
#[cfg(test)]
const COMPOSER_TEXT_OFFSET: u16 = 0;

pub(crate) fn render_standalone_tool_presentation(
    doc: &pi_plugin::Presentation,
    width: usize,
    expand_hint: &str,
    theme: &theme::Theme,
) -> Vec<ratatui::text::Line<'static>> {
    let preferences = pi_plugin::PresentationPreferences::default();
    presentation::render_presentation(
        doc,
        &presentation::PresentationRenderCtx {
            pad: 1,
            width: width.max(1),
            expand_hint,
            code_indent: "  ",
            hyperlinks: false,
            mermaid_mode: pi_settings::MermaidModeSetting::Off,
            show_images: false,
            animation_frame: 0,
            preferences,
            theme,
        },
    )
    .lines
}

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
    match result {
        Ok(exit_output) => {
            terminal
                .finish_with_output(exit_output.as_deref())
                .map_err(|error| error.to_string())?;
            Ok(())
        }
        Err(error) => {
            let _ = terminal.finish();
            Err(error)
        }
    }
}

fn render_tui_frame(
    terminal: &mut TuiTerminal,
    app: &App,
    palette: UiPalette,
    surface: &mut ScreenTextSurface,
    fullscreen: bool,
    force_clear: bool,
) -> Result<(u16, ratatui::layout::Size), String> {
    let show_hardware_cursor = app
        .ui_settings
        .show_hardware_cursor
        .unwrap_or_else(terminal::hardware_cursor_enabled);
    let _ = crossterm::queue!(
        terminal.backend_mut(),
        crossterm::terminal::BeginSynchronizedUpdate
    );
    if force_clear {
        if fullscreen {
            let _ = terminal::write_disable_autowrap(terminal.backend_mut());
        }
        // Use `Terminal::resize` instead of `Terminal::clear` so we emit `\x1b[2J` and reset the
        // back buffer without calling `get_cursor_position()` (`\x1b[6n`), which would race with
        // `InputStream` for `/dev/tty` reads.
        let area: Rect = terminal.size().map_err(|error| error.to_string())?.into();
        terminal.resize(area).map_err(|error| error.to_string())?;
    }
    app.extension_surface.begin_frame();
    let mut areas = UiAreas::default();
    let draw_result = terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, app, palette, show_hardware_cursor);
        })
        .map_err(|error| error.to_string());
    let finish_result = match draw_result {
        Ok(completed) => {
            surface.capture_into(completed.buffer);
            let rendered_size = completed.area.as_size();
            let result = (areas.transcript.height, rendered_size);
            let paint = app.extension_surface.prepare_frame(completed.buffer);
            paint
                .emit(terminal)
                .and_then(|()| {
                    terminal::sync_ime_cursor(terminal, areas.ime_cursor, show_hardware_cursor)
                })
                .map(|()| result)
                .map_err(|error| error.to_string())
        }
        Err(error) => Err(error),
    };
    let _ = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::EndSynchronizedUpdate
    );
    finish_result
}

fn session_cwd(session: &pi_session::AgentSession) -> PathBuf {
    use pi_coding::CodingContextExt;
    session
        .catalog()
        .env()
        .cwd()
        .unwrap_or_else(|| PathBuf::from("."))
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
) -> Result<Option<String>, String> {
    let mut detected_palette = palette;
    let mut live_palette_slots: [Option<RgbColor>; 16] = detected_palette
        .terminal_colors
        .palette
        .map_or([None; 16], |p| p.map(Some));
    let InteractiveRequestReceivers {
        project_trust: mut trust_requests,
        plugin_surface: mut surface_requests,
        tui_overlays: mut tui_overlay_rx,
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
    let project_trusted = is_cwd_trusted(&project_trust, &session_cwd(&session));
    let mut app = app_for_session(
        &session,
        observation.snapshot(),
        &agent_dir,
        project_trusted,
        detected_palette.terminal_appearance,
    );
    // CLI `--no-fullscreen` explicitly forces regular mode; otherwise honor persisted `tuiMode`.
    if !terminal.fullscreen {
        app.fullscreen = false;
    } else if !app.fullscreen {
        terminal
            .set_fullscreen(false)
            .map_err(|error| error.to_string())?;
    }
    app.has_terminal_background
        .set(detected_palette.has_background());
    app.terminal_colors.set(detected_palette.terminal_colors);
    app.quantize_256 = !theme::supports_truecolor();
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
    let (login_sender, mut login_receiver) =
        tokio::sync::mpsc::unbounded_channel::<login_dialog::LoginUiEvent>();
    let mut animation_tick = tokio::time::interval(ACTIVITY_ANIMATION_INTERVAL);
    animation_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut theme_watch_tick = tokio::time::interval(Duration::from_millis(250));
    theme_watch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut auto_scroll_tick = tokio::time::interval(state::SELECTION_AUTO_SCROLL_INTERVAL);
    auto_scroll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut generation_status_override = None;
    let _ = terminal::emit_palette_query(terminal.terminal_mut().backend_mut());
    let mut surface = ScreenTextSurface::default();
    let initial_fullscreen = terminal.fullscreen;
    let (mut transcript_viewport_height, initial_size) = render_tui_frame(
        terminal.terminal_mut(),
        &app,
        palette,
        &mut surface,
        initial_fullscreen,
        false,
    )?;
    let mut cached_terminal_size = Some(initial_size);
    surface_requests.publish_regions(&mut app.extension_surface);
    let mut last_frame_at = Instant::now();
    let mut redraw_pending = false;
    let mut force_clear_screen = false;
    while !app.quit {
        let next_frame_at = last_frame_at
            .checked_add(MIN_FRAME_INTERVAL)
            .unwrap_or(last_frame_at);
        let mouse_deadline = app.extension_surface.mouse_deadline();
        let ui_timer_deadline = app.ui_timer_deadline();
        let mut sync_snapshot = true;
        let mut transcript_dirty = true;
        let mut mark_redraw = true;
        tokio::select! {
            _ = tokio::time::sleep_until(next_frame_at.into()), if redraw_pending => {
                if app.extension_surface.can_accept_input() {
                    let outcome = process_terminal_input_batch(
                        &mut InputLoopCtx {
                            app: &mut app,
                            terminal,
                            events: &mut events,
                            session: &session,
                            session_handle: &session_handle,
                            project_trust: &project_trust,
                            effect_sender: &effect_sender,
                            paste_sender: &paste_sender,
                            paste_pending: &mut paste_pending,
                            clipboard: &mut clipboard,
                            surface: &surface,
                            transcript_viewport_height,
                            surface_requests: &surface_requests,
                            palette: &mut palette,
                            detected_palette: &mut detected_palette,
                            live_palette_slots: &mut live_palette_slots,
                            cached_terminal_size: &mut cached_terminal_size,
                        },
                        None,
                    )?;
                    if app.quit {
                        break;
                    }
                    force_clear_screen |= outcome.force_clear;
                    let needs_post_sync = outcome.sync_snapshot
                        || app.fullscreen != terminal.fullscreen
                        || app.pending_host_op.is_some()
                        || app.pending_auth.is_some()
                        || !app.pending_edit_preview_jobs.is_empty();
                    if needs_post_sync {
                        sync_post_event_state(
                            &mut app,
                            terminal,
                            &mut events,
                            &session,
                            &session_handle,
                            &mut clipboard,
                            surface_requests.external_editor.as_deref(),
                            &surface_requests.snapshot,
                            &agent_dir,
                            &login_sender,
                            &mut generation_status_override,
                            &preview_sender,
                            &mut cached_terminal_size,
                            outcome.sync_snapshot,
                            outcome.transcript_dirty,
                        )
                        .await?;
                    } else if app.extension_surface.take_mouse_selection_reset() {
                        app.screen_selection = None;
                    }
                }
                let rendered_size;
                let clear_before_draw =
                    std::mem::take(&mut force_clear_screen) || cached_terminal_size.is_none();
                let fullscreen = terminal.fullscreen;
                (transcript_viewport_height, rendered_size) = render_tui_frame(
                    terminal.terminal_mut(),
                    &app,
                    palette,
                    &mut surface,
                    fullscreen,
                    clear_before_draw,
                )?;
                cached_terminal_size = Some(rendered_size);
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
                let outcome = process_terminal_input_batch(
                    &mut InputLoopCtx {
                        app: &mut app,
                        terminal,
                        events: &mut events,
                        session: &session,
                        session_handle: &session_handle,
                        project_trust: &project_trust,
                        effect_sender: &effect_sender,
                        paste_sender: &paste_sender,
                        paste_pending: &mut paste_pending,
                        clipboard: &mut clipboard,
                        surface: &surface,
                        transcript_viewport_height,
                        surface_requests: &surface_requests,
                        palette: &mut palette,
                        detected_palette: &mut detected_palette,
                        live_palette_slots: &mut live_palette_slots,
                        cached_terminal_size: &mut cached_terminal_size,
                    },
                    Some((terminal_packet, forwarded)),
                )?;
                sync_snapshot = outcome.sync_snapshot;
                transcript_dirty = outcome.transcript_dirty;
                mark_redraw = outcome.redraw;
                force_clear_screen |= outcome.force_clear;
                if !mark_redraw
                    && !sync_snapshot
                    && !app.quit
                    && app.fullscreen == terminal.fullscreen
                    && app.pending_host_op.is_none()
                    && app.pending_auth.is_none()
                    && app.pending_edit_preview_jobs.is_empty()
                {
                    if app.extension_surface.take_mouse_selection_reset() {
                        app.screen_selection = None;
                        redraw_pending = true;
                    }
                    continue;
                }
            }
            session_update = observation.recv() => match session_update {
                Some(SessionUpdate::Event { event, .. }) => {
                    app.update(AppMessage::SessionEvent {
                        event: Box::new(event),
                        snapshot: Box::new(session.snapshot()),
                    });
                    let _ = drain_tui_effects_and_commands(
                        &mut app,
                        &session,
                        &session_handle,
                        &project_trust,
                        &effect_sender,
                        &mut clipboard,
                    );
                }
                Some(SessionUpdate::Reset { version, reason: SessionResetReason::Replacement, snapshot }) => {
                    session = observation.current();
                    let project_trusted = is_cwd_trusted(&project_trust, &session_cwd(&session));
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
                    let project_trusted = is_cwd_trusted(&project_trust, &session_cwd(&session));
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
            _ = async {
                if let Some(sig) = app.plugin_overlay_signal.as_ref() {
                    sig.wait().await;
                }
            }, if app.plugin_overlay.is_some() && app.plugin_overlay_signal.is_some() => {
                if let Some(mut overlay) = app.plugin_overlay.take() {
                    overlay.cancel();
                }
                app.plugin_overlay_signal = None;
                app.last_plugin_popover_area
                    .set(ratatui::layout::Rect::default());
                app.last_plugin_bottom_pane_area
                    .set(ratatui::layout::Rect::default());
                if app.active_bottom_view() == Some(bottom_pane::BottomPaneView::PluginOverlay) {
                    app.pop_bottom_view();
                }
                app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
            }
            Some(req) = tui_overlay_rx.recv() => {
                if let Some(mut prev) = app.plugin_overlay.take() {
                    prev.cancel();
                }
                if app.active_bottom_view() == Some(bottom_pane::BottomPaneView::PluginOverlay) {
                    app.pop_bottom_view();
                }
                app.last_plugin_popover_area
                    .set(ratatui::layout::Rect::default());
                app.last_plugin_bottom_pane_area
                    .set(ratatui::layout::Rect::default());
                if !req.signal.is_aborted() {
                    let is_bottom_pane = matches!(
                        req.overlay.placement(),
                        pi_plugin::ratatui::TuiOverlayPlacement::BottomPane
                    );
                    app.plugin_overlay = Some(req.overlay);
                    app.plugin_overlay_signal = Some(req.signal);
                    if is_bottom_pane {
                        app.push_bottom_view(bottom_pane::BottomPaneView::PluginOverlay);
                    }
                    app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
                }
            }
            Some(done) = effect_receiver.recv() => {
                let current_epoch = done.epoch == app.epoch;
                let refresh_transcript = done.refresh_transcript;
                app.update(AppMessage::EffectCompleted(done));
                if current_epoch && refresh_transcript {
                    let project_trusted = is_cwd_trusted(&project_trust, &session_cwd(&session));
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
                let mut any_visual_dirty = false;
                let mut any_snapshot_dirty = false;
                let mut any_transcript_dirty = false;
                let mut forward_continue = false;
                let mut next_request = Some(request);
                let mut drained = 0usize;
                while let Some(request) = next_request {
                    drained += 1;
                    let req_outcome = app
                        .extension_surface
                        .handle_request_tracked(request, &snapshot);
                    any_visual_dirty |= req_outcome.visual_dirty;
                    any_snapshot_dirty |= req_outcome.snapshot_dirty;
                    if let Some(effect) = req_outcome.effect {
                        any_transcript_dirty = true;
                        match effect {
                            Effect::ClearOwner { owner } => terminal.clear_owner(&owner)?,
                            Effect::HostOperation {
                                owner,
                                id,
                                operation,
                            } => {
                                let cwd = session_cwd(&session);
                                let result = extensions::host::execute(
                                    operation,
                                    terminal,
                                    &mut clipboard,
                                    &cwd,
                                    surface_requests.external_editor.as_deref(),
                                )
                                .await;
                                app.extension_surface
                                    .finish_host_operation(&owner, id, result, &snapshot);
                            }
                            Effect::Product { owner, command } => match command {
                                pi_plugin::UiProductCommand::AppAction { action } => {
                                    use pi_plugin::UiAppAction as A;
                                    match action {
                                        A::Clear => {
                                            app.extension_surface.forward(Event::Key(
                                                KeyEvent::new(
                                                    KeyCode::Char('c'),
                                                    KeyModifiers::CONTROL,
                                                ),
                                            ));
                                            forward_continue = true;
                                            break;
                                        }
                                        A::Interrupt => {
                                            app.extension_surface.forward(Event::Key(
                                                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                                            ));
                                            forward_continue = true;
                                            break;
                                        }
                                        A::Exit => {
                                            app.extension_surface.forward(Event::Key(
                                                KeyEvent::new(
                                                    KeyCode::Char('d'),
                                                    KeyModifiers::CONTROL,
                                                ),
                                            ));
                                            forward_continue = true;
                                            break;
                                        }
                                        A::Paste => {
                                            if can_paste_to_composer(&app) && !paste_pending {
                                                paste_pending = true;
                                                let sender = paste_sender.clone();
                                                let epoch = app.epoch;
                                                let draft = app.input.text();
                                                tokio::spawn(async move {
                                                    let result =
                                                        clipboard::read_clipboard_paste().await;
                                                    let _ = sender.send((epoch, draft, result));
                                                });
                                            }
                                        }
                                        A::FollowUp => {
                                            submit_editor(
                                                &mut app,
                                                &session,
                                                &session_handle,
                                                &project_trust,
                                                &effect_sender,
                                                &mut clipboard,
                                                EffectMode::FollowUp,
                                            );
                                        }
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
                                            execute_app_action(
                                                keybindings::AppAction::Dequeue,
                                                &mut app,
                                                &session,
                                                &session_handle,
                                                &project_trust,
                                                &effect_sender,
                                                &mut clipboard,
                                            );
                                        }
                                        A::Tree | A::Fork | A::Resume | A::ModelSelect => {
                                            let mapped = match action {
                                                A::Tree => keybindings::AppAction::SessionTree,
                                                A::Fork => keybindings::AppAction::SessionFork,
                                                A::Resume => keybindings::AppAction::SessionResume,
                                                _ => keybindings::AppAction::ModelSelect,
                                            };
                                            execute_app_action(
                                                mapped,
                                                &mut app,
                                                &session,
                                                &session_handle,
                                                &project_trust,
                                                &effect_sender,
                                                &mut clipboard,
                                            );
                                        }
                                        A::NewSession => {
                                            execute_app_action(
                                                keybindings::AppAction::SessionNew,
                                                &mut app,
                                                &session,
                                                &session_handle,
                                                &project_trust,
                                                &effect_sender,
                                                &mut clipboard,
                                            );
                                        }
                                        A::ModelCycleForward
                                        | A::ModelCycleBackward
                                        | A::ThinkingCycle
                                        | A::ThinkingToggle
                                        | A::ThinkingSave
                                        | A::ToolsExpand => {
                                            let mapped = match action {
                                                A::ModelCycleForward => {
                                                    keybindings::AppAction::ModelCycleForward
                                                }
                                                A::ModelCycleBackward => {
                                                    keybindings::AppAction::ModelCycleBackward
                                                }
                                                A::ThinkingCycle => {
                                                    keybindings::AppAction::ThinkingCycle
                                                }
                                                A::ThinkingToggle => {
                                                    keybindings::AppAction::ThinkingToggle
                                                }
                                                A::ThinkingSave => {
                                                    keybindings::AppAction::ThinkingSave
                                                }
                                                _ => keybindings::AppAction::ToolsExpand,
                                            };
                                            execute_app_action(
                                                mapped,
                                                &mut app,
                                                &session,
                                                &session_handle,
                                                &project_trust,
                                                &effect_sender,
                                                &mut clipboard,
                                            );
                                        }
                                    }
                                }
                                pi_plugin::UiProductCommand::EditorText { text, append } => {
                                    if !append {
                                        app.input = ComposerInput::default();
                                    }
                                    app.input.insert_str(text);
                                }
                                pi_plugin::UiProductCommand::ToolsExpanded { expanded } => {
                                    set_tools_expanded(&mut app, expanded);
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
                                    app.set_theme_by_name(
                                        &name,
                                        detected_palette.terminal_appearance,
                                    );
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
                            },
                        }
                    }
                    if app.quit || drained >= 64 {
                        break;
                    }
                    next_request = surface_requests.try_recv();
                }
                if forward_continue {
                    continue;
                }
                mark_redraw = any_visual_dirty;
                sync_snapshot = any_snapshot_dirty;
                transcript_dirty = any_transcript_dirty;
                if !mark_redraw
                    && !sync_snapshot
                    && !app.quit
                    && app.fullscreen == terminal.fullscreen
                    && app.pending_host_op.is_none()
                    && app.pending_auth.is_none()
                    && app.pending_edit_preview_jobs.is_empty()
                {
                    if app.extension_surface.take_mouse_selection_reset() {
                        app.screen_selection = None;
                        redraw_pending = true;
                    }
                    continue;
                }
            }
            Some(request) = trust_requests.recv() => {
                app.update(AppMessage::TrustRequested(request));
            }
            Some(login_event) = login_receiver.recv() => {
                let finished = app
                    .login_dialog
                    .as_mut()
                    .and_then(|dialog| dialog.apply_event(login_event));
                if let Some(result) = finished {
                    app.login_dialog = None;
                    if app.active_bottom_view() == Some(bottom_pane::BottomPaneView::LoginDialog) {
                        app.pop_bottom_view();
                    }
                    match result {
                        Ok(status) => match session_handle.reload().await {
                            Ok(()) => {
                                let status = match app.refresh_auth_choices(&agent_dir) {
                                    Ok(()) => status,
                                    Err(error) => format!(
                                        "Credential changed, but catalog refresh failed: {error}"
                                    ),
                                };
                                generation_status_override = Some(status.clone());
                                app.status = status;
                            }
                            Err(error) => {
                                app.status = format!(
                                    "Credential changed, but session reload failed: {error}"
                                );
                            }
                        },
                        Err(error) => app.status = format!("Authentication error: {error}"),
                    }
                }
            }
            _ = tokio::time::sleep_until(mouse_deadline.unwrap_or_else(Instant::now).into()), if mouse_deadline.is_some() => {
                app.extension_surface.expire_mouse();
            }
            _ = tokio::time::sleep_until(ui_timer_deadline.unwrap_or_else(Instant::now).into()), if ui_timer_deadline.is_some() => {
                if !app.expire_ui_timers(Instant::now()) {
                    continue;
                }
            }
            _ = auto_scroll_tick.tick(), if app.selection_auto_scroll.is_some() => {
                if !step_selection_auto_scroll(&mut app, &surface) {
                    continue;
                }
                sync_snapshot = false;
            }
            _ = animation_tick.tick(), if app.has_active_animation() => {
                app.update(AppMessage::AnimationTick);
                sync_snapshot = false;
            }
            _ = theme_watch_tick.tick(), if app.theme_file_stamp.is_some() => {
                if !app.poll_theme_file_reload() {
                    continue;
                }
                sync_snapshot = false;
            }
        }
        sync_post_event_state(
            &mut app,
            terminal,
            &mut events,
            &session,
            &session_handle,
            &mut clipboard,
            surface_requests.external_editor.as_deref(),
            &surface_requests.snapshot,
            &agent_dir,
            &login_sender,
            &mut generation_status_override,
            &preview_sender,
            &mut cached_terminal_size,
            sync_snapshot,
            transcript_dirty,
        )
        .await?;
        if mark_redraw {
            redraw_pending = true;
        }
    }
    session.abort();
    session.abort_shell();
    let exit_output = if terminal.fullscreen
        && app.ui_settings.fullscreen_exit_output
            == pi_settings::FullscreenExitOutputSetting::Transcript
    {
        let width = terminal
            .terminal_mut()
            .size()
            .map(|size| size.width)
            .unwrap_or(80);
        let serialized = view::serialize_transcript_for_exit(&app, width, palette);
        (!serialized.trim().is_empty()).then_some(serialized)
    } else {
        None
    };
    Ok(exit_output)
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

#[derive(Default)]
struct InputBatchOutcome {
    redraw: bool,
    sync_snapshot: bool,
    transcript_dirty: bool,
    update_pointer: bool,
    force_clear: bool,
}

type PasteResultPayload = (u64, String, Result<Option<String>, String>);

struct InputLoopCtx<'a> {
    app: &'a mut App,
    terminal: &'a mut TerminalSession,
    events: &'a mut EventStream,
    session: &'a Arc<pi_session::AgentSession>,
    session_handle: &'a PiSession,
    project_trust: &'a ProjectTrustService,
    effect_sender: &'a tokio::sync::mpsc::UnboundedSender<slash_commands::EffectDone>,
    paste_sender: &'a tokio::sync::mpsc::UnboundedSender<PasteResultPayload>,
    paste_pending: &'a mut bool,
    clipboard: &'a mut SystemClipboard,
    surface: &'a ScreenTextSurface,
    transcript_viewport_height: u16,
    surface_requests: &'a extensions::SurfaceReceiver,
    palette: &'a mut UiPalette,
    detected_palette: &'a mut UiPalette,
    live_palette_slots: &'a mut [Option<RgbColor>; 16],
    cached_terminal_size: &'a mut Option<ratatui::layout::Size>,
}

fn drain_tui_effects_and_commands(
    app: &mut App,
    session: &Arc<pi_session::AgentSession>,
    session_handle: &PiSession,
    project_trust: &ProjectTrustService,
    effect_sender: &tokio::sync::mpsc::UnboundedSender<slash_commands::EffectDone>,
    clipboard: &mut impl ClipboardWriter,
) -> bool {
    let mut ran = false;
    let mut needs_reload = false;
    for _ in 0..8 {
        let queued = std::mem::take(&mut app.pending_tui_effects);
        let commands = std::mem::take(&mut app.pending_tui_commands);
        if queued.is_empty() && commands.is_empty() {
            break;
        }
        ran = true;
        for effect in queued {
            if ratatui_host::execute_tui_effect(effect, app, Some(clipboard), Some(session)) {
                needs_reload = true;
            }
        }
        for cmd in commands {
            controller::run_tui_command(
                cmd,
                app,
                session,
                session_handle,
                project_trust,
                effect_sender,
                clipboard,
            );
        }
    }
    if needs_reload {
        ratatui_host::spawn_tui_reload(app, session, session_handle, effect_sender);
    }
    ran
}

fn dispatch_native_mouse(
    mouse: crossterm::event::MouseEvent,
    ctx: &mut InputLoopCtx<'_>,
    outcome: &mut InputBatchOutcome,
) {
    use crossterm::event::MouseEventKind;

    let dirty = handle_mouse_event(mouse, ctx.app, ctx.surface, ctx.clipboard);
    let had_effects = drain_tui_effects_and_commands(
        ctx.app,
        ctx.session,
        ctx.session_handle,
        ctx.project_trust,
        ctx.effect_sender,
        ctx.clipboard,
    );
    outcome.redraw |= dirty || had_effects;
    outcome.update_pointer = true;
    if had_effects || matches!(mouse.kind, MouseEventKind::Down(_) | MouseEventKind::Up(_)) {
        outcome.sync_snapshot = true;
        outcome.transcript_dirty = true;
    }
}

#[inline]
fn coalesceable_composer_char(key: KeyEvent, app: &App) -> Option<char> {
    let KeyCode::Char(ch) = key.code else {
        return None;
    };
    if ch.is_control()
        || !(key.modifiers - KeyModifiers::SHIFT).is_empty()
        || !can_paste_to_composer(app)
        || app.search.active
        || app.keybindings.has_unmodified_char_binding()
    {
        return None;
    }
    Some(ch)
}

fn flush_pending_chars(
    pending_chars: &mut String,
    ctx: &mut InputLoopCtx<'_>,
    outcome: &mut InputBatchOutcome,
) {
    if pending_chars.is_empty() {
        return;
    }
    ctx.app.screen_selection = None;
    ctx.app.dismissed_completion = None;
    ctx.app.input.insert_str(pending_chars.as_str());
    ctx.app.input_history.reset_navigation();
    ctx.app.command_palette.get_mut().reset();
    controller::ensure_resume_choices_if_needed(ctx.app);
    pending_chars.clear();
    outcome.redraw = true;
    outcome.sync_snapshot = true;
    outcome.update_pointer = true;
}

fn process_terminal_input_batch(
    ctx: &mut InputLoopCtx<'_>,
    mut initial: Option<(Option<std::io::Result<input::InputPacket>>, bool)>,
) -> Result<InputBatchOutcome, String> {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut outcome = InputBatchOutcome::default();
    let mut cached_snapshot: Option<pi_plugin::UiSurfaceSnapshot> = None;
    let mut pending_mouse: Option<crossterm::event::MouseEvent> = None;
    let mut pending_chars = String::new();
    let mut peeked: Option<(Option<std::io::Result<input::InputPacket>>, bool)> = None;
    let mut step = 0usize;

    loop {
        if peeked.is_none() && step >= MAX_DRAINED_INPUT_PACKETS {
            break;
        }
        let current_step = step;
        step += 1;
        let (terminal_packet, forwarded) = if let Some(saved) = peeked.take() {
            saved
        } else if current_step == 0 {
            if let Some(first) = initial.take() {
                first
            } else if ctx.app.quit
                || ctx.app.fullscreen != ctx.terminal.fullscreen
                || ctx.app.pending_host_op.is_some()
                || ctx.app.pending_auth.is_some()
                || !ctx.app.extension_surface.can_accept_input()
            {
                break;
            } else if let Some((event, forwarded)) = ctx.app.extension_surface.pop_input() {
                (
                    Some(Ok(input::InputPacket {
                        event: Some(event),
                        data: None,
                    })),
                    forwarded,
                )
            } else {
                match ctx.events.try_next() {
                    Ok(Some(packet)) => (Some(Ok(packet)), false),
                    Ok(None) => break,
                    Err(error) => (Some(Err(error)), false),
                }
            }
        } else if ctx.app.quit
            || ctx.app.fullscreen != ctx.terminal.fullscreen
            || ctx.app.pending_host_op.is_some()
            || ctx.app.pending_auth.is_some()
            || !ctx.app.extension_surface.can_accept_input()
        {
            break;
        } else if let Some((event, forwarded)) = ctx.app.extension_surface.pop_input() {
            (
                Some(Ok(input::InputPacket {
                    event: Some(event),
                    data: None,
                })),
                forwarded,
            )
        } else {
            match ctx.events.try_next() {
                Ok(Some(packet)) => (Some(Ok(packet)), false),
                Ok(None) => break,
                Err(error) => (Some(Err(error)), false),
            }
        };

        let terminal_event = match terminal_packet {
            Some(Ok(mut packet)) => {
                // Pre-coalesce consecutive terminal MouseMoved packets BEFORE extension surface
                // interception so moving the pointer across Starline's editor/footer/bubble only
                // dispatches the latest position in a burst.
                if !forwarded
                    && packet.data.is_none()
                    && matches!(
                        packet.event,
                        Some(Event::Mouse(mouse)) if mouse.kind == MouseEventKind::Moved
                    )
                {
                    for _ in 0..MAX_DRAINED_INPUT_PACKETS {
                        match ctx.events.try_next() {
                            Ok(Some(next))
                                if next.data.is_none()
                                    && matches!(
                                        next.event,
                                        Some(Event::Mouse(mouse))
                                            if mouse.kind == MouseEventKind::Moved
                                    ) =>
                            {
                                packet = next;
                            }
                            Ok(Some(next)) => {
                                peeked = Some((Some(Ok(next)), false));
                                break;
                            }
                            Ok(None) => break,
                            Err(error) => {
                                peeked = Some((Some(Err(error)), false));
                                break;
                            }
                        }
                    }
                }
                if let Some(raw) = packet.data.as_deref() {
                    if let Some(next_appearance) = terminal::parse_color_scheme_report(raw) {
                        ctx.detected_palette.terminal_appearance = next_appearance;
                        if ctx.app.theme_override.is_none() {
                            *ctx.palette = *ctx.detected_palette;
                        }
                        ctx.app.on_terminal_colors_changed(
                            ctx.detected_palette.terminal_colors,
                            next_appearance,
                        );
                        outcome.redraw = true;
                        continue;
                    }
                    if let Some((target, rgb)) = terminal::parse_osc_color_response(raw) {
                        if let Some(rgb) = rgb {
                            let mut colors = ctx.detected_palette.terminal_colors;
                            match target {
                                terminal::OscColorTarget::Foreground => {
                                    colors.foreground = Some(rgb);
                                }
                                terminal::OscColorTarget::Background => {
                                    colors.background = Some(rgb);
                                }
                                terminal::OscColorTarget::Palette(idx) if usize::from(idx) < 16 => {
                                    ctx.live_palette_slots[usize::from(idx)] = Some(rgb);
                                    if ctx.live_palette_slots.iter().all(Option::is_some) {
                                        let mut full = [RgbColor::new(0, 0, 0); 16];
                                        for (i, slot) in ctx.live_palette_slots.iter().enumerate() {
                                            full[i] = slot.unwrap();
                                        }
                                        colors.palette = Some(full);
                                    }
                                }
                                _ => {}
                            }
                            *ctx.detected_palette = UiPalette::from_terminal_colors(colors);
                            if ctx.app.theme_override.is_none() {
                                *ctx.palette = *ctx.detected_palette;
                            }
                            ctx.app.on_terminal_colors_changed(
                                colors,
                                ctx.detected_palette.terminal_appearance,
                            );
                            outcome.redraw = true;
                        }
                        continue;
                    }
                }
                let mouse_skipped_by_extension = matches!(
                    packet.event,
                    Some(Event::Mouse(mouse))
                        if !ctx.app.extension_surface.wants_mouse_event(mouse)
                );
                if !forwarded
                    && !mouse_skipped_by_extension
                    && ctx.app.trust_prompt.is_none()
                    && ctx.app.active_bottom_view().is_none()
                    && ctx.app.extension_surface.has_active_input_targets()
                {
                    flush_pending_chars(&mut pending_chars, ctx, &mut outcome);
                    if let Some(mouse) = pending_mouse.take() {
                        dispatch_native_mouse(mouse, ctx, &mut outcome);
                    }
                    let snapshot = cached_snapshot.get_or_insert_with(|| {
                        ctx.surface_requests
                            .snapshot
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone()
                    });
                    let disposition = ctx.app.extension_surface.input_packet(
                        packet.event.clone(),
                        packet.data.as_deref(),
                        snapshot,
                    );
                    if disposition.consumed() {
                        if disposition.needs_redraw() {
                            outcome.redraw = true;
                            outcome.sync_snapshot = true;
                            outcome.transcript_dirty = true;
                            break;
                        }
                        // Async extension dispatch (`Dispatched` / `Deferred`): pixels have not
                        // changed yet. Avoid wasting a redraw (which would steal the 16ms frame
                        // budget before JS replies) and continue draining/coalescing queued input.
                        continue;
                    }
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
            Some(Ok(Event::Mouse(mouse))) if ctx.terminal.fullscreen => {
                flush_pending_chars(&mut pending_chars, ctx, &mut outcome);
                let coalesceable_move = matches!(mouse.kind, MouseEventKind::Moved);
                let coalesceable_scrollbar_drag =
                    matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left))
                        && ctx.app.scrollbar_interaction.drag_grab_offset.is_some();
                if coalesceable_move || coalesceable_scrollbar_drag {
                    if let Some(prev) = pending_mouse
                        && prev.kind != mouse.kind
                    {
                        dispatch_native_mouse(prev, ctx, &mut outcome);
                    }
                    pending_mouse = Some(mouse);
                    continue;
                }
                if let Some(prev) = pending_mouse.take() {
                    dispatch_native_mouse(prev, ctx, &mut outcome);
                }
                dispatch_native_mouse(mouse, ctx, &mut outcome);
            }
            Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                if let Some(prev) = pending_mouse.take() {
                    dispatch_native_mouse(prev, ctx, &mut outcome);
                }
                if let Some(ch) = coalesceable_composer_char(key, ctx.app) {
                    pending_chars.push(ch);
                    continue;
                }
                flush_pending_chars(&mut pending_chars, ctx, &mut outcome);
                let copied_selection = ctx.terminal.fullscreen
                    && handle_copy_shortcut(key, ctx.app, ctx.surface, ctx.clipboard);
                let paste_shortcut = ctx
                    .app
                    .keybindings
                    .matches(key, keybindings::AppAction::PasteImage);
                if !copied_selection && paste_shortcut && can_paste_to_composer(ctx.app) {
                    if !*ctx.paste_pending {
                        *ctx.paste_pending = true;
                        let sender = ctx.paste_sender.clone();
                        let epoch = ctx.app.epoch;
                        let draft = ctx.app.input.text();
                        tokio::spawn(async move {
                            let result = clipboard::read_clipboard_paste().await;
                            let _ = sender.send((epoch, draft, result));
                        });
                    }
                } else if !copied_selection {
                    let is_pure_composer_edit = can_paste_to_composer(ctx.app)
                        && !ctx.app.search.active
                        && matches!(
                            key.code,
                            KeyCode::Backspace
                                | KeyCode::Delete
                                | KeyCode::Left
                                | KeyCode::Right
                                | KeyCode::Home
                                | KeyCode::End
                        )
                        && (key.modifiers - KeyModifiers::SHIFT - KeyModifiers::ALT).is_empty();
                    ctx.app.screen_selection = None;
                    let mut ui = KeyUi {
                        clipboard: ctx.clipboard,
                        transcript_viewport_height: ctx.transcript_viewport_height,
                    };
                    handle_key(
                        key,
                        ctx.app,
                        ctx.session,
                        ctx.session_handle,
                        ctx.project_trust,
                        ctx.effect_sender,
                        &mut ui,
                    );
                    let _ = drain_tui_effects_and_commands(
                        ctx.app,
                        ctx.session,
                        ctx.session_handle,
                        ctx.project_trust,
                        ctx.effect_sender,
                        ctx.clipboard,
                    );
                    if !is_pure_composer_edit {
                        outcome.transcript_dirty = true;
                    }
                    outcome.update_pointer = true;
                }
                outcome.redraw = true;
                outcome.sync_snapshot = true;
            }
            Some(Ok(Event::Paste(text))) if ctx.app.trust_prompt.is_none() => {
                flush_pending_chars(&mut pending_chars, ctx, &mut outcome);
                if let Some(prev) = pending_mouse.take() {
                    dispatch_native_mouse(prev, ctx, &mut outcome);
                }
                if ctx.app.active_bottom_view() == Some(bottom_pane::BottomPaneView::LoginDialog)
                    && let Some(dialog) = ctx.app.login_dialog.as_mut()
                {
                    dialog.paste(&text);
                } else {
                    paste_into_composer(ctx.app, &text);
                }
                outcome.redraw = true;
                outcome.sync_snapshot = true;
            }
            Some(Ok(Event::Resize(width, height))) => {
                flush_pending_chars(&mut pending_chars, ctx, &mut outcome);
                if let Some(prev) = pending_mouse.take() {
                    dispatch_native_mouse(prev, ctx, &mut outcome);
                }
                *ctx.cached_terminal_size = Some(ratatui::layout::Size::new(width, height));
                ctx.app.screen_selection = None;
                outcome.redraw = true;
                outcome.sync_snapshot = true;
                outcome.transcript_dirty = true;
                outcome.force_clear = true;
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(error.to_string()),
            None => {
                ctx.app.quit = true;
                break;
            }
        }
    }

    flush_pending_chars(&mut pending_chars, ctx, &mut outcome);
    if let Some(prev) = pending_mouse.take() {
        dispatch_native_mouse(prev, ctx, &mut outcome);
    }

    if outcome.update_pointer {
        let _ = ctx
            .terminal
            .set_pointer_shape(controller::effective_pointer_shape(ctx.app));
    }

    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
async fn sync_post_event_state(
    app: &mut App,
    terminal: &mut TerminalSession,
    events: &mut EventStream,
    session: &Arc<pi_session::AgentSession>,
    session_handle: &PiSession,
    clipboard: &mut SystemClipboard,
    external_editor: Option<&str>,
    surface_snapshot: &std::sync::RwLock<pi_plugin::UiSurfaceSnapshot>,
    agent_dir: &Path,
    login_sender: &tokio::sync::mpsc::UnboundedSender<login_dialog::LoginUiEvent>,
    generation_status_override: &mut Option<String>,
    preview_sender: &tokio::sync::mpsc::UnboundedSender<EditPreviewDone>,
    cached_terminal_size: &mut Option<ratatui::layout::Size>,
    sync_snapshot: bool,
    transcript_dirty: bool,
) -> Result<(), String> {
    if app.fullscreen != terminal.fullscreen {
        terminal
            .set_fullscreen(app.fullscreen)
            .map_err(|error| error.to_string())?;
        app.screen_selection = None;
        *cached_terminal_size = None;
    }
    if app.extension_surface.take_mouse_selection_reset() {
        app.screen_selection = None;
    }
    if app.trust_prompt.is_some() || app.active_bottom_view().is_some() {
        app.extension_surface.cancel_mouse();
        let _ = terminal.set_pointer_shape(terminal::PointerShape::Default);
    }
    if let Some(host_op) = app.pending_host_op.take() {
        events.pause();
        let cwd = session_cwd(session);
        let result =
            extensions::host::execute(host_op, terminal, clipboard, &cwd, external_editor).await;
        *events = EventStream::new();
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
        match request.operation {
            AuthOperation::Logout => match auth::run_logout(agent_dir, &request.provider) {
                Ok(status) => match session_handle.reload().await {
                    Ok(()) => {
                        let status = match app.refresh_auth_choices(agent_dir) {
                            Ok(()) => status,
                            Err(error) => {
                                format!("Credential changed, but catalog refresh failed: {error}")
                            }
                        };
                        *generation_status_override = Some(status.clone());
                        app.status = status;
                    }
                    Err(error) => {
                        app.status =
                            format!("Credential changed, but session reload failed: {error}");
                    }
                },
                Err(error) => app.status = format!("Authentication error: {error}"),
            },
            AuthOperation::Login => {
                if let Some(mut existing) = app.login_dialog.take() {
                    existing.cancel();
                }
                let provider = request.provider.clone();
                let dir = agent_dir.to_path_buf();
                let tx = login_sender.clone();
                let handle = tokio::spawn(async move {
                    let prompter = login_dialog::TuiAuthPrompter::new(tx.clone());
                    let result = auth::run_login_with_prompter(&dir, &provider, &prompter).await;
                    let _ = tx.send(login_dialog::LoginUiEvent::Finished(result));
                });
                app.login_dialog = Some(login_dialog::LoginDialogState::new(
                    request.provider,
                    Some(handle),
                ));
                app.push_bottom_view(bottom_pane::BottomPaneView::LoginDialog);
                app.status = "Authenticating…".to_string();
            }
        }
    }
    if sync_snapshot {
        let size = match *cached_terminal_size {
            Some(size) => size,
            None => {
                let queried = terminal.terminal_mut().size().map_err(|e| e.to_string())?;
                *cached_terminal_size = Some(queried);
                queried
            }
        };
        let editor_text = app.input.text_arc();
        let is_running = app.is_running || app.awaiting_assistant;
        let renders_transcript = app.extension_surface.renders_transcript();
        let areas = view::extension_surface_areas(Rect::new(0, 0, size.width, size.height), app);
        let regions = app.extension_surface.region_snapshots();
        let presentation_preferences = app.ui_settings.presentation_preferences();

        let mut shared = surface_snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let need_transcript_rebuild = renders_transcript
            && (transcript_dirty
                || shared.transcript_width != size.width
                || (shared.transcript.is_empty() && !app.transcript.is_empty()));
        let mut changed = false;
        if shared.columns != size.width {
            shared.columns = size.width;
            changed = true;
        }
        if shared.rows != size.height {
            shared.rows = size.height;
            changed = true;
        }
        if shared.editor_text.as_str() != editor_text.as_ref() {
            shared.editor_text.clear();
            shared.editor_text.push_str(&editor_text);
            changed = true;
        }
        if shared.tools_expanded != app.tools_expanded {
            shared.tools_expanded = app.tools_expanded;
            changed = true;
        }
        if shared.is_running != is_running {
            shared.is_running = is_running;
            changed = true;
        }
        if shared.transcript_width != size.width {
            shared.transcript_width = size.width;
            changed = true;
        }
        if !renders_transcript {
            if !shared.transcript.is_empty() {
                shared.transcript.clear();
                changed = true;
            }
        } else if need_transcript_rebuild {
            let next_transcript = extensions::transcript_snapshot(app);
            if shared.transcript != next_transcript {
                shared.transcript = next_transcript;
                changed = true;
            }
        }
        if shared.areas != areas {
            shared.areas = areas;
            changed = true;
        }
        if shared.regions != regions {
            shared.regions = regions;
            changed = true;
        }
        if shared.presentation_preferences != presentation_preferences {
            shared.presentation_preferences = presentation_preferences;
            changed = true;
        }
        if changed && app.extension_surface.has_active_input_targets() {
            app.extension_surface.refresh(&shared);
        }
    }
    spawn_pending_edit_previews(app, preview_sender);
    Ok(())
}

#[cfg(test)]
#[test]
fn tui_run_future_is_send() {
    fn assert_send<F: std::future::Future + Send>(_f: F) {}
    #[allow(dead_code)]
    fn check(
        session_handle: PiSession,
        fullscreen: bool,
        initial_prompt: Option<SessionInput>,
        project_trust: ProjectTrustService,
        interactive_requests: InteractiveRequestReceivers,
        agent_dir: PathBuf,
    ) {
        assert_send(run(
            session_handle,
            fullscreen,
            initial_prompt,
            project_trust,
            interactive_requests,
            agent_dir,
        ));
    }
}
