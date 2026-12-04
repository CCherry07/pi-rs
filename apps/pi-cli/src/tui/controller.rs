//! Terminal input routing, keybinding actions, mouse selection, and composer submission.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use pi_coding::ProjectTrustService;
use pi_core::ModelSpec;
use pi_session::{AgentSession, PiSession};
use ratatui::layout::Position;

use super::PAGE_SCROLL_OVERLAP;
use super::bottom_pane::activate_bottom_view_for_command;
pub(in crate::tui) use super::bottom_pane::handle_bottom_pane_view_key;
use super::clipboard::ClipboardWriter;
use super::layout_cache::cached_transcript_layout;
use super::slash_commands::{
    EffectDone, EffectMode, command_argument, complete_selected_command,
    complete_selected_command_for_enter, completion_panel_visible, incomplete_command_status,
    move_command_selection, spawn_effect, suggestions_for_app,
};
use super::state::{App, AuthOperation, AuthRequest, CtrlCAction, TrustPromptState};
use super::terminal::ScrollDirection;
use super::text_selection::{ScreenSelection, ScreenTextSurface};
use super::transcript::TranscriptItem;
use super::view::horizontal_gutter;
use super::{keybindings, theme};

pub(super) fn can_paste_to_composer(app: &App) -> bool {
    app.trust_prompt.is_none() && app.active_bottom_view().is_none() && app.pending_auth.is_none()
}

pub(super) fn paste_into_composer(app: &mut App, text: &str) {
    app.screen_selection = None;
    app.input.insert_str(text);
    app.input_history.reset_navigation();
    app.command_palette.get_mut().reset();
    ensure_resume_choices_if_needed(app);
}

fn ensure_resume_choices_if_needed(app: &mut App) {
    if app.input.text().trim_start().starts_with("/resume ") {
        app.ensure_session_choices();
    }
}

pub(super) struct KeyUi<'a, C> {
    pub(super) clipboard: &'a mut C,
    pub(super) transcript_viewport_height: u16,
}

pub(super) fn handle_key<C: ClipboardWriter>(
    key: KeyEvent,
    app: &mut App,
    session: &Arc<AgentSession>,
    session_handle: &PiSession,
    project_trust: &ProjectTrustService,
    sender: &tokio::sync::mpsc::UnboundedSender<EffectDone>,
    ui: &mut KeyUi<'_, C>,
) {
    if handle_trust_prompt_key(key, app, project_trust) {
        return;
    }
    if handle_bottom_pane_view_key(
        key,
        app,
        session,
        session_handle,
        project_trust,
        sender,
        ui.clipboard,
    ) {
        return;
    }
    if handle_tool_output_key(key, app) {
        return;
    }
    if handle_app_action_key(
        key,
        app,
        session,
        session_handle,
        project_trust,
        sender,
        ui.clipboard,
    ) {
        return;
    }
    if handle_vertical_navigation(key.code, app) {
        return;
    }
    if handle_transcript_navigation(key, app, ui.transcript_viewport_height) {
        return;
    }
    if is_newline_key(key) {
        app.input.insert_newline();
        app.input_history.reset_navigation();
        app.command_palette.get_mut().reset();
        return;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char('c'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
            match ctrl_c_action(app) {
                CtrlCAction::ClearComposer => {
                    app.input.clear();
                    app.dismissed_completion = None;
                    app.input_history.reset_navigation();
                    app.command_palette.get_mut().reset();
                }
                CtrlCAction::Interrupt => {
                    app.awaiting_assistant = false;
                    session.abort();
                    session.abort_shell();
                    app.status = "Interrupt requested".to_string();
                }
                CtrlCAction::Quit => app.quit = true,
            }
        }
        (KeyCode::Char('d'), modifiers)
            if modifiers.contains(KeyModifiers::CONTROL) && app.input.is_empty() =>
        {
            app.quit = true;
        }
        (KeyCode::Tab, _) => {
            complete_selected_command(app);
            ensure_resume_choices_if_needed(app);
        }
        (KeyCode::Enter, modifiers) if modifiers.contains(KeyModifiers::ALT) => {
            submit_editor(
                app,
                session,
                session_handle,
                project_trust,
                sender,
                ui.clipboard,
                EffectMode::FollowUp,
            );
        }
        (KeyCode::Enter, _) => {
            if !completion_panel_visible(app) && app.input.ends_line_with_backslash_before_cursor()
            {
                app.input.delete_char_before_cursor();
                app.input.insert_newline();
                app.input_history.reset_navigation();
                app.command_palette.get_mut().reset();
            } else if !complete_selected_command_for_enter(app) {
                submit_editor(
                    app,
                    session,
                    session_handle,
                    project_trust,
                    sender,
                    ui.clipboard,
                    EffectMode::Submit,
                );
            }
        }
        (KeyCode::Esc, _) if completion_panel_visible(app) => {
            app.dismissed_completion = Some(app.input.text());
            app.command_palette.get_mut().reset();
        }
        (KeyCode::Esc, _) => {
            app.awaiting_assistant = false;
            session.abort();
            session.abort_shell();
            if let Ok(queue) = session.clear_queue() {
                let restored = queue
                    .steering
                    .into_iter()
                    .chain(queue.follow_up)
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !restored.is_empty() {
                    let input = [restored, app.input.take_text()]
                        .into_iter()
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    app.input.set_text(input);
                }
            }
            app.command_palette.get_mut().reset();
            app.status = "Abort requested".to_string();
        }
        _ => {
            app.dismissed_completion = None;
            app.input.handle_key(key);
            app.input_history.reset_navigation();
            app.command_palette.get_mut().reset();
            ensure_resume_choices_if_needed(app);
        }
    }
}

