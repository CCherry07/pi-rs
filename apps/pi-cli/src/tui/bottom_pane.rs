//! Interactive bottom-pane selectors (`legacy/pi` `DynamicBorder` + fuzzy search + themed chrome).
//!
//! Ported from `legacy/pi/packages/coding-agent/src/modes/interactive/components/{dynamic-border,model-selector,session-selector,settings-selector,tree-selector,theme-selector,trust-selector,thinking-selector,scoped-models-selector}.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pi_coding::ProjectTrustService;
use pi_session::{AgentSession, PiSession};
use pi_settings::TreeFilterModeSetting;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::clipboard::ClipboardWriter;
use super::components::selector_chrome::{
    arrow_select_row, centered_window, chevron_highlight_row, dynamic_border_line, key_hints_line,
    scroll_counter_line, search_input_line, selector_query_matches,
};
use super::controller::submit_editor;
use super::session_catalog::{
    SessionChoice, SessionEntryChoice, compact_path, delete_session_file, format_session_age,
    rename_session_file, session_entry_choices, unix_time_ms,
};
use super::slash_commands::{EffectDone, EffectMode};
use super::state::{App, ResumeSortMode};
use super::terminal::UiPalette;
use super::theme::{FgToken, Theme};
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
    Trust,
    LoginDialog,
    PluginOverlay,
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
                title: "Select Model",
                subtitle: "Choose the model used for this session",
                empty_message: "  No matching models",
                item_count: filtered_models(app).len(),
            },
            Self::Thinking => BottomPaneDescriptor {
                title: "Select Thinking Level",
                subtitle: "Choose reasoning depth for this session",
                empty_message: "  No thinking levels available",
                item_count: app.thinking_choices().len(),
            },
            Self::Resume => BottomPaneDescriptor {
                title: "Resume Session",
                subtitle: "Choose a previous session to continue",
                empty_message: "  No matching sessions",
                item_count: filtered_sessions(app).len(),
            },
            Self::Tree => BottomPaneDescriptor {
                title: "Session Tree",
                subtitle: "Navigate branches, filter, fold, or label entries",
                empty_message: "  No matching entries",
                item_count: flattened_tree_rows(app).len(),
            },
            Self::Fork => BottomPaneDescriptor {
                title: "Fork from Message",
                subtitle: "Choose a user message to edit and continue from",
                empty_message: "  No user messages to fork from",
                item_count: filtered_forks(app).len(),
            },
            Self::Login => BottomPaneDescriptor {
                title: "Select Provider to Login",
                subtitle: "API keys and OAuth providers",
                empty_message: "  No login providers available",
                item_count: filtered_login_providers(app).len(),
            },
            Self::Logout => BottomPaneDescriptor {
                title: "Select Provider to Logout",
                subtitle: "Only credentials stored in auth.json are removed",
                empty_message: "  No stored credentials to remove",
                item_count: filtered_logout_providers(app).len(),
            },
            Self::Settings => BottomPaneDescriptor {
                title: "Settings",
                subtitle: "Saved to settings.json",
                empty_message: "  No matching settings",
                item_count: filtered_setting_rows(app).len(),
            },
            Self::Theme => BottomPaneDescriptor {
                title: "Select Theme",
                subtitle: "Preview color schemes live; Enter saves, Esc reverts",
                empty_message: "  No matching themes",
                item_count: filtered_themes(app).len(),
            },
            Self::Hotkeys => BottomPaneDescriptor {
                title: "Keyboard Shortcuts",
                subtitle: "Customize via ~/.pi/agent/keybindings.json",
                empty_message: "  No matching shortcuts",
                item_count: filtered_hotkeys(app).len(),
            },
            Self::ScopedModels => BottomPaneDescriptor {
                title: "Scoped Models (Ctrl+P Cycling)",
                subtitle: "Enable, disable, or reorder models",
                empty_message: "  No matching models",
                item_count: filtered_scoped_models(app).len(),
            },
            Self::Trust => BottomPaneDescriptor {
                title: "Project trust",
                subtitle: "Control project .pi settings, extensions, and skills",
                empty_message: "  No trust options",
                item_count: app
                    .trust_prompt
                    .as_ref()
                    .map_or(0, |prompt| prompt.options.len()),
            },
            Self::LoginDialog => BottomPaneDescriptor {
                title: "Login",
                subtitle: "Inline provider authentication",
                empty_message: "",
                item_count: 1,
            },
            Self::PluginOverlay => BottomPaneDescriptor {
                title: "Plugin",
                subtitle: "",
                empty_message: "",
                item_count: 1,
            },
        }
    }

    pub(in crate::tui) fn item_count(self, app: &App) -> usize {
        self.descriptor(app).item_count
    }

    pub(in crate::tui) fn desired_height(self, app: &App, root_height: u16) -> u16 {
        if self == Self::LoginDialog {
            return app
                .login_dialog
                .as_ref()
                .map_or(8, |dialog| dialog.desired_height(root_height))
                .min(root_height);
        }
        if self == Self::PluginOverlay {
            let width = app.last_transcript_area.get().width.max(80);
            return app
                .plugin_overlay
                .as_ref()
                .map_or(0, |ov| ov.desired_height(width, root_height))
                .min(root_height);
        }
        let count = self.item_count(app);
        match self {
            Self::Tree => {
                let half = (root_height / 2).max(5);
                half.saturating_add(7).min(root_height)
            }
            Self::Resume => {
                let rows = u16::try_from(count.clamp(1, 10)).unwrap_or(10);
                rows.saturating_add(9).min(root_height)
            }
            Self::Trust => {
                let rows = u16::try_from(count.clamp(1, 6)).unwrap_or(4);
                rows.saturating_add(9).min(root_height)
            }
            Self::Settings => {
                let rows = u16::try_from(count.clamp(1, 10)).unwrap_or(10);
                rows.saturating_add(8).min(root_height)
            }
            Self::Model | Self::ScopedModels => {
                let rows = u16::try_from(count.clamp(1, 10)).unwrap_or(10);
                rows.saturating_add(8).min(root_height)
            }
            _ => {
                let rows = u16::try_from(count.clamp(1, 10)).unwrap_or(10);
                rows.saturating_add(6).min(root_height)
            }
        }
    }
}

fn supports_search(view: BottomPaneView) -> bool {
    matches!(
        view,
        BottomPaneView::Model
            | BottomPaneView::Resume
            | BottomPaneView::Tree
            | BottomPaneView::Fork
            | BottomPaneView::Login
            | BottomPaneView::Logout
            | BottomPaneView::Settings
            | BottomPaneView::Theme
            | BottomPaneView::Hotkeys
            | BottomPaneView::ScopedModels
    )
}

// ============================================================================
// Filtered & Tree Data Views
// ============================================================================

fn filtered_models(app: &App) -> Vec<(usize, &pi_core::ModelSpec)> {
    let query = &app.selector_state.query;
    let scoped = app.ui_settings.enabled_models.as_deref();
    let use_scoped = !app.selector_state.model_scope_all && scoped.is_some();
    app.model_specs
        .iter()
        .enumerate()
        .filter(|(_, model)| {
            if use_scoped && let Some(enabled) = scoped {
                let key = format!("{}/{}", model.provider, model.id);
                if !enabled
                    .iter()
                    .any(|pat| pat == &key || pat == model.id.as_str())
                {
                    return false;
                }
            }
            let hay = format!("{} {} {}", model.provider, model.id, model.name);
            selector_query_matches(&hay, query)
        })
        .collect()
}

struct FlatSessionRow<'a> {
    choice: &'a SessionChoice,
    prefix: String,
}

