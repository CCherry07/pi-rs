//! Interactive bottom-pane pickers, metadata descriptors, key handling, and rendering.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pi_coding::ProjectTrustService;
use pi_session::{AgentSession, PiSession};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::clipboard::ClipboardWriter;
use super::controller::submit_editor;
use super::session_catalog::{compact_path, format_session_age, unix_time_ms};
use super::slash_commands::{EffectDone, EffectMode};
use super::state::App;
use super::terminal::UiPalette;
use super::transcript::truncate_end;
use super::{settings_view, theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum BottomPaneView {
    Model,
    Thinking,
    Resume,
    Tree,
    Fork,
    Login,
    Logout,
    Settings,
    Theme,
    Hotkeys,
    ScopedModels,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct BottomPaneDescriptor {
    pub(in crate::tui) title: &'static str,
    pub(in crate::tui) subtitle: &'static str,
    pub(in crate::tui) empty_message: &'static str,
    pub(in crate::tui) item_count: usize,
}

impl BottomPaneView {
    pub(in crate::tui) fn descriptor(self, app: &App) -> BottomPaneDescriptor {
        match self {
            Self::Model => BottomPaneDescriptor {
                title: "Select Model and Effort",
                subtitle: "Choose the model used for this session",
                empty_message: "  No registered models",
                item_count: app.model_specs.len(),
            },
            Self::Thinking => BottomPaneDescriptor {
                title: "Select Thinking Level",
                subtitle: "Choose reasoning depth for this session",
                empty_message: "  No thinking levels available",
                item_count: app.thinking_choices().len(),
            },
            Self::Resume => BottomPaneDescriptor {
                title: "Resume a session",
                subtitle: "Choose a previous session to continue",
                empty_message: "  No resumable sessions",
                item_count: app.session_choices.len(),
            },
            Self::Tree => BottomPaneDescriptor {
                title: "Navigate session tree",
                subtitle: "Choose a point in the current session",
                empty_message: "  No entries in session",
                item_count: app.tree_choices.len(),
            },
            Self::Fork => BottomPaneDescriptor {
                title: "Fork from a message",
                subtitle: "Choose a user message to edit and continue from",
                empty_message: "  No user messages to fork from",
                item_count: app.fork_choices.len(),
            },
            Self::Login => BottomPaneDescriptor {
                title: "Select provider to configure",
                subtitle: "API keys use a hidden prompt; OAuth opens the browser",
                empty_message: "  No login providers available",
                item_count: app.login_providers.len(),
            },
            Self::Logout => BottomPaneDescriptor {
                title: "Select provider to log out",
                subtitle: "Only credentials stored in auth.json are removed",
                empty_message: "  No stored credentials to remove",
                item_count: app.logout_providers.len(),
            },
            Self::Settings => BottomPaneDescriptor {
                title: "Settings",
                subtitle: "Toggle preferences or open submenus (saved to settings.json)",
                empty_message: "  No settings available",
                item_count: settings_view::SettingRowKind::ALL.len(),
            },
            Self::Theme => BottomPaneDescriptor {
                title: "Select Theme",
                subtitle: "Preview color schemes live; Enter saves, Esc reverts",
                empty_message: "  No themes available",
                item_count: app.available_themes.len(),
            },
            Self::Hotkeys => BottomPaneDescriptor {
                title: "Keyboard Shortcuts",
                subtitle: "Active bindings (customize via ~/.pi/agent/keybindings.json)",
                empty_message: "  No keyboard shortcuts configured",
                item_count: app.keybindings.hotkey_rows().len(),
            },
            Self::ScopedModels => BottomPaneDescriptor {
                title: "Scoped Models (Ctrl+P Cycling)",
                subtitle: "Space toggles · Ctrl+A all · Ctrl+X clear · Ctrl+S save",
                empty_message: "  No registered models",
                item_count: app.scoped_models_picker.items.len(),
            },
        }
    }

    pub(in crate::tui) fn item_count(self, app: &App) -> usize {
        self.descriptor(app).item_count
    }
}

pub(in crate::tui) fn activate_bottom_view_for_command(app: &mut App, input: &str) -> bool {
    match input {
        "/settings" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.push_bottom_view(BottomPaneView::Settings);
            app.view_selection
                .get_mut()
                .reconcile_len(settings_view::SettingRowKind::ALL.len());
            app.status = "Settings".to_string();
            true
        }
        "/theme" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            open_theme_picker(app);
            true
        }
        "/hotkeys" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            let count = app.keybindings.hotkey_rows().len();
            app.push_bottom_view(BottomPaneView::Hotkeys);
            app.view_selection.get_mut().reconcile_len(count);
            app.status = "Keyboard shortcuts".to_string();
            true
        }
        "/scoped-models" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.scoped_models_picker = settings_view::ScopedModelsPicker::from_models(
                &app.model_specs,
                app.ui_settings.enabled_models.as_deref(),
            );
            let len = app.scoped_models_picker.items.len();
            app.push_bottom_view(BottomPaneView::ScopedModels);
            app.view_selection.get_mut().reconcile_len(len);
            app.status = "Configure scoped models (Ctrl+S to save)".to_string();
            true
        }
        "/login" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            if app.login_providers.is_empty() {
                app.status = "No login providers available".to_string();
                return true;
            }
            app.push_bottom_view(BottomPaneView::Login);
            app.view_selection
                .get_mut()
                .reconcile_len(app.login_providers.len());
            app.status = "Select provider to configure".to_string();
            true
        }
        "/logout" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            if app.logout_providers.is_empty() {
                app.status = "No stored credentials to remove · environment variables and models.json config are unchanged".to_string();
                return true;
            }
            app.push_bottom_view(BottomPaneView::Logout);
            app.view_selection
                .get_mut()
                .reconcile_len(app.logout_providers.len());
            app.status = "Select provider to log out".to_string();
            true
        }
        "/model" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.push_bottom_view(BottomPaneView::Model);
            app.view_selection
                .get_mut()
                .reconcile_len(app.model_specs.len());
            let selected = app
                .model_specs
                .iter()
                .position(|model| {
                    model.provider.as_str() == app.provider && model.id.as_str() == app.model
                })
                .unwrap_or_default();
            app.view_selection.get_mut().select(selected);
            app.status = "Select model and effort".to_string();
            true
        }
        "/thinking" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            open_thinking_picker(app);
            true
        }
        "/resume" => {
            app.ensure_session_choices();
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.push_bottom_view(BottomPaneView::Resume);
            app.view_selection
                .get_mut()
                .reconcile_len(app.session_choices.len());
            let selected = app
                .session_choices
                .iter()
                .position(|choice| choice.current)
                .unwrap_or_default();
            app.view_selection.get_mut().select(selected);
            app.status = "Resume a session".to_string();
            true
        }
        "/tree" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            if app.tree_choices.is_empty() {
                app.status = "No entries in session".to_string();
                return true;
            }
            app.push_bottom_view(BottomPaneView::Tree);
            app.view_selection
                .get_mut()
                .reconcile_len(app.tree_choices.len());
            let selected = app
                .tree_choices
                .iter()
                .position(|choice| choice.current)
                .unwrap_or_else(|| app.tree_choices.len().saturating_sub(1));
            app.view_selection.get_mut().select(selected);
            app.status = "Navigate session tree".to_string();
            true
        }
        "/fork" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            if app.fork_choices.is_empty() {
                app.status = "No messages to fork from".to_string();
                return true;
            }
            app.push_bottom_view(BottomPaneView::Fork);
            app.view_selection
                .get_mut()
                .reconcile_len(app.fork_choices.len());
            app.view_selection
                .get_mut()
                .select(app.fork_choices.len().saturating_sub(1));
            app.status = "Fork from a user message".to_string();
            true
        }
        _ => false,
    }
}