pub(super) fn ctrl_c_action(app: &App) -> CtrlCAction {
    if !app.input.is_empty() {
        CtrlCAction::ClearComposer
    } else if app.is_running || app.bash_line.is_some() || app.compacting {
        CtrlCAction::Interrupt
    } else {
        CtrlCAction::Quit
    }
}

pub(super) fn handle_transcript_navigation(
    key: KeyEvent,
    app: &mut App,
    viewport_height: u16,
) -> bool {
    let page_rows = usize::from(viewport_height)
        .saturating_sub(PAGE_SCROLL_OVERLAP)
        .max(1);
    match key.code {
        KeyCode::PageUp => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(page_rows);
            true
        }
        KeyCode::PageDown => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(page_rows);
            true
        }
        KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.scroll_from_bottom = 0;
            true
        }
        _ => false,
    }
}

pub(super) fn handle_trust_prompt_key(
    key: KeyEvent,
    app: &mut App,
    project_trust: &ProjectTrustService,
) -> bool {
    let Some(prompt) = app.trust_prompt.as_mut() else {
        return false;
    };
    match key.code {
        KeyCode::Up => {
            prompt.selected = prompt
                .selected
                .checked_sub(1)
                .unwrap_or_else(|| prompt.options.len().saturating_sub(1));
        }
        KeyCode::Down => {
            prompt.selected = if prompt.selected + 1 >= prompt.options.len() {
                0
            } else {
                prompt.selected + 1
            };
        }
        KeyCode::Enter => {
            let Some(mut prompt) = app.trust_prompt.take() else {
                return true;
            };
            if let Some(response) = prompt.response.take() {
                let _ = response.send(Some(prompt.selected));
                app.status = "Applying project trust…".to_string();
            } else if let Some(option) = prompt.options.get(prompt.selected) {
                app.status = match project_trust.apply_option(&prompt.cwd, option) {
                    Ok(_) => "Project trust saved · restart to apply".to_string(),
                    Err(error) => format!("Project trust error: {error}"),
                };
            }
        }
        KeyCode::Esc | KeyCode::Char('c')
            if matches!(key.code, KeyCode::Esc)
                || key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            if let Some(mut prompt) = app.trust_prompt.take()
                && let Some(response) = prompt.response.take()
            {
                let _ = response.send(None);
            }
            app.status = "Project trust unchanged".to_string();
        }
        _ => {}
    }
    true
}