fn filtered_sessions(app: &App) -> Vec<FlatSessionRow<'_>> {
    let query = &app.selector_state.query;
    let named_only = app.selector_state.resume_named_only;
    let mut matching: Vec<&SessionChoice> = app
        .session_choices
        .iter()
        .filter(|choice| {
            if named_only && choice.name.as_deref().is_none_or(|n| n.trim().is_empty()) {
                return false;
            }
            let hay = format!(
                "{} {} {} {} {} {}",
                choice.id,
                choice.name.as_deref().unwrap_or_default(),
                choice.workspace_preset.as_deref().unwrap_or_default(),
                choice.first_message,
                choice.cwd.display(),
                choice.path.display()
            );
            selector_query_matches(&hay, query)
        })
        .collect();

    match app.selector_state.resume_sort {
        ResumeSortMode::Recent => {
            matching.sort_by(|a, b| {
                b.modified_at_ms
                    .cmp(&a.modified_at_ms)
                    .then_with(|| a.id.cmp(&b.id))
            });
            matching
                .into_iter()
                .map(|choice| FlatSessionRow {
                    choice,
                    prefix: String::new(),
                })
                .collect()
        }
        ResumeSortMode::Fuzzy => {
            let q = query.trim().to_ascii_lowercase();
            matching.sort_by(|a, b| {
                let score = |c: &SessionChoice| -> u8 {
                    let name = c.name.as_deref().unwrap_or("").to_ascii_lowercase();
                    if !q.is_empty() && name.contains(&q) {
                        0
                    } else if !q.is_empty() && c.first_message.to_ascii_lowercase().contains(&q) {
                        1
                    } else {
                        2
                    }
                };
                score(a)
                    .cmp(&score(b))
                    .then_with(|| b.modified_at_ms.cmp(&a.modified_at_ms))
            });
            matching
                .into_iter()
                .map(|choice| FlatSessionRow {
                    choice,
                    prefix: String::new(),
                })
                .collect()
        }
        ResumeSortMode::Threaded => build_threaded_session_rows(&matching),
    }
}

fn build_threaded_session_rows<'a>(sessions: &[&'a SessionChoice]) -> Vec<FlatSessionRow<'a>> {
    let by_id: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let mut children_by_parent: HashMap<Option<&str>, Vec<&'a SessionChoice>> = HashMap::new();
    for &session in sessions {
        let parent = session
            .parent_session_id
            .as_deref()
            .filter(|pid| by_id.contains(pid) && *pid != session.id.as_str());
        children_by_parent.entry(parent).or_default().push(session);
    }
    for group in children_by_parent.values_mut() {
        group.sort_by(|a, b| {
            b.modified_at_ms
                .cmp(&a.modified_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
    }
    let mut rows = Vec::with_capacity(sessions.len());
    let mut visited = HashSet::new();
    fn visit<'a>(
        node: &'a SessionChoice,
        prefix: String,
        child_gutter: String,
        children_by_parent: &HashMap<Option<&str>, Vec<&'a SessionChoice>>,
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<FlatSessionRow<'a>>,
    ) {
        if !visited.insert(node.id.as_str()) {
            return;
        }
        out.push(FlatSessionRow {
            choice: node,
            prefix,
        });
        if let Some(children) = children_by_parent.get(&Some(node.id.as_str())) {
            for (idx, &child) in children.iter().enumerate() {
                let last = idx + 1 == children.len();
                let connector = if last { "└─ " } else { "├─ " };
                let next_gutter = if last {
                    format!("{child_gutter}   ")
                } else {
                    format!("{child_gutter}│  ")
                };
                visit(
                    child,
                    format!("{child_gutter}{connector}"),
                    next_gutter,
                    children_by_parent,
                    visited,
                    out,
                );
            }
        }
    }

    if let Some(roots) = children_by_parent.get(&None) {
        for &root in roots {
            visit(
                root,
                String::new(),
                String::new(),
                &children_by_parent,
                &mut visited,
                &mut rows,
            );
        }
    }
    for &session in sessions {
        if !visited.contains(session.id.as_str()) {
            rows.push(FlatSessionRow {
                choice: session,
                prefix: String::new(),
            });
        }
    }
    rows
}

struct FlatTreeRow<'a> {
    choice: &'a SessionEntryChoice,
    connector_prefix: String,
    has_children: bool,
    folded: bool,
}

fn entry_matches_tree_filter(entry: &SessionEntryChoice, filter: TreeFilterModeSetting) -> bool {
    match filter {
        TreeFilterModeSetting::All => true,
        TreeFilterModeSetting::Default => {
            !matches!(entry.role.as_str(), "model" | "thinking" | "other")
        }
        TreeFilterModeSetting::NoTools => {
            !matches!(entry.role.as_str(), "tool" | "model" | "thinking" | "other")
        }
        TreeFilterModeSetting::UserOnly => entry.role == "user",
        TreeFilterModeSetting::LabeledOnly => entry.label_tag.is_some(),
    }
}

fn flattened_tree_rows(app: &App) -> Vec<FlatTreeRow<'_>> {
    let entries = &app.tree_choices;
    if entries.is_empty() {
        return Vec::new();
    }
    let query = &app.selector_state.query;
    let filter = app.selector_state.tree_filter;
    let folded = &app.selector_state.tree_folded;

    let by_id: HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let mut children: HashMap<Option<&str>, Vec<&SessionEntryChoice>> = HashMap::new();
    for entry in entries {
        let parent = entry
            .parent_id
            .as_deref()
            .filter(|pid| by_id.contains(pid) && *pid != entry.id.as_str());
        children.entry(parent).or_default().push(entry);
    }

    let mut flat = Vec::with_capacity(entries.len());
    let mut visited = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn walk<'a>(
        entry: &'a SessionEntryChoice,
        prefix: String,
        child_gutter: String,
        children: &HashMap<Option<&str>, Vec<&'a SessionEntryChoice>>,
        folded: &HashSet<String>,
        filter: TreeFilterModeSetting,
        query: &str,
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<FlatTreeRow<'a>>,
    ) {
        if !visited.insert(entry.id.as_str()) {
            return;
        }
        let kids = children
            .get(&Some(entry.id.as_str()))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let is_folded = !kids.is_empty() && folded.contains(&entry.id);
        let matches_filter = entry_matches_tree_filter(entry, filter);
        let hay = format!(
            "{} {} {} {}",
            entry.role,
            entry.label,
            entry.label_tag.as_deref().unwrap_or_default(),
            entry.description
        );
        let matches_query = selector_query_matches(&hay, query);
        if matches_filter && matches_query {
            out.push(FlatTreeRow {
                choice: entry,
                connector_prefix: prefix,
                has_children: !kids.is_empty(),
                folded: is_folded,
            });
        }
        if is_folded {
            return;
        }
        let multi_branch = kids.len() > 1;
        for (idx, &kid) in kids.iter().enumerate() {
            let last = idx + 1 == kids.len();
            let (next_prefix, next_gutter) = if multi_branch {
                let conn = if last { "└─ " } else { "├─ " };
                let gutter = if last {
                    format!("{child_gutter}   ")
                } else {
                    format!("{child_gutter}│  ")
                };
                (format!("{child_gutter}{conn}"), gutter)
            } else {
                (child_gutter.clone(), child_gutter.clone())
            };
            walk(
                kid,
                next_prefix,
                next_gutter,
                children,
                folded,
                filter,
                query,
                visited,
                out,
            );
        }
    }

    let roots = children.get(&None).map(Vec::as_slice).unwrap_or(&[]);
    let multi_roots = roots.len() > 1;
    for (idx, &root) in roots.iter().enumerate() {
        let last = idx + 1 == roots.len();
        let (prefix, gutter) = if multi_roots {
            let conn = if last { "└─ " } else { "├─ " };
            let gutter = if last { "   " } else { "│  " };
            (conn.to_string(), gutter.to_string())
        } else {
            (String::new(), String::new())
        };
        walk(
            root,
            prefix,
            gutter,
            &children,
            folded,
            filter,
            query,
            &mut visited,
            &mut flat,
        );
    }
    flat
}

fn filtered_forks(app: &App) -> Vec<&SessionEntryChoice> {
    let query = &app.selector_state.query;
    app.fork_choices
        .iter()
        .filter(|choice| {
            let hay = format!("{} {}", choice.label, choice.description);
            selector_query_matches(&hay, query)
        })
        .collect()
}

fn filtered_login_providers(app: &App) -> Vec<&crate::commands::auth::AuthProviderInfo> {
    let query = &app.selector_state.query;
    app.login_providers
        .iter()
        .filter(|provider| selector_query_matches(&provider.id, query))
        .collect()
}

fn filtered_logout_providers(app: &App) -> Vec<&crate::commands::auth::AuthProviderInfo> {
    let query = &app.selector_state.query;
    app.logout_providers
        .iter()
        .filter(|provider| selector_query_matches(&provider.id, query))
        .collect()
}