pub(in crate::tui) fn handle_bottom_pane_view_key(
    key: KeyEvent,
    app: &mut App,
    session: &Arc<AgentSession>,
    session_handle: &PiSession,
    project_trust: &ProjectTrustService,
    sender: &tokio::sync::mpsc::UnboundedSender<EffectDone>,
    clipboard: &mut impl ClipboardWriter,
) -> bool {
    let Some(view) = app.active_bottom_view() else {
        return false;
    };
    let item_count = view.item_count(app);
    app.view_selection.get_mut().reconcile_len(item_count);
    if view == BottomPaneView::ScopedModels {
        match (key.code, key.modifiers) {
            (KeyCode::Up, _) => app.view_selection.get_mut().previous(),
            (KeyCode::Down, _) => app.view_selection.get_mut().next(),
            (KeyCode::Char(' '), _) | (KeyCode::Enter, _) => {
                let idx = app.view_selection.borrow().selected().unwrap_or_default();
                app.scoped_models_picker.toggle(idx);
            }
            (KeyCode::Char('a'), m) if m.contains(KeyModifiers::CONTROL) => {
                app.scoped_models_picker.set_all(true);
            }
            (KeyCode::Char('x'), m) if m.contains(KeyModifiers::CONTROL) => {
                app.scoped_models_picker.set_all(false);
            }
            (KeyCode::Char('s'), m) if m.contains(KeyModifiers::CONTROL) => {
                let selected_keys = app.scoped_models_picker.selected_keys();
                app.ui_settings.enabled_models = selected_keys.clone();
                app.persist_ui_setting(pi_settings::UiSettingUpdate::EnabledModels(selected_keys));
                app.pop_bottom_view();
                app.status = "Saved scoped models".to_string();
            }
            (KeyCode::Esc, _) => {
                app.pop_bottom_view();
                app.status = "Ready".to_string();
            }
            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                app.pop_bottom_view();
                app.status = "Ready".to_string();
            }
            _ => {}
        }
        return true;
    }
    match key.code {
        KeyCode::Up => {
            app.view_selection.get_mut().previous();
            if view == BottomPaneView::Theme {
                preview_selected_theme(app);
            }
        }
        KeyCode::Down => {
            app.view_selection.get_mut().next();
            if view == BottomPaneView::Theme {
                preview_selected_theme(app);
            }
        }
        KeyCode::Esc => {
            if view == BottomPaneView::Theme
                && let Some(backup) = app.theme_preview_backup.take()
            {
                app.set_theme_by_name(&backup, app.appearance.get());
            }
            app.pop_bottom_view();
            app.status = "Ready".to_string();
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if view == BottomPaneView::Theme
                && let Some(backup) = app.theme_preview_backup.take()
            {
                app.set_theme_by_name(&backup, app.appearance.get());
            }
            app.pop_bottom_view();
            app.status = "Ready".to_string();
        }
        KeyCode::Enter | KeyCode::Char(' ') => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            match view {
                BottomPaneView::Settings => {
                    if let Some(&row) = settings_view::SettingRowKind::ALL.get(selected) {
                        match row {
                            settings_view::SettingRowKind::Theme => {
                                open_theme_picker(app);
                            }
                            settings_view::SettingRowKind::ThinkingLevel => {
                                open_thinking_picker(app);
                            }
                            _ => {
                                if let Some(update) = app.ui_settings.cycle_row(row) {
                                    if row == settings_view::SettingRowKind::HideThinking {
                                        app.hide_thinking_block =
                                            app.ui_settings.hide_thinking_block;
                                    }
                                    if row == settings_view::SettingRowKind::ShowImages {
                                        app.extension_surface
                                            .set_images_enabled(app.ui_settings.show_images);
                                    }
                                    app.overrides_revision = app.overrides_revision.wrapping_add(1);
                                    app.persist_ui_setting(update);
                                    app.status = format!(
                                        "{}: {}",
                                        row.label(),
                                        app.ui_settings.value_label(row, &app.thinking)
                                    );
                                }
                            }
                        }
                    }
                    return true;
                }
                BottomPaneView::Theme => {
                    if let Some(name) = app.available_themes.get(selected).cloned() {
                        app.theme_preview_backup = None;
                        app.set_theme_by_name(&name, app.appearance.get());
                        let persisted = (name != theme::SYSTEM_THEME_NAME).then(|| name.clone());
                        app.persist_ui_setting(pi_settings::UiSettingUpdate::Theme(persisted));
                        app.pop_bottom_view();
                        app.status = format!("Theme: {name}");
                    }
                    return true;
                }
                BottomPaneView::Hotkeys => {
                    app.pop_bottom_view();
                    app.status = "Ready".to_string();
                    return true;
                }
                _ if matches!(key.code, KeyCode::Char(' ')) => return true,
                _ => {}
            }
            let command = match view {
                BottomPaneView::Model => app
                    .model_specs
                    .get(selected)
                    .map(|model| format!("/model {}/{}", model.provider, model.id)),
                BottomPaneView::Thinking => app
                    .thinking_choices()
                    .get(selected)
                    .map(|choice| format!("/thinking {}", choice.level.as_str())),
                BottomPaneView::Resume => app
                    .session_choices
                    .get(selected)
                    .map(|choice| format!("/resume {}", choice.path.display())),
                BottomPaneView::Tree => app
                    .tree_choices
                    .get(selected)
                    .map(|choice| format!("/tree {}", choice.id)),
                BottomPaneView::Fork => app
                    .fork_choices
                    .get(selected)
                    .map(|choice| format!("/fork {}", choice.id)),
                BottomPaneView::Login => app
                    .login_providers
                    .get(selected)
                    .map(|provider| format!("/login {}", provider.id)),
                BottomPaneView::Logout => app
                    .logout_providers
                    .get(selected)
                    .map(|provider| format!("/logout {}", provider.id)),
                BottomPaneView::Settings
                | BottomPaneView::Theme
                | BottomPaneView::Hotkeys
                | BottomPaneView::ScopedModels => None,
            };
            if let Some(command) = command {
                app.pop_bottom_view();
                app.input.set_text(command);
                submit_editor(
                    app,
                    session,
                    session_handle,
                    project_trust,
                    sender,
                    clipboard,
                    EffectMode::Submit,
                );
            }
        }
        _ => {}
    }
    true
}