pub(super) fn handle_tool_output_key(key: KeyEvent, app: &mut App) -> bool {
    if !app
        .keybindings
        .matches(key, keybindings::AppAction::ToolsExpand)
    {
        return false;
    }
    app.tools_expanded = !app.tools_expanded;
    app.item_expanded_overrides.clear();
    app.overrides_revision = app.overrides_revision.wrapping_add(1);
    app.status = format!(
        "Tool output: {}",
        if app.tools_expanded {
            "expanded"
        } else {
            "collapsed"
        }
    );
    true
}

#[allow(clippy::too_many_arguments)]
fn handle_app_action_key(
    key: KeyEvent,
    app: &mut App,
    session: &Arc<AgentSession>,
    session_handle: &PiSession,
    project_trust: &ProjectTrustService,
    sender: &tokio::sync::mpsc::UnboundedSender<EffectDone>,
    clipboard: &mut impl ClipboardWriter,
) -> bool {
    use keybindings::AppAction as A;
    if app.keybindings.matches(key, A::ThinkingToggle) {
        app.hide_thinking_block = !app.hide_thinking_block;
        app.ui_settings.hide_thinking_block = app.hide_thinking_block;
        app.overrides_revision = app.overrides_revision.wrapping_add(1);
        app.persist_ui_setting(pi_settings::UiSettingUpdate::HideThinkingBlock(
            app.hide_thinking_block,
        ));
        app.status = format!(
            "Thinking blocks: {}",
            if app.hide_thinking_block {
                "hidden"
            } else {
                "visible"
            }
        );
        return true;
    }
    if app.keybindings.matches(key, A::ThinkingCycle) && !completion_panel_visible(app) {
        let choices = app.thinking_choices();
        if choices.len() <= 1 {
            app.status = "Model does not support thinking levels".to_string();
            return true;
        }
        let current = choices
            .iter()
            .position(|c| c.level.as_str() == app.thinking)
            .unwrap_or(0);
        let next = choices[(current + 1) % choices.len()].level;
        if let Err(err) = session.set_thinking_level(next) {
            app.status = format!("Error: {err}");
        } else {
            app.thinking = next.as_str().to_string();
            app.status = format!("Thinking: {}", next.as_str());
        }
        return true;
    }
    if app.keybindings.matches(key, A::ThinkingSave) {
        if let Ok(level) = serde_json::from_value::<pi_settings::ThinkingLevelSetting>(
            serde_json::Value::String(app.thinking.clone()),
        ) {
            let model_key = format!("{}/{}", app.provider, app.model);
            app.persist_ui_setting(pi_settings::UiSettingUpdate::ModelThinkingLevel {
                model_key: model_key.clone(),
                level: Some(level),
            });
            app.status = format!("Saved thinking level '{}' for {model_key}", app.thinking);
        }
        return true;
    }
    if app.keybindings.matches(key, A::ModelCycleForward) {
        cycle_scoped_model(app, session, 1);
        return true;
    }
    if app.keybindings.matches(key, A::ModelCycleBackward) {
        cycle_scoped_model(app, session, -1);
        return true;
    }
    if app.keybindings.matches(key, A::ModelSelect) {
        let draft = app.input.text();
        activate_bottom_view_for_command(app, "/model");
        app.input.set_text(draft);
        return true;
    }
    if app.keybindings.matches(key, A::ExternalEditor) {
        app.pending_host_op = Some(pi_plugin::UiHostOperation::ExternalEditor {
            text: app.input.text(),
            command: None,
        });
        return true;
    }
    if app.keybindings.matches(key, A::Suspend) {
        app.pending_host_op = Some(pi_plugin::UiHostOperation::Suspend);
        return true;
    }
    if app.keybindings.matches(key, A::CopyMessage) {
        handle_copy_command(app, clipboard);
        return true;
    }
    if app.keybindings.matches(key, A::Dequeue) {
        if let Ok(queue) = session.clear_queue() {
            let restored = queue
                .steering
                .into_iter()
                .chain(queue.follow_up)
                .collect::<Vec<_>>()
                .join("\n\n");
            if !restored.is_empty() {
                let combined = [restored, app.input.take_text()]
                    .into_iter()
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                app.input.set_text(combined);
                app.status = "Restored queued messages".to_string();
            } else {
                app.status = "No queued messages".to_string();
            }
        }
        return true;
    }
    if app.keybindings.matches(key, A::SessionTree) {
        let draft = app.input.text();
        activate_bottom_view_for_command(app, "/tree");
        app.input.set_text(draft);
        return true;
    }
    if app.keybindings.matches(key, A::SessionFork) {
        let draft = app.input.text();
        activate_bottom_view_for_command(app, "/fork");
        app.input.set_text(draft);
        return true;
    }
    if app.keybindings.matches(key, A::SessionResume) {
        let draft = app.input.text();
        activate_bottom_view_for_command(app, "/resume");
        app.input.set_text(draft);
        return true;
    }
    if app.keybindings.matches(key, A::SessionNew) {
        let draft = app.input.text();
        app.input.set_text("/new");
        submit_editor(
            app,
            session,
            session_handle,
            project_trust,
            sender,
            clipboard,
            EffectMode::Submit,
        );
        app.input.set_text(draft);
        return true;
    }
    false
}