fn filtered_setting_rows(app: &App) -> Vec<settings_view::SettingRowKind> {
    let query = &app.selector_state.query;
    settings_view::SettingRowKind::ALL
        .iter()
        .copied()
        .filter(|row| {
            let hay = format!(
                "{} {} {}",
                row.label(),
                row.description(),
                app.ui_settings.value_label(*row, &app.thinking)
            );
            selector_query_matches(&hay, query)
        })
        .collect()
}

fn filtered_themes(app: &App) -> Vec<&String> {
    let query = &app.selector_state.query;
    app.available_themes
        .iter()
        .filter(|name| selector_query_matches(name, query))
        .collect()
}

fn filtered_hotkeys(app: &App) -> Vec<(String, String)> {
    let query = &app.selector_state.query;
    app.keybindings
        .hotkey_rows()
        .into_iter()
        .filter(|(keys, desc)| selector_query_matches(&format!("{keys} {desc}"), query))
        .collect()
}

fn filtered_scoped_models(app: &App) -> Vec<(usize, &(String, String, bool))> {
    let query = &app.selector_state.query;
    app.scoped_models_picker
        .items
        .iter()
        .enumerate()
        .filter(|(_, (key, name, _))| selector_query_matches(&format!("{key} {name}"), query))
        .collect()
}

// ============================================================================
// Activation & Key Handling
// ============================================================================