fn preview_selected_theme(app: &mut App) {
    let selected = app.view_selection.borrow().selected().unwrap_or_default();
    if let Some(name) = app.available_themes.get(selected).cloned() {
        app.set_theme_by_name(&name, app.appearance.get());
    }
}

pub(in crate::tui) fn open_theme_picker(app: &mut App) {
    app.refresh_available_themes();
    app.theme_preview_backup = Some(app.ui_settings.theme_name.clone());
    app.push_bottom_view(BottomPaneView::Theme);
    app.view_selection
        .get_mut()
        .reconcile_len(app.available_themes.len());
    let selected = app
        .available_themes
        .iter()
        .position(|t| t.eq_ignore_ascii_case(&app.ui_settings.theme_name))
        .unwrap_or_default();
    app.view_selection.get_mut().select(selected);
    app.status = "Select theme".to_string();
}

pub(in crate::tui) fn open_thinking_picker(app: &mut App) {
    app.push_bottom_view(BottomPaneView::Thinking);
    let choices = app.thinking_choices();
    app.view_selection.get_mut().reconcile_len(choices.len());
    let selected = choices
        .iter()
        .position(|choice| choice.level.as_str() == app.thinking)
        .unwrap_or_default();
    app.view_selection.get_mut().select(selected);
    app.status = "Select thinking level".to_string();
}