fn cycle_scoped_model(app: &mut App, session: &AgentSession, delta: isize) {
    let candidates: Vec<&ModelSpec> = if let Some(enabled) = app.ui_settings.enabled_models.as_ref()
        && !enabled.is_empty()
    {
        app.model_specs
            .iter()
            .filter(|m| {
                let full = format!("{}/{}", m.provider, m.id);
                enabled.iter().any(|p| p == &full || p == m.id.as_str())
            })
            .collect()
    } else {
        app.model_specs.iter().collect()
    };
    if candidates.is_empty() {
        app.status = "No models available to cycle".to_string();
        return;
    }
    let current = candidates
        .iter()
        .position(|m| m.provider.as_str() == app.provider && m.id.as_str() == app.model)
        .unwrap_or(0);
    let len = candidates.len() as isize;
    let next_idx = ((current as isize + delta).rem_euclid(len)) as usize;
    let next = candidates[next_idx];
    if let Err(err) = session.set_model(next.provider.clone(), next.id.clone()) {
        app.status = format!("Error: {err}");
    } else {
        app.provider = next.provider.to_string();
        app.model = next.id.to_string();
        app.status = format!("Model: {}/{}", next.provider, next.id);
    }
}

pub(super) fn is_copy_shortcut(key: KeyEvent) -> bool {
    let KeyCode::Char(character) = key.code else {
        return false;
    };
    character.eq_ignore_ascii_case(&'c')
        && (key.modifiers.contains(KeyModifiers::SUPER)
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT)))
}

pub(super) fn handle_copy_shortcut(
    key: KeyEvent,
    app: &mut App,
    surface: &ScreenTextSurface,
    clipboard: &mut impl ClipboardWriter,
) -> bool {
    if !is_copy_shortcut(key) {
        return false;
    }
    let Some(selection) = app.screen_selection else {
        app.status = "No screen text selected".to_string();
        return true;
    };
    let Some(text) = surface.selected_text(selection) else {
        app.status = "No screen text selected".to_string();
        return true;
    };
    copy_screen_text(app, clipboard, &text);
    true
}

fn copy_screen_text(app: &mut App, clipboard: &mut impl ClipboardWriter, text: &str) {
    match clipboard.set_text(text) {
        Ok(()) => app.status = format!("Copied {} characters", text.chars().count()),
        Err(error) => app.status = format!("Copy failed: {error}"),
    }
}

pub(super) fn handle_copy_command(app: &mut App, clipboard: &mut impl ClipboardWriter) -> bool {
    let Some(text) = app.transcript.iter().rev().find_map(|item| match item {
        TranscriptItem::Assistant {
            text,
            streaming: false,
            ..
        } if !text.trim().is_empty() => Some(text.as_str()),
        _ => None,
    }) else {
        app.status = "No assistant messages to copy yet".to_string();
        return true;
    };
    match clipboard.set_text(text) {
        Ok(()) => app.status = "Copied last assistant message to clipboard".to_string(),
        Err(error) => app.status = format!("Copy failed: {error}"),
    }
    true
}