pub(in crate::tui) fn activate_bottom_view_for_command(app: &mut App, input: &str) -> bool {
    match input {
        "/settings" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.selector_state.reset_transient();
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
            app.selector_state.reset_transient();
            let count = app.keybindings.hotkey_rows().len();
            app.push_bottom_view(BottomPaneView::Hotkeys);
            app.view_selection.get_mut().reconcile_len(count);
            app.status = "Keyboard shortcuts".to_string();
            true
        }
        "/scoped-models" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.selector_state.reset_transient();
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
            app.selector_state.reset_transient();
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
            app.selector_state.reset_transient();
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
            app.selector_state.reset_transient();
            app.selector_state.model_scope_all = app.ui_settings.enabled_models.is_none();
            app.push_bottom_view(BottomPaneView::Model);
            let items = filtered_models(app);
            let selected = items
                .iter()
                .position(|(_, model)| {
                    model.provider.as_str() == app.provider && model.id.as_str() == app.model
                })
                .unwrap_or_default();
            let count = items.len();
            app.view_selection.get_mut().reconcile_len(count);
            app.view_selection.get_mut().select(selected);
            app.status = "Select model".to_string();
            true
        }
        "/thinking" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            open_thinking_picker(app);
            true
        }
        "/resume" => {
            app.selector_state.reset_transient();
            app.selector_state.resume_all_folders = false;
            app.ensure_session_choices();
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.push_bottom_view(BottomPaneView::Resume);
            let rows = filtered_sessions(app);
            let selected = rows
                .iter()
                .position(|row| row.choice.current)
                .unwrap_or_default();
            let count = rows.len();
            app.view_selection.get_mut().reconcile_len(count);
            app.view_selection.get_mut().select(selected);
            app.status = "Resume a session".to_string();
            true
        }
        "/tree" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.selector_state.reset_transient();
            app.selector_state.tree_filter = app.ui_settings.tree_filter_mode;
            if app.tree_choices.is_empty() {
                app.status = "No entries in session".to_string();
                return true;
            }
            app.push_bottom_view(BottomPaneView::Tree);
            let rows = flattened_tree_rows(app);
            let selected = rows
                .iter()
                .position(|row| row.choice.current)
                .unwrap_or_else(|| rows.len().saturating_sub(1));
            let count = rows.len();
            app.view_selection.get_mut().reconcile_len(count);
            app.view_selection.get_mut().select(selected);
            app.status = "Navigate session tree".to_string();
            true
        }
        "/fork" => {
            app.input.clear();
            app.command_palette.get_mut().reset();
            app.selector_state.reset_transient();
            if app.fork_choices.is_empty() {
                app.status = "No messages to fork from".to_string();
                return true;
            }
            app.push_bottom_view(BottomPaneView::Fork);
            let len = app.fork_choices.len();
            app.view_selection.get_mut().reconcile_len(len);
            app.view_selection.get_mut().select(len.saturating_sub(1));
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

    // 0. Inline `/login` dialog handles all its own keys (Esc/Ctrl+C cancels background task).
    if view == BottomPaneView::LoginDialog {
        if let Some(dialog) = app.login_dialog.as_mut() {
            match dialog.handle_key(key, clipboard) {
                super::login_dialog::LoginKeyOutcome::Consumed => {}
                super::login_dialog::LoginKeyOutcome::Cancelled => {
                    app.login_dialog = None;
                    app.pop_bottom_view();
                    app.status = "Login cancelled".to_string();
                }
            }
        } else {
            app.pop_bottom_view();
        }
        return true;
    }

    // 0b. Generic Ratatui `TuiOverlay` launched by any plugin via `TuiOverlayLauncher`.
    if view == BottomPaneView::PluginOverlay {
        let Some(mut overlay) = app.plugin_overlay.take() else {
            app.pop_bottom_view();
            return true;
        };
        if app
            .plugin_overlay_signal
            .as_ref()
            .is_some_and(pi_core::AbortSignal::is_aborted)
        {
            overlay.cancel();
            app.plugin_overlay_signal = None;
            app.last_plugin_bottom_pane_area.set(Rect::default());
            app.pop_bottom_view();
            app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
            return true;
        }
        let mut needs_reload = false;
        if let Some(tui_key) = super::ratatui_host::to_tui_key_event(key) {
            match overlay.handle_key(tui_key) {
                pi_plugin::ratatui::ErasedOverlayUpdate::Ignored => {
                    app.plugin_overlay = Some(overlay);
                }
                pi_plugin::ratatui::ErasedOverlayUpdate::Handled => {
                    app.plugin_overlay = Some(overlay);
                    app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
                }
                pi_plugin::ratatui::ErasedOverlayUpdate::Effect(effect) => {
                    let aborted = app
                        .plugin_overlay_signal
                        .as_ref()
                        .is_some_and(pi_core::AbortSignal::is_aborted);
                    if aborted {
                        drop(overlay);
                        app.plugin_overlay_signal = None;
                        app.last_plugin_bottom_pane_area.set(Rect::default());
                        app.pop_bottom_view();
                    } else {
                        app.plugin_overlay = Some(overlay);
                    }
                    needs_reload = super::ratatui_host::execute_tui_effect(
                        effect,
                        app,
                        Some(clipboard),
                        Some(session),
                    );
                    app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
                }
                pi_plugin::ratatui::ErasedOverlayUpdate::Closed { effect } => {
                    drop(overlay);
                    app.plugin_overlay_signal = None;
                    app.last_plugin_bottom_pane_area.set(Rect::default());
                    app.pop_bottom_view();
                    needs_reload = super::ratatui_host::execute_tui_effect(
                        effect,
                        app,
                        Some(clipboard),
                        Some(session),
                    );
                    app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
                }
            }
        } else {
            app.plugin_overlay = Some(overlay);
        }
        if needs_reload {
            super::ratatui_host::spawn_tui_reload(app, session, session_handle, sender);
        }
        return true;
    }

    // 1. Handle inline text-editing sub-modes (`/resume` rename, `/tree` label edit) first.
    if view == BottomPaneView::Resume
        && let Some((path, mut draft)) = app.selector_state.resume_renaming.take()
    {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                app.status = "Rename cancelled".to_string();
            }
            (KeyCode::Enter, _) => {
                let trimmed = draft.trim().to_string();
                let next_name = (!trimmed.is_empty()).then_some(trimmed);
                match rename_session_file(&path, next_name) {
                    Ok(()) => {
                        app.refresh_session_choices(app.selector_state.resume_all_folders);
                        app.status = "Session renamed".to_string();
                    }
                    Err(error) => app.status = format!("Rename failed: {error}"),
                }
            }
            (KeyCode::Backspace, _) => {
                draft.pop();
                app.selector_state.resume_renaming = Some((path, draft));
            }
            (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                draft.clear();
                app.selector_state.resume_renaming = Some((path, draft));
            }
            (KeyCode::Char(c), m)
                if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
            {
                draft.push(c);
                app.selector_state.resume_renaming = Some((path, draft));
            }
            _ => {
                app.selector_state.resume_renaming = Some((path, draft));
            }
        }
        return true;
    }

    if view == BottomPaneView::Tree
        && let Some((entry_id, mut draft)) = app.selector_state.tree_editing_label.take()
    {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                app.status = "Label edit cancelled".to_string();
            }
            (KeyCode::Enter, _) => {
                let trimmed = draft.trim().to_string();
                let next_label = (!trimmed.is_empty()).then_some(trimmed);
                match session.set_label(&entry_id, next_label) {
                    Ok(()) => {
                        let (tree, forks) = session_entry_choices(session);
                        app.tree_choices = tree;
                        app.fork_choices = forks;
                        app.status = "Updated entry label".to_string();
                    }
                    Err(error) => app.status = format!("Label update failed: {error}"),
                }
            }
            (KeyCode::Backspace, _) => {
                draft.pop();
                app.selector_state.tree_editing_label = Some((entry_id, draft));
            }
            (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                draft.clear();
                app.selector_state.tree_editing_label = Some((entry_id, draft));
            }
            (KeyCode::Char(c), m)
                if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
            {
                draft.push(c);
                app.selector_state.tree_editing_label = Some((entry_id, draft));
            }
            _ => {
                app.selector_state.tree_editing_label = Some((entry_id, draft));
            }
        }
        return true;
    }

    // 2. Inline `/trust` selector (supports j/k vim navigation, Enter confirm, Esc cancel).
    if view == BottomPaneView::Trust {
        let Some(mut prompt) = app.trust_prompt.take() else {
            app.pop_bottom_view();
            return true;
        };
        let mut keep_open = true;
        match (key.code, key.modifiers) {
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                prompt.selected = prompt.selected.saturating_sub(1);
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                if prompt.selected + 1 < prompt.options.len() {
                    prompt.selected += 1;
                }
            }
            (KeyCode::Enter, _) => {
                keep_open = false;
                if let Some(option) = prompt.options.get(prompt.selected).cloned() {
                    if let Some(response) = prompt.response.take() {
                        let _ = response.send(Some(prompt.selected));
                        app.status = "Applying project trust…".to_string();
                    } else {
                        match project_trust.apply_option(&prompt.cwd, &option) {
                            Ok(trusted) => {
                                app.ui_settings.project_trusted = trusted;
                                app.status = "Project trust saved · restart to apply".to_string();
                            }
                            Err(error) => {
                                app.status = format!("Project trust error: {error}");
                            }
                        }
                    }
                }
            }
            (KeyCode::Esc, _) => {
                keep_open = false;
                if let Some(response) = prompt.response.take() {
                    let _ = response.send(None);
                }
                app.status = "Project trust unchanged".to_string();
            }
            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                keep_open = false;
                if let Some(response) = prompt.response.take() {
                    let _ = response.send(None);
                }
                app.status = "Project trust unchanged".to_string();
            }
            _ => {}
        }
        if keep_open {
            app.trust_prompt = Some(prompt);
        } else {
            app.pop_bottom_view();
        }
        return true;
    }

    let item_count = view.item_count(app);
    app.view_selection.get_mut().reconcile_len(item_count);

    // 3. `/resume` delete confirmation mode
    if view == BottomPaneView::Resume
        && let Some(target_path) = app.selector_state.resume_confirm_delete.clone()
    {
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => {
                app.selector_state.resume_confirm_delete = None;
                match delete_session_file(&target_path) {
                    Ok(()) => {
                        app.refresh_session_choices(app.selector_state.resume_all_folders);
                        let count = filtered_sessions(app).len();
                        app.view_selection.get_mut().reconcile_len(count);
                        app.status = "Session deleted".to_string();
                    }
                    Err(error) => app.status = format!("Delete failed: {error}"),
                }
            }
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                app.selector_state.resume_confirm_delete = None;
                app.status = "Delete cancelled".to_string();
            }
            _ => {}
        }
        return true;
    }

    // 4. View-specific hotkeys (before generic search input capture)
    match (view, key.code, key.modifiers) {
        (BottomPaneView::Model, KeyCode::Tab, _) => {
            app.selector_state.model_scope_all = !app.selector_state.model_scope_all;
            let count = filtered_models(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Model, KeyCode::Char('s'), m) if m.contains(KeyModifiers::CONTROL) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            if let Some((_, model)) = filtered_models(app).get(selected) {
                let provider = model.provider.to_string();
                let id = model.id.to_string();
                app.persist_ui_setting(pi_settings::UiSettingUpdate::DefaultModel {
                    provider: provider.clone(),
                    model: id.clone(),
                });
                app.status = format!("Default model saved: {provider}/{id}");
            }
            return true;
        }
        (BottomPaneView::Resume, KeyCode::Tab, _) => {
            app.selector_state.resume_all_folders = !app.selector_state.resume_all_folders;
            app.refresh_session_choices(app.selector_state.resume_all_folders);
            let count = filtered_sessions(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Resume, KeyCode::Char('s'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.resume_sort = app.selector_state.resume_sort.next();
            let count = filtered_sessions(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Resume, KeyCode::Char('n'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.resume_named_only = !app.selector_state.resume_named_only;
            let count = filtered_sessions(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Resume, KeyCode::Char('p'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.resume_show_path = !app.selector_state.resume_show_path;
            return true;
        }
        (BottomPaneView::Resume, KeyCode::Char('r'), m) if m.contains(KeyModifiers::CONTROL) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            if let Some(row) = filtered_sessions(app).get(selected) {
                let path = row.choice.path.clone();
                let initial = row.choice.name.clone().unwrap_or_default();
                app.selector_state.resume_renaming = Some((path, initial));
            }
            return true;
        }
        (BottomPaneView::Resume, KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            if let Some(row) = filtered_sessions(app).get(selected) {
                if row.choice.current {
                    app.status = "Cannot delete the active session".to_string();
                } else {
                    app.selector_state.resume_confirm_delete = Some(row.choice.path.clone());
                }
            }
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Tab, _) => {
            app.selector_state.tree_filter = match app.selector_state.tree_filter {
                TreeFilterModeSetting::Default => TreeFilterModeSetting::NoTools,
                TreeFilterModeSetting::NoTools => TreeFilterModeSetting::UserOnly,
                TreeFilterModeSetting::UserOnly => TreeFilterModeSetting::LabeledOnly,
                TreeFilterModeSetting::LabeledOnly => TreeFilterModeSetting::All,
                TreeFilterModeSetting::All => TreeFilterModeSetting::Default,
            };
            let count = flattened_tree_rows(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.tree_filter = TreeFilterModeSetting::Default;
            let count = flattened_tree_rows(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Char('t'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.tree_filter = TreeFilterModeSetting::NoTools;
            let count = flattened_tree_rows(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.tree_filter = TreeFilterModeSetting::UserOnly;
            let count = flattened_tree_rows(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Char('l'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.tree_filter = TreeFilterModeSetting::LabeledOnly;
            let count = flattened_tree_rows(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Char('a'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.selector_state.tree_filter = TreeFilterModeSetting::All;
            let count = flattened_tree_rows(app).len();
            app.view_selection.get_mut().reconcile_len(count);
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Char('l'), KeyModifiers::NONE)
            if app.selector_state.query.is_empty() =>
        {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            if let Some(row) = flattened_tree_rows(app).get(selected) {
                let id = row.choice.id.clone();
                let initial = row.choice.label_tag.clone().unwrap_or_default();
                app.selector_state.tree_editing_label = Some((id, initial));
            }
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Char(' '), _) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            let toggle_id = flattened_tree_rows(app)
                .get(selected)
                .filter(|row| row.has_children)
                .map(|row| row.choice.id.clone());
            if let Some(id) = toggle_id {
                if !app.selector_state.tree_folded.remove(&id) {
                    app.selector_state.tree_folded.insert(id);
                }
                let count = flattened_tree_rows(app).len();
                app.view_selection.get_mut().reconcile_len(count);
            }
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Left, _) => {
            app.selector_state.tree_h_scroll = app.selector_state.tree_h_scroll.saturating_sub(4);
            return true;
        }
        (BottomPaneView::Tree, KeyCode::Right, _) => {
            app.selector_state.tree_h_scroll = app.selector_state.tree_h_scroll.saturating_add(4);
            return true;
        }
        (BottomPaneView::ScopedModels, KeyCode::Up, m) if m.contains(KeyModifiers::ALT) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            let orig_idx = filtered_scoped_models(app)
                .get(selected)
                .map(|(idx, _)| *idx);
            if let Some(idx) = orig_idx
                && app.scoped_models_picker.move_item(idx, -1).is_some()
            {
                app.view_selection.get_mut().previous();
            }
            return true;
        }
        (BottomPaneView::ScopedModels, KeyCode::Down, m) if m.contains(KeyModifiers::ALT) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            let orig_idx = filtered_scoped_models(app)
                .get(selected)
                .map(|(idx, _)| *idx);
            if let Some(idx) = orig_idx
                && app.scoped_models_picker.move_item(idx, 1).is_some()
            {
                app.view_selection.get_mut().next();
            }
            return true;
        }
        (BottomPaneView::ScopedModels, KeyCode::Char('p'), m)
            if m.contains(KeyModifiers::CONTROL) =>
        {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            let orig_idx = filtered_scoped_models(app)
                .get(selected)
                .map(|(idx, _)| *idx);
            if let Some(idx) = orig_idx {
                app.scoped_models_picker.toggle_provider_at(idx);
            }
            return true;
        }
        (BottomPaneView::ScopedModels, KeyCode::Char('a'), m)
            if m.contains(KeyModifiers::CONTROL) =>
        {
            app.scoped_models_picker.set_all(true);
            return true;
        }
        (BottomPaneView::ScopedModels, KeyCode::Char('x'), m)
            if m.contains(KeyModifiers::CONTROL) =>
        {
            app.scoped_models_picker.set_all(false);
            return true;
        }
        (BottomPaneView::ScopedModels, KeyCode::Char('s'), m)
            if m.contains(KeyModifiers::CONTROL) =>
        {
            let selected_keys = app.scoped_models_picker.selected_keys();
            app.ui_settings.enabled_models = selected_keys.clone();
            app.scoped_models_picker.dirty = false;
            app.persist_ui_setting(pi_settings::UiSettingUpdate::EnabledModels(selected_keys));
            app.pop_bottom_view();
            app.selector_state.reset_transient();
            app.status = "Saved scoped models".to_string();
            return true;
        }
        (BottomPaneView::ScopedModels, KeyCode::Char(' '), _)
        | (BottomPaneView::ScopedModels, KeyCode::Enter, _) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            let orig_idx = filtered_scoped_models(app)
                .get(selected)
                .map(|(idx, _)| *idx);
            if let Some(idx) = orig_idx {
                app.scoped_models_picker.toggle(idx);
            }
            return true;
        }
        _ => {}
    }

    // 5. Generic navigation, search input, confirm, and cancel
    match (key.code, key.modifiers) {
        (KeyCode::Up, _) => {
            app.view_selection.get_mut().previous();
            if view == BottomPaneView::Theme {
                preview_selected_theme(app);
            }
        }
        (KeyCode::Down, _) => {
            app.view_selection.get_mut().next();
            if view == BottomPaneView::Theme {
                preview_selected_theme(app);
            }
        }
        (KeyCode::Backspace, _) if supports_search(view) => {
            app.selector_state.query.pop();
            let count = view.item_count(app);
            app.view_selection.get_mut().reconcile_len(count);
            if view == BottomPaneView::Theme {
                preview_selected_theme(app);
            }
        }
        (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) && supports_search(view) => {
            app.selector_state.query.clear();
            let count = view.item_count(app);
            app.view_selection.get_mut().reconcile_len(count);
            if view == BottomPaneView::Theme {
                preview_selected_theme(app);
            }
        }
        (KeyCode::Esc, _) => {
            if supports_search(view) && !app.selector_state.query.is_empty() {
                app.selector_state.query.clear();
                let count = view.item_count(app);
                app.view_selection.get_mut().reconcile_len(count);
                return true;
            }
            if view == BottomPaneView::Theme
                && let Some(backup) = app.theme_preview_backup.take()
            {
                app.set_theme_by_name(&backup, app.appearance.get());
            }
            app.pop_bottom_view();
            app.selector_state.reset_transient();
            app.status = "Ready".to_string();
        }
        (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
            if view == BottomPaneView::Theme
                && let Some(backup) = app.theme_preview_backup.take()
            {
                app.set_theme_by_name(&backup, app.appearance.get());
            }
            app.pop_bottom_view();
            app.selector_state.reset_transient();
            app.status = "Ready".to_string();
        }
        (KeyCode::Enter, _) => {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            match view {
                BottomPaneView::Settings => {
                    if let Some(&row) = filtered_setting_rows(app).get(selected) {
                        apply_setting_row(app, row);
                    }
                    return true;
                }
                BottomPaneView::Theme => {
                    if let Some(name) = filtered_themes(app).get(selected).map(|s| (*s).clone()) {
                        app.theme_preview_backup = None;
                        app.set_theme_by_name(&name, app.appearance.get());
                        let persisted = (name != theme::SYSTEM_THEME_NAME).then(|| name.clone());
                        app.persist_ui_setting(pi_settings::UiSettingUpdate::Theme(persisted));
                        app.pop_bottom_view();
                        app.selector_state.reset_transient();
                        app.status = format!("Theme: {name}");
                    }
                    return true;
                }
                BottomPaneView::Hotkeys => {
                    app.pop_bottom_view();
                    app.selector_state.reset_transient();
                    app.status = "Ready".to_string();
                    return true;
                }
                _ => {}
            }
            let command = match view {
                BottomPaneView::Model => filtered_models(app)
                    .get(selected)
                    .map(|(_, model)| format!("/model {}/{}", model.provider, model.id)),
                BottomPaneView::Thinking => app
                    .thinking_choices()
                    .get(selected)
                    .map(|choice| format!("/thinking {}", choice.level.as_str())),
                BottomPaneView::Resume => filtered_sessions(app)
                    .get(selected)
                    .map(|row| format!("/resume {}", row.choice.path.display())),
                BottomPaneView::Tree => flattened_tree_rows(app)
                    .get(selected)
                    .map(|row| format!("/tree {}", row.choice.id)),
                BottomPaneView::Fork => filtered_forks(app)
                    .get(selected)
                    .map(|choice| format!("/fork {}", choice.id)),
                BottomPaneView::Login => filtered_login_providers(app)
                    .get(selected)
                    .map(|provider| format!("/login {}", provider.id)),
                BottomPaneView::Logout => filtered_logout_providers(app)
                    .get(selected)
                    .map(|provider| format!("/logout {}", provider.id)),
                BottomPaneView::Settings
                | BottomPaneView::Theme
                | BottomPaneView::Hotkeys
                | BottomPaneView::ScopedModels
                | BottomPaneView::Trust
                | BottomPaneView::LoginDialog
                | BottomPaneView::PluginOverlay => None,
            };
            if let Some(command) = command {
                app.pop_bottom_view();
                app.selector_state.reset_transient();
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
        (KeyCode::Char(' '), KeyModifiers::NONE)
            if matches!(view, BottomPaneView::Settings) && app.selector_state.query.is_empty() =>
        {
            let selected = app.view_selection.borrow().selected().unwrap_or_default();
            if let Some(&row) = filtered_setting_rows(app).get(selected) {
                apply_setting_row(app, row);
            }
        }
        (KeyCode::Char(c), m)
            if supports_search(view)
                && !m.contains(KeyModifiers::CONTROL)
                && !m.contains(KeyModifiers::ALT) =>
        {
            app.selector_state.query.push(c);
            let count = view.item_count(app);
            app.view_selection.get_mut().reconcile_len(count);
            app.view_selection.get_mut().select(0);
            if view == BottomPaneView::Theme {
                preview_selected_theme(app);
            }
        }
        _ => {}
    }
    true
}

fn apply_setting_row(app: &mut App, row: settings_view::SettingRowKind) {
    match row {
        settings_view::SettingRowKind::Theme => open_theme_picker(app),
        settings_view::SettingRowKind::ThinkingLevel => open_thinking_picker(app),
        _ => {
            if let Some(update) = app.ui_settings.cycle_row(row) {
                if row == settings_view::SettingRowKind::HideThinking {
                    app.hide_thinking_block = app.ui_settings.hide_thinking_block;
                }
                if row == settings_view::SettingRowKind::ShowImages {
                    app.extension_surface
                        .set_images_enabled(app.ui_settings.show_images);
                }
                if row == settings_view::SettingRowKind::TuiMode {
                    app.fullscreen = matches!(
                        app.ui_settings.tui_mode,
                        pi_settings::TuiModeSetting::Fullscreen
                    );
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

fn preview_selected_theme(app: &mut App) {
    let selected = app.view_selection.borrow().selected().unwrap_or_default();
    if let Some(name) = filtered_themes(app).get(selected).map(|s| (*s).clone()) {
        app.set_theme_by_name(&name, app.appearance.get());
    }
}

pub(in crate::tui) fn open_theme_picker(app: &mut App) {
    app.refresh_available_themes();
    app.selector_state.reset_transient();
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
    app.selector_state.reset_transient();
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

// ============================================================================
// Rendering (`DynamicBorder` + Search + Arrow / Chevron-SelectedBg Rows)
// ============================================================================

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
    let active_theme = app.active_theme(palette.terminal_appearance);
    let width = usize::from(area.width.max(1));
    if view == BottomPaneView::LoginDialog {
        if let Some(dialog) = &app.login_dialog {
            let (lines, link_rect) = dialog.render(area, app.animation_frame, &active_theme);
            if let Some((url, rect)) = link_rect
                && super::terminal::supports_osc8_hyperlinks()
            {
                app.extension_surface.record_link(&url, rect);
            }
            frame.render_widget(Paragraph::new(lines), area);
        }
        return;
    }
    if view == BottomPaneView::PluginOverlay {
        if let Some(overlay) = &app.plugin_overlay {
            app.last_plugin_bottom_pane_area.set(area);
            let appearance = palette.terminal_appearance;
            let md_app = app.effective_markdown_appearance(appearance);
            let host =
                super::ratatui_host::CliTuiHost::new(app, &active_theme, appearance, md_app, None);
            overlay.render(area, frame.buffer_mut(), &host);
        }
        return;
    }
    let lines = match view {
        BottomPaneView::Trust => render_trust_selector(app, area, &active_theme),
        BottomPaneView::Tree => render_tree_selector(app, area, &active_theme),
        BottomPaneView::Resume => render_resume_selector(app, area, &active_theme),
        BottomPaneView::Model => render_model_selector(app, area, &active_theme),
        BottomPaneView::Settings => render_settings_selector(app, area, &active_theme),
        BottomPaneView::ScopedModels => render_scoped_models_selector(app, area, &active_theme),
        _ => render_standard_selector(app, view, area, width, &active_theme),
    };
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_trust_selector(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let width = usize::from(area.width.max(1));
    let border = dynamic_border_line(area.width, FgToken::Border, theme);
    let mut lines = vec![border.clone()];
    if let Some(prompt) = &app.trust_prompt {
        let accent = theme.fg(FgToken::Accent);
        let muted = theme.fg(FgToken::Muted);
        let text = theme.fg(FgToken::Text);
        lines.push(Line::from(Span::styled(
            " Project trust",
            accent.add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            format!(" {}", compact_path(&prompt.cwd.to_string_lossy())),
            muted,
        )));
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(
                " Current session: {}",
                if app.ui_settings.project_trusted {
                    "trusted"
                } else {
                    "untrusted"
                }
            ),
            muted,
        )));
        lines.push(Line::default());
        for (idx, option) in prompt.options.iter().enumerate() {
            let selected = idx == prompt.selected.min(prompt.options.len().saturating_sub(1));
            let prefix = if selected { " → " } else { "   " };
            lines.push(Line::from(vec![
                Span::styled(prefix, if selected { accent } else { text }),
                Span::styled(
                    truncate_end(&option.label, width.saturating_sub(4)),
                    if selected { accent } else { text },
                ),
            ]));
        }
        lines.push(Line::default());
        lines.push(key_hints_line(
            &[("↑↓/jk", "navigate"), ("enter", "save"), ("esc", "cancel")],
            theme,
        ));
    }
    lines.push(border);
    lines
}

fn render_model_selector(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let width = usize::from(area.width.max(1));
    let border = dynamic_border_line(area.width, FgToken::Border, theme);
    let items = filtered_models(app);
    let mut selection = app.view_selection.borrow_mut();
    selection.reconcile_len(items.len());
    let selected = selection.selected().unwrap_or_default();
    drop(selection);

    let mut lines = vec![border.clone()];
    let scope_line = if app.ui_settings.enabled_models.is_some() {
        let (all_st, scoped_st) = if app.selector_state.model_scope_all {
            (theme.fg(FgToken::Accent), theme.fg(FgToken::Muted))
        } else {
            (theme.fg(FgToken::Muted), theme.fg(FgToken::Accent))
        };
        Line::from(vec![
            Span::styled(" Scope: ", theme.fg(FgToken::Muted)),
            Span::styled("all", all_st),
            Span::styled(" | ", theme.fg(FgToken::Muted)),
            Span::styled("scoped", scoped_st),
            Span::styled("  (tab to toggle)", theme.fg(FgToken::Dim)),
        ])
    } else {
        Line::from(Span::styled(
            " Select model (type to filter)",
            theme.fg(FgToken::Muted),
        ))
    };
    lines.push(scope_line);
    lines.push(search_input_line(
        &app.selector_state.query,
        "Search models...",
        width,
        theme,
    ));

    let list_budget = usize::from(area.height.saturating_sub(7)).clamp(1, 10);
    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching models",
            theme.fg(FgToken::Muted),
        )));
    } else {
        let (start, end) = centered_window(selected, items.len(), list_budget);
        let primary_w = width.saturating_sub(24).clamp(18, 42);
        for (idx, (_, model)) in items.iter().enumerate().take(end).skip(start) {
            let is_current =
                model.provider.as_str() == app.provider && model.id.as_str() == app.model;
            let key = format!("{}/{}", model.provider, model.id);
            let right = if model.reasoning {
                format!("{} · reasoning", model.name)
            } else {
                model.name.clone()
            };
            lines.push(arrow_select_row(
                idx == selected,
                is_current.then_some("✓ "),
                &key,
                &right,
                primary_w,
                width,
                theme,
            ));
        }
        if items.len() > list_budget {
            lines.push(scroll_counter_line(selected, items.len(), theme));
        }
        if let Some((_, model)) = items.get(selected) {
            lines.push(Line::from(vec![
                Span::styled(" Model Name: ", theme.fg(FgToken::Muted)),
                Span::styled(
                    truncate_end(&model.name, width.saturating_sub(14)),
                    theme.fg(FgToken::Text),
                ),
            ]));
        }
    }
    lines.push(key_hints_line(
        &[
            ("enter", "select"),
            ("ctrl+s", "set default"),
            ("tab", "scope"),
            ("esc", "cancel"),
        ],
        theme,
    ));
    lines.push(border);
    lines
}

fn render_resume_selector(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let width = usize::from(area.width.max(1));
    let border = dynamic_border_line(area.width, FgToken::Accent, theme);
    let rows = filtered_sessions(app);
    let mut selection = app.view_selection.borrow_mut();
    selection.reconcile_len(rows.len());
    let selected = selection.selected().unwrap_or_default();
    drop(selection);

    let mut lines = vec![border.clone()];
    let scope_label = match app.active_workspace_preset.as_deref() {
        Some(preset) => format!("Workspace: {preset}"),
        None => "Current Folder".to_string(),
    };
    let title = if app.selector_state.resume_all_folders {
        "Resume Session (All)".to_string()
    } else {
        format!("Resume Session ({scope_label})")
    };
    let scope_spans = if app.selector_state.resume_all_folders {
        vec![
            Span::styled(format!("○ {scope_label} | "), theme.fg(FgToken::Muted)),
            Span::styled("◉ All", theme.fg(FgToken::Accent)),
        ]
    } else {
        vec![
            Span::styled(format!("◉ {scope_label}"), theme.fg(FgToken::Accent)),
            Span::styled(" | ○ All", theme.fg(FgToken::Muted)),
        ]
    };
    let mut header = vec![Span::styled(
        format!(" {title}  "),
        theme.fg(FgToken::Text).add_modifier(Modifier::BOLD),
    )];
    header.extend(scope_spans);
    header.push(Span::styled("  Name: ", theme.fg(FgToken::Muted)));
    header.push(Span::styled(
        if app.selector_state.resume_named_only {
            "Named"
        } else {
            "All"
        },
        theme.fg(FgToken::Accent),
    ));
    header.push(Span::styled("  Sort: ", theme.fg(FgToken::Muted)));
    header.push(Span::styled(
        app.selector_state.resume_sort.label(),
        theme.fg(FgToken::Accent),
    ));
    lines.push(Line::from(header));

    if let Some((_, draft)) = &app.selector_state.resume_renaming {
        lines.push(search_input_line(
            draft,
            "New session name...",
            width,
            theme,
        ));
    } else if app.selector_state.resume_confirm_delete.is_some() {
        lines.push(Line::from(Span::styled(
            " Delete session? enter confirm · esc cancel",
            theme.fg(FgToken::Error),
        )));
    } else {
        lines.push(search_input_line(
            &app.selector_state.query,
            "Search sessions (re:regex or \"phrase\")...",
            width,
            theme,
        ));
    }

    let now_ms = unix_time_ms();
    let list_budget = usize::from(area.height.saturating_sub(7)).clamp(1, 10);
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching sessions",
            theme.fg(FgToken::Muted),
        )));
    } else {
        let (start, end) = centered_window(selected, rows.len(), list_budget);
        for (idx, row) in rows.iter().enumerate().take(end).skip(start) {
            let is_selected = idx == selected;
            let choice = row.choice;
            let name_display = choice.name.as_deref().unwrap_or(&choice.first_message);
            let current_suffix = if choice.current { " (current)" } else { "" };
            let age = format_session_age(choice.modified_at_ms, now_ms);
            let meta =
                if app.selector_state.resume_all_folders || app.selector_state.resume_show_path {
                    let location = compact_path(&choice.cwd.to_string_lossy());
                    match choice.workspace_preset.as_deref() {
                        Some(preset) => format!(
                            "[{preset}] {location} · {}m · {}",
                            choice.message_count, age
                        ),
                        None => format!("{location} · {}m · {}", choice.message_count, age),
                    }
                } else {
                    format!("{} msgs · {}", choice.message_count, age)
                };
            let meta_w = UnicodeWidthStr::width(meta.as_str());
            let prefix_w = UnicodeWidthStr::width(row.prefix.as_str());
            let label_budget = width.saturating_sub(4 + prefix_w + meta_w).max(8);
            let title_text = truncate_end(&format!("{name_display}{current_suffix}"), label_budget);
            let pad = width.saturating_sub(
                2 + prefix_w + UnicodeWidthStr::width(title_text.as_str()) + meta_w,
            );
            let mut body = Vec::new();
            if !row.prefix.is_empty() {
                body.push(Span::styled(row.prefix.clone(), theme.fg(FgToken::Muted)));
            }
            body.push(Span::styled(title_text, theme.fg(FgToken::Text)));
            if pad > 0 {
                body.push(Span::raw(" ".repeat(pad)));
            }
            body.push(Span::styled(meta, theme.fg(FgToken::Dim)));
            lines.push(chevron_highlight_row(is_selected, body, width, theme));
        }
        if rows.len() > list_budget {
            lines.push(scroll_counter_line(selected, rows.len(), theme));
        }
    }
    lines.push(key_hints_line(
        &[
            ("enter", "resume"),
            ("tab", "scope"),
            ("ctrl+s", "sort"),
            ("ctrl+n", "named"),
            ("ctrl+r", "rename"),
            ("ctrl+d", "delete"),
            ("esc", "cancel"),
        ],
        theme,
    ));
    lines.push(border);
    lines
}

fn render_tree_selector(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let width = usize::from(area.width.max(1));
    let border = dynamic_border_line(area.width, FgToken::Border, theme);
    let rows = flattened_tree_rows(app);
    let mut selection = app.view_selection.borrow_mut();
    selection.reconcile_len(rows.len());
    let selected = selection.selected().unwrap_or_default();
    drop(selection);

    let mut lines = vec![border.clone()];
    let filter_label = app.selector_state.tree_filter.as_str();
    lines.push(Line::from(vec![
        Span::styled(
            " Session Tree  ",
            theme.fg(FgToken::Text).add_modifier(Modifier::BOLD),
        ),
        Span::styled("Filter: ", theme.fg(FgToken::Muted)),
        Span::styled(filter_label, theme.fg(FgToken::Accent)),
        Span::styled(
            format!("  ({} entries)", rows.len()),
            theme.fg(FgToken::Dim),
        ),
    ]));
    if let Some((_, draft)) = &app.selector_state.tree_editing_label {
        lines.push(search_input_line(
            draft,
            "Enter label (empty clears)...",
            width,
            theme,
        ));
    } else {
        lines.push(search_input_line(
            &app.selector_state.query,
            "Type to search...",
            width,
            theme,
        ));
    }
    lines.push(border.clone());

    let list_budget = usize::from(area.height.saturating_sub(7)).clamp(1, 20);
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching entries",
            theme.fg(FgToken::Muted),
        )));
    } else {
        let (start, end) = centered_window(selected, rows.len(), list_budget);
        let h_scroll = app.selector_state.tree_h_scroll;
        for (idx, row) in rows.iter().enumerate().take(end).skip(start) {
            let is_selected = idx == selected;
            let entry = row.choice;
            let active_dot = if entry.is_active_path { "• " } else { "  " };
            let fold_glyph = if row.has_children {
                if row.folded { "⊞ " } else { "⊟ " }
            } else {
                ""
            };
            let (role_label, role_style) = match entry.role.as_str() {
                "user" => ("user: ", theme.fg(FgToken::Accent)),
                "assistant" => ("assistant: ", theme.fg(FgToken::Success)),
                "tool" => ("tool: ", theme.fg(FgToken::Muted)),
                "compaction" => ("[compaction] ", theme.fg(FgToken::CustomMessageLabel)),
                "branch" => ("[branch] ", theme.fg(FgToken::CustomMessageLabel)),
                _ => ("", theme.fg(FgToken::Muted)),
            };
            let mut body_spans = Vec::new();
            let prefix_text = format!("{}{}{}", row.connector_prefix, active_dot, fold_glyph);
            let trimmed_prefix = skip_display_cols(&prefix_text, h_scroll);
            let consumed_prefix = UnicodeWidthStr::width(prefix_text.as_str())
                .saturating_sub(UnicodeWidthStr::width(trimmed_prefix.as_str()));
            let mut remaining_skip = h_scroll.saturating_sub(consumed_prefix);

            if !trimmed_prefix.is_empty() {
                body_spans.push(Span::styled(
                    trimmed_prefix,
                    if entry.is_active_path {
                        theme.fg(FgToken::Accent)
                    } else {
                        theme.fg(FgToken::Muted)
                    },
                ));
            }
            if let Some(tag) = &entry.label_tag {
                let tag_text = format!("[{tag}] ");
                let shown = skip_display_cols(&tag_text, remaining_skip);
                let consumed = UnicodeWidthStr::width(tag_text.as_str())
                    .saturating_sub(UnicodeWidthStr::width(shown.as_str()));
                remaining_skip = remaining_skip.saturating_sub(consumed);
                if !shown.is_empty() {
                    body_spans.push(Span::styled(shown, theme.fg(FgToken::Warning)));
                }
            }
            if !role_label.is_empty() {
                let shown = skip_display_cols(role_label, remaining_skip);
                let consumed = UnicodeWidthStr::width(role_label)
                    .saturating_sub(UnicodeWidthStr::width(shown.as_str()));
                remaining_skip = remaining_skip.saturating_sub(consumed);
                if !shown.is_empty() {
                    body_spans.push(Span::styled(shown, role_style));
                }
            }
            let flat_label = entry.label.replace('\n', " ");
            let shown_label = skip_display_cols(&flat_label, remaining_skip);
            let used_w: usize = body_spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let avail = width.saturating_sub(2 + used_w);
            body_spans.push(Span::styled(
                truncate_end(&shown_label, avail),
                theme.fg(FgToken::Text),
            ));
            lines.push(chevron_highlight_row(is_selected, body_spans, width, theme));
        }
        if rows.len() > list_budget {
            lines.push(scroll_counter_line(selected, rows.len(), theme));
        }
    }
    lines.push(key_hints_line(
        &[
            ("enter", "jump"),
            ("tab", "filter"),
            ("space", "fold"),
            ("l", "label"),
            ("←→", "pan"),
            ("esc", "cancel"),
        ],
        theme,
    ));
    lines.push(border);
    lines
}

fn skip_display_cols(text: &str, skip_cols: usize) -> String {
    if skip_cols == 0 {
        return text.to_string();
    }
    let mut skipped = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if skipped < skip_cols {
            skipped += w;
            continue;
        }
        out.push(ch);
    }
    out
}