pub(in crate::tui) fn draw_bottom_pane_view(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    app: &App,
    view: BottomPaneView,
    palette: UiPalette,
) {
    if area.is_empty() {
        return;
    }
    let descriptor = view.descriptor(app);
    let body_height = u16::try_from(descriptor.item_count.clamp(1, 10))
        .unwrap_or(10)
        .min(area.height.saturating_sub(4));
    let [header, body, footer] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(body_height),
            Constraint::Min(1),
        ])
        .areas(area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                format!("  {}", descriptor.title),
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!("  {}", descriptor.subtitle),
                Style::default().fg(Color::DarkGray),
            )),
        ]),
        header,
    );

    let mut selection = app.view_selection.borrow_mut();
    selection.reconcile_len(descriptor.item_count);
    selection.set_highlight_style(
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD),
    );
    let selected = selection.selected().unwrap_or_default();
    let rows: Vec<Line<'static>> = match view {
        BottomPaneView::Model => app
            .model_specs
            .iter()
            .enumerate()
            .map(|(index, model)| {
                let current =
                    model.provider.as_str() == app.provider && model.id.as_str() == app.model;
                picker_row(
                    index,
                    selected,
                    &format!(
                        "{}/{}{}",
                        model.provider,
                        model.id,
                        if current { " (current)" } else { "" }
                    ),
                    &model.name,
                    body.width,
                )
            })
            .collect(),
        BottomPaneView::Thinking => app
            .thinking_choices()
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                picker_row(
                    index,
                    selected,
                    &format!(
                        "{}{}",
                        choice.level.as_str(),
                        if choice.level.as_str() == app.thinking {
                            " (current)"
                        } else {
                            ""
                        }
                    ),
                    choice.description,
                    body.width,
                )
            })
            .collect(),
        BottomPaneView::Resume => app
            .session_choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let name = choice.name.as_deref().unwrap_or(&choice.first_message);
                let label = format!("{name}{}", if choice.current { " (current)" } else { "" });
                let description = format!(
                    "{} · {} · {}",
                    choice.id,
                    format_session_age(choice.modified_at_ms, unix_time_ms()),
                    compact_path(&choice.cwd.to_string_lossy())
                );
                picker_row(index, selected, &label, &description, body.width)
            })
            .collect(),
        BottomPaneView::Tree => app
            .tree_choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let description = if choice.current {
                    format!("current · {}", choice.description)
                } else {
                    choice.description.clone()
                };
                picker_row(index, selected, &choice.label, &description, body.width)
            })
            .collect(),
        BottomPaneView::Fork => app
            .fork_choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                picker_row(
                    index,
                    selected,
                    &choice.label,
                    &choice.description,
                    body.width,
                )
            })
            .collect(),
        BottomPaneView::Login => app
            .login_providers
            .iter()
            .enumerate()
            .map(|(index, provider)| {
                let methods = if provider.supports_oauth {
                    "OAuth or API key"
                } else {
                    "API key"
                };
                let description = provider
                    .stored_kind
                    .map(|kind| format!("{methods} · {kind} configured"))
                    .unwrap_or_else(|| format!("{methods} · unconfigured"));
                picker_row(index, selected, &provider.id, &description, body.width)
            })
            .collect(),
        BottomPaneView::Logout => app
            .logout_providers
            .iter()
            .enumerate()
            .map(|(index, provider)| {
                picker_row(
                    index,
                    selected,
                    &provider.id,
                    &format!("stored {}", provider.stored_kind.unwrap_or("credential")),
                    body.width,
                )
            })
            .collect(),
        BottomPaneView::Settings => settings_view::SettingRowKind::ALL
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let val = app.ui_settings.value_label(*row, &app.thinking);
                picker_row(
                    index,
                    selected,
                    &format!("{} = {val}", row.label()),
                    row.description(),
                    body.width,
                )
            })
            .collect(),
        BottomPaneView::Theme => app
            .available_themes
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let current = name.eq_ignore_ascii_case(&app.ui_settings.theme_name);
                picker_row(
                    index,
                    selected,
                    &format!("{name}{}", if current { " (current)" } else { "" }),
                    if name == theme::SYSTEM_THEME_NAME {
                        "Follow terminal appearance"
                    } else {
                        "Theme preset"
                    },
                    body.width,
                )
            })
            .collect(),
        BottomPaneView::Hotkeys => app
            .keybindings
            .hotkey_rows()
            .into_iter()
            .enumerate()
            .map(|(index, (keys, desc))| picker_row(index, selected, &keys, &desc, body.width))
            .collect(),
        BottomPaneView::ScopedModels => app
            .scoped_models_picker
            .items
            .iter()
            .enumerate()
            .map(|(index, (key, name, checked))| {
                let mark = if *checked { "[✓]" } else { "[ ]" };
                picker_row(index, selected, &format!("{mark} {key}"), name, body.width)
            })
            .collect(),
    };
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                descriptor.empty_message,
                Style::default().fg(Color::DarkGray),
            ))),
            body,
        );
    } else {
        selection.set_rows(rows);
        selection.view(frame, body);
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "  Press enter to confirm or esc to go back",
            Style::default().fg(Color::DarkGray),
        ))),
        Rect::new(footer.x, footer.bottom().saturating_sub(1), footer.width, 1),
    );
}

pub(in crate::tui) fn picker_row(
    index: usize,
    selected: usize,
    label: &str,
    description: &str,
    width: u16,
) -> Line<'static> {
    let marker = if index == selected { "› " } else { "  " };
    let ordinal = format!("{}. ", index.saturating_add(1));
    let label_width = usize::from(width).saturating_sub(30).clamp(18, 44);
    let label = truncate_end(label, label_width);
    let padding = label_width.saturating_sub(UnicodeWidthStr::width(label.as_str()));
    Line::from(vec![
        Span::raw(marker),
        Span::raw(ordinal),
        Span::raw(label),
        Span::raw(" ".repeat(padding.saturating_add(2))),
        Span::styled(
            truncate_end(
                description,
                usize::from(width).saturating_sub(label_width.saturating_add(6)),
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ])
}