pub(super) fn is_newline_key(key: KeyEvent) -> bool {
    matches!(
        (key.code, key.modifiers),
        (KeyCode::Char('j'), KeyModifiers::CONTROL)
            | (KeyCode::Char('\n'), _)
            | (KeyCode::Enter, KeyModifiers::SHIFT)
    )
}

pub(super) fn handle_vertical_navigation(code: KeyCode, app: &mut App) -> bool {
    let has_command_suggestions = !suggestions_for_app(app).is_empty();
    match code {
        KeyCode::Up if has_command_suggestions => move_command_selection(app, -1),
        KeyCode::Down if has_command_suggestions => move_command_selection(app, 1),
        KeyCode::Up if app.input.cursor_row() == 0 => {
            let current = app.input.text();
            if let Some(input) = app.input_history.older(&current) {
                app.input.set_text(input);
                app.command_palette.get_mut().reset();
            } else {
                return false;
            }
        }
        KeyCode::Down if app.input_history.is_browsing() && app.input.is_cursor_on_last_line() => {
            if let Some(input) = app.input_history.newer() {
                app.input.set_text(input);
                app.command_palette.get_mut().reset();
            }
        }
        _ => return false,
    }
    true
}

pub(super) fn handle_mouse(
    mouse: MouseEvent,
    app: &mut App,
    surface: &ScreenTextSurface,
) -> Option<String> {
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            app.screen_selection = None;
            if app.trust_prompt.is_none() {
                let lines = app.scroll_input.lines(ScrollDirection::Up);
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(lines);
            }
        }
        MouseEventKind::ScrollDown => {
            app.screen_selection = None;
            if app.trust_prompt.is_none() {
                let lines = app.scroll_input.lines(ScrollDirection::Down);
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(lines);
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            app.screen_selection =
                ScreenSelection::begin(surface, Position::new(mouse.column, mouse.row));
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(selection) = &mut app.screen_selection {
                selection.drag_to(surface, Position::new(mouse.column, mouse.row));
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let keep = app.screen_selection.as_mut().is_some_and(|selection| {
                selection.finish(surface, Position::new(mouse.column, mouse.row))
            });
            if !keep {
                app.screen_selection = None;
                handle_transcript_click(app, mouse.column, mouse.row);
            } else if let Some(text) = app
                .screen_selection
                .and_then(|selection| surface.selected_text(selection))
            {
                return Some(text);
            }
        }
        _ => {}
    }
    None
}

fn handle_transcript_click(app: &mut App, column: u16, row: u16) {
    if app.trust_prompt.is_some() || app.active_bottom_view().is_some() {
        return;
    }
    let area = app.last_transcript_area.get();
    if area.is_empty()
        || column < area.x
        || column >= area.right()
        || row < area.y
        || row >= area.bottom()
    {
        return;
    }
    let gutter = horizontal_gutter(area.width);
    let layout = cached_transcript_layout(app, area.width, gutter, app.effective_appearance());
    let viewport = usize::from(area.height);
    let max_scroll = layout.line_count.saturating_sub(viewport);
    let from_bottom = app.scroll_from_bottom.min(max_scroll);
    let scroll = max_scroll.saturating_sub(from_bottom);
    let target_line = scroll.saturating_add(usize::from(row.saturating_sub(area.y)));
    if let Some(index) = layout.blocks.iter().find_map(|block| {
        let end = block.start.saturating_add(block.height);
        (target_line >= block.start && target_line < end)
            .then_some(block.transcript_index)
            .flatten()
    }) {
        app.toggle_item_expansion(index);
    }
}

pub(super) fn handle_mouse_event(
    mouse: MouseEvent,
    app: &mut App,
    surface: &ScreenTextSurface,
    clipboard: &mut impl ClipboardWriter,
) {
    if let Some(text) = handle_mouse(mouse, app, surface) {
        copy_screen_text(app, clipboard, &text);
    }
}