fn render_settings_selector(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let width = usize::from(area.width.max(1));
    let border = dynamic_border_line(area.width, FgToken::Border, theme);
    let rows = filtered_setting_rows(app);
    let mut selection = app.view_selection.borrow_mut();
    selection.reconcile_len(rows.len());
    let selected = selection.selected().unwrap_or_default();
    drop(selection);

    let mut lines = vec![border.clone()];
    lines.push(search_input_line(
        &app.selector_state.query,
        "Search settings...",
        width,
        theme,
    ));
    let list_budget = usize::from(area.height.saturating_sub(7)).clamp(1, 10);
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching settings",
            theme.fg(FgToken::Muted),
        )));
    } else {
        let (start, end) = centered_window(selected, rows.len(), list_budget);
        let label_col = rows
            .iter()
            .map(|r| UnicodeWidthStr::width(r.label()))
            .max()
            .unwrap_or(20)
            .min(36)
            .min(width.saturating_sub(14).max(10));
        for (idx, row) in rows.iter().enumerate().take(end).skip(start) {
            let val = app.ui_settings.value_label(*row, &app.thinking);
            lines.push(arrow_select_row(
                idx == selected,
                None,
                row.label(),
                &val,
                label_col,
                width,
                theme,
            ));
        }
        if rows.len() > list_budget {
            lines.push(scroll_counter_line(selected, rows.len(), theme));
        }
        if let Some(row) = rows.get(selected) {
            lines.push(Line::from(Span::styled(
                format!(
                    " {}",
                    truncate_end(row.description(), width.saturating_sub(2))
                ),
                theme.fg(FgToken::Dim),
            )));
        }
    }
    lines.push(key_hints_line(
        &[
            ("↑↓", "select"),
            ("enter/space", "toggle"),
            ("esc", "close"),
        ],
        theme,
    ));
    lines.push(border);
    lines
}

