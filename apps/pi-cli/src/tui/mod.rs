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
use input::InputStream as EventStream;
use message::AppMessage;
use slash_commands::{EffectMode, spawn_effect};
use state::{
    App, AuthOperation, InputHistory, RegisteredPluginInventory, SessionRebindScope,
    app_for_session,
};
use terminal::{RgbColor, TerminalSession, TuiTerminal, UiPalette, background_from_colorfgbg};
pub(crate) use terminal::{
    TerminalAppearance, install_terminal_panic_hook_once, mark_raw_terminal_active,
    select_project_trust, take_active_terminal_fullscreen,
};
use text_selection::ScreenTextSurface;
use transcript::{EditPreviewDone, TranscriptItem, compute_tool_edit_preview};
pub(crate) use transcript::{ShellState, ToolState};
use view::{UiAreas, draw_with_areas_and_cursor_mode};

const ACTIVITY_ANIMATION_INTERVAL: Duration = Duration::from_millis(80);
const MIN_FRAME_INTERVAL: Duration = Duration::from_nanos(8_333_334);
const ACTIVITY_FRAME_COUNT: usize = 10;
const PAGE_SCROLL_OVERLAP: usize = 4;
#[cfg(test)]
const COMPOSER_TEXT_OFFSET: u16 = 0;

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
) -> Result<(ScreenTextSurface, u16), String> {
    let show_hardware_cursor = app
        .ui_settings
        .show_hardware_cursor
        .unwrap_or_else(terminal::hardware_cursor_enabled);
    let _ = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::BeginSynchronizedUpdate
    );
    app.extension_surface.begin_frame();
    let mut areas = UiAreas::default();
    let draw_result = terminal
        .draw(|frame| {
            areas = draw_with_areas_and_cursor_mode(frame, app, palette, show_hardware_cursor);
        })
        .map_err(|error| error.to_string());
    let finish_result = match draw_result {
        Ok(completed) => {
            let result = (
                ScreenTextSurface::capture(completed.buffer),
                areas.transcript.height,
            );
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
        let ui_timer_deadline = app.ui_timer_deadline();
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
                        if let Some(raw) = packet.data.as_deref() {
                            if let Some(next_appearance) = terminal::parse_color_scheme_report(raw) {
                                detected_palette.terminal_appearance = next_appearance;
                                if app.theme_override.is_none() {
                                    palette = detected_palette;
                                }
                                app.on_terminal_colors_changed(
                                    detected_palette.terminal_colors,
                                    next_appearance,
                                );
                                redraw_pending = true;
                                continue;
                            }
                            if let Some((target, rgb)) = terminal::parse_osc_color_response(raw) {
                                if let Some(rgb) = rgb {
                                    let mut colors = detected_palette.terminal_colors;
                                    match target {
                                        terminal::OscColorTarget::Foreground => {
                                            colors.foreground = Some(rgb);
                                        }
                                        terminal::OscColorTarget::Background => {
                                            colors.background = Some(rgb);
                                        }
                                        terminal::OscColorTarget::Palette(idx)
                                            if usize::from(idx) < 16 =>
                                        {
                                            live_palette_slots[usize::from(idx)] = Some(rgb);
                                            if live_palette_slots.iter().all(Option::is_some) {
                                                let mut full = [RgbColor::new(0, 0, 0); 16];
                                                for (i, slot) in
                                                    live_palette_slots.iter().enumerate()
                                                {
                                                    full[i] = slot.unwrap();
                                                }
                                                colors.palette = Some(full);
                                            }
                                        }
                                        _ => {}
                                    }
                                    detected_palette = UiPalette::from_terminal_colors(colors);
                                    if app.theme_override.is_none() {
                                        palette = detected_palette;
                                    }
                                    app.on_terminal_colors_changed(
                                        colors,
                                        detected_palette.terminal_appearance,
                                    );
                                    redraw_pending = true;
                                }
                                continue;
                            }
                        }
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
                        if app.active_bottom_view() == Some(bottom_pane::BottomPaneView::LoginDialog)
                            && let Some(dialog) = app.login_dialog.as_mut()
                        {
                            dialog.paste(&text);
                        } else {
                            paste_into_composer(&mut app, &text);
                        }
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
                if let Some(effect) = app.extension_surface.handle_request(request, &snapshot) {
                    match effect {
                        Effect::ClearOwner { owner } => terminal.clear_owner(&owner)?,
                        Effect::HostOperation { owner, id, operation } => {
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
                                        app.extension_surface.forward(Event::Key(KeyEvent::new(
                                            KeyCode::Char('c'),
                                            KeyModifiers::CONTROL,
                                        )));
                                        continue;
                                    }
                                    A::Interrupt => {
                                        app.extension_surface.forward(Event::Key(KeyEvent::new(
                                            KeyCode::Esc,
                                            KeyModifiers::NONE,
                                        )));
                                        continue;
                                    }
                                    A::Exit => {
                                        app.extension_surface.forward(Event::Key(KeyEvent::new(
                                            KeyCode::Char('d'),
                                            KeyModifiers::CONTROL,
                                        )));
                                        continue;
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
                                            A::ThinkingSave => keybindings::AppAction::ThinkingSave,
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
            }
            _ = animation_tick.tick(), if app.has_active_animation() => {
                app.update(AppMessage::AnimationTick);
            }
            _ = theme_watch_tick.tick(), if app.theme_file_stamp.is_some() => {
                if !app.poll_theme_file_reload() {
                    continue;
                }
            }
        }
        if app.fullscreen != terminal.fullscreen {
            terminal
                .set_fullscreen(app.fullscreen)
                .map_err(|error| error.to_string())?;
            app.screen_selection = None;
        }
        if app.extension_surface.take_mouse_selection_reset() {
            app.screen_selection = None;
        }
        if app.trust_prompt.is_some() || app.active_bottom_view().is_some() {
            app.extension_surface.cancel_mouse();
        }
        if let Some(host_op) = app.pending_host_op.take() {
            drop(events);
            let cwd = session_cwd(&session);
            let result = extensions::host::execute(
                host_op,
                terminal,
                &mut clipboard,
                &cwd,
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
            match request.operation {
                AuthOperation::Logout => match auth::run_logout(&agent_dir, &request.provider) {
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
                    let dir = agent_dir.clone();
                    let tx = login_sender.clone();
                    let handle = tokio::spawn(async move {
                        let prompter = login_dialog::TuiAuthPrompter::new(tx.clone());
                        let result =
                            auth::run_login_with_prompter(&dir, &provider, &prompter).await;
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
            presentation_preferences: app.ui_settings.presentation_preferences(),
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