pub(super) fn submit_editor(
    app: &mut App,
    session: &Arc<AgentSession>,
    session_handle: &PiSession,
    project_trust: &ProjectTrustService,
    sender: &tokio::sync::mpsc::UnboundedSender<EffectDone>,
    clipboard: &mut impl ClipboardWriter,
    mode: EffectMode,
) {
    let input = app.input.text();
    let raw_input = input.trim();
    if let Some(status) = incomplete_command_status(raw_input, &app.command_specs) {
        app.status = status.to_string();
        return;
    }
    let input = raw_input.to_string();
    if input.is_empty() {
        return;
    }
    app.input_history.record(&input);
    if activate_bottom_view_for_command(app, &input) {
        return;
    }
    match auth_request_for_input(app, &input) {
        Ok(Some(request)) => {
            let provider = request.provider.clone();
            let operation = request.operation;
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.pending_auth = Some(request);
            app.status = match operation {
                AuthOperation::Login => format!("Configure authentication for {provider}"),
                AuthOperation::Logout => format!("Remove stored credential for {provider}"),
            };
            return;
        }
        Ok(None) => {}
        Err(error) => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.status = error;
            return;
        }
    }
    if let Some(theme_arg) = command_argument(&input, "/theme")
        && !theme_arg.is_empty()
    {
        app.refresh_available_themes();
        if app
            .available_themes
            .iter()
            .any(|t| t.eq_ignore_ascii_case(theme_arg))
        {
            app.set_theme_by_name(theme_arg, app.appearance.get());
            let persisted = (!theme_arg.eq_ignore_ascii_case(theme::SYSTEM_THEME_NAME))
                .then(|| app.ui_settings.theme_name.clone());
            app.persist_ui_setting(pi_settings::UiSettingUpdate::Theme(persisted));
            app.status = format!("Theme: {}", app.ui_settings.theme_name);
        } else {
            app.status = format!("Unknown theme: {theme_arg}");
        }
        app.input.clear();
        app.command_palette.get_mut().reset();
        return;
    }
    if input == "/quit" {
        app.quit = true;
        return;
    }
    if input == "/copy" {
        handle_copy_command(app, clipboard);
        app.input.clear();
        app.command_palette.get_mut().reset();
        return;
    }
    if input == "/clear" {
        app.clear_transcript();
        app.input.clear();
        app.command_palette.get_mut().reset();
        return;
    }
    if input == "/trust" {
        match project_trust.manual_options(session.catalog().cwd()) {
            Ok(options) => {
                app.trust_prompt = Some(TrustPromptState {
                    cwd: session.catalog().cwd().to_path_buf(),
                    options,
                    selected: 0,
                    response: None,
                });
                app.status = "Choose project trust".to_string();
            }
            Err(error) => app.status = format!("Project trust error: {error}"),
        }
        app.input.clear();
        app.command_palette.get_mut().reset();
        return;
    }
    app.input.clear();
    app.command_palette.get_mut().reset();
    spawn_effect(
        app,
        Arc::clone(session),
        session_handle.clone(),
        input,
        mode,
        sender.clone(),
    );
}

pub(super) fn auth_request_for_input(
    app: &App,
    input: &str,
) -> Result<Option<AuthRequest>, String> {
    let (operation, providers, argument) = if let Some(argument) = command_argument(input, "/login")
    {
        (AuthOperation::Login, &app.login_providers, argument)
    } else if let Some(argument) = command_argument(input, "/logout") {
        (AuthOperation::Logout, &app.logout_providers, argument)
    } else {
        return Ok(None);
    };
    if argument.is_empty() {
        return Ok(None);
    }
    let provider = providers
        .iter()
        .find(|provider| provider.id.eq_ignore_ascii_case(argument))
        .ok_or_else(|| match operation {
            AuthOperation::Login => format!("Unknown login provider: {argument}"),
            AuthOperation::Logout => format!("No stored credential for {argument}"),
        })?;
    Ok(Some(AuthRequest {
        operation,
        provider: provider.id.clone(),
    }))
}