fn render_scoped_models_selector(app: &App, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let width = usize::from(area.width.max(1));
    let border = dynamic_border_line(area.width, FgToken::Border, theme);
    let rows = filtered_scoped_models(app);
    let mut selection = app.view_selection.borrow_mut();
    selection.reconcile_len(rows.len());
    let selected = selection.selected().unwrap_or_default();
    drop(selection);

    let mut lines = vec![border.clone()];
    let enabled = app.scoped_models_picker.enabled_count();
    let total = app.scoped_models_picker.items.len();
    let unsaved = if app.scoped_models_picker.dirty {
        " (unsaved)"
    } else {
        ""
    };
    lines.push(Line::from(vec![
        Span::styled(
            " Scoped Models  ",
            theme.fg(FgToken::Text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{enabled}/{total} enabled{unsaved}"),
            theme.fg(FgToken::Accent),
        ),
    ]));
    lines.push(search_input_line(
        &app.selector_state.query,
        "Filter models...",
        width,
        theme,
    ));
    let list_budget = usize::from(area.height.saturating_sub(7)).clamp(1, 10);
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching models",
            theme.fg(FgToken::Muted),
        )));
    } else {
        let (start, end) = centered_window(selected, rows.len(), list_budget);
        let primary_w = width.saturating_sub(20).clamp(18, 42);
        for (idx, (_, (key, name, checked))) in rows.iter().enumerate().take(end).skip(start) {
            let mark = if *checked { "[✓] " } else { "[ ] " };
            lines.push(arrow_select_row(
                idx == selected,
                Some(mark),
                key,
                name,
                primary_w,
                width,
                theme,
            ));
        }
        if rows.len() > list_budget {
            lines.push(scroll_counter_line(selected, rows.len(), theme));
        }
    }
    lines.push(key_hints_line(
        &[
            ("space", "toggle"),
            ("ctrl+p", "provider"),
            ("alt+↑↓", "reorder"),
            ("ctrl+s", "save"),
            ("esc", "cancel"),
        ],
        theme,
    ));
    lines.push(border);
    lines
}

fn render_standard_selector(
    app: &App,
    view: BottomPaneView,
    area: Rect,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let border = dynamic_border_line(area.width, FgToken::Border, theme);
    let descriptor = view.descriptor(app);
    let mut selection = app.view_selection.borrow_mut();
    selection.reconcile_len(descriptor.item_count);
    let selected = selection.selected().unwrap_or_default();
    drop(selection);

    let mut lines = vec![border.clone()];
    lines.push(Line::from(Span::styled(
        format!(" {}", descriptor.title),
        theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
    )));
    if supports_search(view) {
        lines.push(search_input_line(
            &app.selector_state.query,
            "Type to filter...",
            width,
            theme,
        ));
    }

    let list_budget = usize::from(area.height.saturating_sub(6)).clamp(1, 10);
    let primary_w = width.saturating_sub(24).clamp(16, 38);

    let mut rendered_rows: Vec<Line<'static>> = Vec::new();
    let total = descriptor.item_count;
    let (start, end) = centered_window(selected, total, list_budget);

    match view {
        BottomPaneView::Thinking => {
            let choices = app.thinking_choices();
            for (idx, choice) in choices.iter().enumerate().take(end).skip(start) {
                let current = choice.level.as_str() == app.thinking;
                rendered_rows.push(arrow_select_row(
                    idx == selected,
                    current.then_some("✓ "),
                    choice.level.as_str(),
                    choice.description,
                    primary_w,
                    width,
                    theme,
                ));
            }
        }
        BottomPaneView::Fork => {
            let forks = filtered_forks(app);
            for (idx, choice) in forks.iter().enumerate().take(end).skip(start) {
                rendered_rows.push(arrow_select_row(
                    idx == selected,
                    None,
                    &choice.label,
                    &choice.description,
                    primary_w,
                    width,
                    theme,
                ));
            }
        }
        BottomPaneView::Login => {
            let providers = filtered_login_providers(app);
            for (idx, provider) in providers.iter().enumerate().take(end).skip(start) {
                let badge = if provider.supports_oauth {
                    "[subscription/API key]"
                } else {
                    "[API key]"
                };
                let status = provider
                    .stored_kind
                    .map(|kind| format!("✓ {kind} configured"))
                    .unwrap_or_else(|| "• not configured".to_string());
                rendered_rows.push(arrow_select_row(
                    idx == selected,
                    provider.stored_kind.map(|_| "✓ "),
                    &format!("{} {badge}", provider.id),
                    &status,
                    primary_w,
                    width,
                    theme,
                ));
            }
        }
        BottomPaneView::Logout => {
            let providers = filtered_logout_providers(app);
            for (idx, provider) in providers.iter().enumerate().take(end).skip(start) {
                rendered_rows.push(arrow_select_row(
                    idx == selected,
                    None,
                    &provider.id,
                    &format!("stored {}", provider.stored_kind.unwrap_or("credential")),
                    primary_w,
                    width,
                    theme,
                ));
            }
        }
        BottomPaneView::Theme => {
            let themes = filtered_themes(app);
            for (idx, name) in themes.iter().enumerate().take(end).skip(start) {
                let is_current = name.eq_ignore_ascii_case(&app.ui_settings.theme_name);
                let desc = if name.as_str() == theme::SYSTEM_THEME_NAME {
                    "Follow terminal appearance"
                } else {
                    "Theme preset"
                };
                rendered_rows.push(arrow_select_row(
                    idx == selected,
                    is_current.then_some("✓ "),
                    name,
                    desc,
                    primary_w,
                    width,
                    theme,
                ));
            }
        }
        BottomPaneView::Hotkeys => {
            let rows = filtered_hotkeys(app);
            for (idx, (keys, desc)) in rows.iter().enumerate().take(end).skip(start) {
                rendered_rows.push(arrow_select_row(
                    idx == selected,
                    None,
                    keys,
                    desc,
                    22.min(width / 2),
                    width,
                    theme,
                ));
            }
        }
        _ => {}
    }

    if rendered_rows.is_empty() {
        lines.push(Line::from(Span::styled(
            descriptor.empty_message,
            theme.fg(FgToken::Muted),
        )));
    } else {
        lines.extend(rendered_rows);
        if total > list_budget {
            lines.push(scroll_counter_line(selected, total, theme));
        }
    }
    lines.push(key_hints_line(
        &[("↑↓", "select"), ("enter", "confirm"), ("esc", "cancel")],
        theme,
    ));
    lines.push(border);
    lines
}
