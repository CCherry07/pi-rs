//! Inline TUI `/login` dialog matching
//! `legacy/pi/packages/coding-agent/src/modes/interactive/components/login-dialog.ts`.
//!
//! Runs OAuth (browser callback, device code, manual code entry) and API-key login flows
//! directly inside the editor region framed by `DynamicBorder`, without suspending the TUI.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use tokio::sync::{mpsc, oneshot};
use unicode_width::UnicodeWidthStr;

use crate::commands::auth::{self, AuthPrompter};

use super::clipboard::ClipboardWriter;
use super::components::selector_chrome::{arrow_select_row, dynamic_border_line, key_hints_line};
use super::theme::{FgToken, Theme};
use super::transcript::truncate_end;

pub(in crate::tui) enum LoginUiEvent {
    Info(String),
    AuthUrl {
        url: String,
        instructions: Option<String>,
    },
    DeviceCode {
        verification_uri: String,
        user_code: String,
    },
    Select {
        title: String,
        options: Vec<String>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    Input {
        message: String,
        placeholder: Option<String>,
        secret: bool,
        reply: oneshot::Sender<Result<String, String>>,
    },
    Finished(Result<String, String>),
}

pub(in crate::tui) trait BrowserOpener: Send + Sync {
    fn open(&self, url: &str) -> Result<(), String>;
}

pub(in crate::tui) struct SystemBrowserOpener;

impl BrowserOpener for SystemBrowserOpener {
    fn open(&self, url: &str) -> Result<(), String> {
        auth::open_browser(url)
    }
}

/// Async [`AuthPrompter`] bridged into the TUI event loop via an unbounded channel.
pub(in crate::tui) struct TuiAuthPrompter {
    tx: mpsc::UnboundedSender<LoginUiEvent>,
    browser: Arc<dyn BrowserOpener>,
}

impl TuiAuthPrompter {
    pub(in crate::tui) fn new(tx: mpsc::UnboundedSender<LoginUiEvent>) -> Self {
        Self::with_browser(tx, Arc::new(SystemBrowserOpener))
    }

    pub(in crate::tui) fn with_browser(
        tx: mpsc::UnboundedSender<LoginUiEvent>,
        browser: Arc<dyn BrowserOpener>,
    ) -> Self {
        Self { tx, browser }
    }
}

#[async_trait::async_trait]
impl AuthPrompter for TuiAuthPrompter {
    async fn show_info(&self, message: &str) {
        let _ = self.tx.send(LoginUiEvent::Info(message.to_string()));
    }

    async fn show_auth_url(&self, url: &str, instructions: Option<&str>) {
        // Attempt to launch browser automatically just like legacy/pi LoginDialogComponent.showAuth.
        let _ = self.browser.open(url);
        let _ = self.tx.send(LoginUiEvent::AuthUrl {
            url: url.to_string(),
            instructions: instructions.map(str::to_string),
        });
    }

    async fn show_device_code(&self, verification_uri: &str, user_code: &str) {
        let _ = self.tx.send(LoginUiEvent::DeviceCode {
            verification_uri: verification_uri.to_string(),
            user_code: user_code.to_string(),
        });
    }

    async fn prompt_select(&self, title: &str, options: &[&str]) -> Result<usize, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(LoginUiEvent::Select {
                title: title.to_string(),
                options: options.iter().map(|s| (*s).to_string()).collect(),
                reply,
            })
            .map_err(|_| "Login cancelled".to_string())?;
        rx.await
            .unwrap_or_else(|_| Err("Login cancelled".to_string()))
    }

    async fn prompt_input(
        &self,
        message: &str,
        placeholder: Option<&str>,
        secret: bool,
    ) -> Result<String, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(LoginUiEvent::Input {
                message: message.to_string(),
                placeholder: placeholder.map(str::to_string),
                secret,
                reply,
            })
            .map_err(|_| "Login cancelled".to_string())?;
        rx.await
            .unwrap_or_else(|_| Err("Login cancelled".to_string()))
    }
}

pub(in crate::tui) enum LoginStep {
    Waiting(String),
    Select {
        title: String,
        options: Vec<String>,
        selected: usize,
        reply: Option<oneshot::Sender<Result<usize, String>>>,
    },
    Input {
        message: String,
        placeholder: Option<String>,
        secret: bool,
        value: String,
        reply: Option<oneshot::Sender<Result<String, String>>>,
    },
}

pub(in crate::tui) enum LoginKeyOutcome {
    Consumed,
    Cancelled,
}

pub(in crate::tui) struct LoginDialogState {
    pub(in crate::tui) provider: String,
    pub(in crate::tui) auth_url: Option<(String, Option<String>)>,
    pub(in crate::tui) device_code: Option<(String, String, Option<String>)>,
    pub(in crate::tui) info_lines: Vec<String>,
    pub(in crate::tui) step: LoginStep,
    task: Option<tokio::task::JoinHandle<()>>,
    browser: Arc<dyn BrowserOpener>,
}

impl LoginDialogState {
    pub(in crate::tui) fn new(provider: String, task: Option<tokio::task::JoinHandle<()>>) -> Self {
        Self::with_browser(provider, task, Arc::new(SystemBrowserOpener))
    }

    pub(in crate::tui) fn with_browser(
        provider: String,
        task: Option<tokio::task::JoinHandle<()>>,
        browser: Arc<dyn BrowserOpener>,
    ) -> Self {
        Self {
            provider,
            auth_url: None,
            device_code: None,
            info_lines: Vec::new(),
            step: LoginStep::Waiting("Starting authentication…".to_string()),
            task,
            browser,
        }
    }

    pub(in crate::tui) fn cancel(&mut self) {
        match &mut self.step {
            LoginStep::Select { reply, .. } => {
                if let Some(tx) = reply.take() {
                    let _ = tx.send(Err("Login cancelled".to_string()));
                }
            }
            LoginStep::Input { reply, .. } => {
                if let Some(tx) = reply.take() {
                    let _ = tx.send(Err("Login cancelled".to_string()));
                }
            }
            LoginStep::Waiting(_) => {}
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    pub(in crate::tui) fn apply_event(
        &mut self,
        event: LoginUiEvent,
    ) -> Option<Result<String, String>> {
        match event {
            LoginUiEvent::Info(message) => {
                self.info_lines.push(message);
                None
            }
            LoginUiEvent::AuthUrl { url, instructions } => {
                self.device_code = None;
                self.auth_url = Some((url, instructions));
                if matches!(self.step, LoginStep::Waiting(_)) {
                    self.step =
                        LoginStep::Waiting("Waiting for browser authorization…".to_string());
                }
                None
            }
            LoginUiEvent::DeviceCode {
                verification_uri,
                user_code,
            } => {
                self.auth_url = None;
                self.device_code = Some((verification_uri, user_code, None));
                self.step = LoginStep::Waiting("Waiting for device authorization…".to_string());
                None
            }
            LoginUiEvent::Select {
                title,
                options,
                reply,
            } => {
                self.step = LoginStep::Select {
                    title,
                    options,
                    selected: 0,
                    reply: Some(reply),
                };
                None
            }
            LoginUiEvent::Input {
                message,
                placeholder,
                secret,
                reply,
            } => {
                self.step = LoginStep::Input {
                    message,
                    placeholder,
                    secret,
                    value: String::new(),
                    reply: Some(reply),
                };
                None
            }
            LoginUiEvent::Finished(result) => {
                self.task = None;
                Some(result)
            }
        }
    }

    pub(in crate::tui) fn paste(&mut self, text: &str) -> bool {
        if let LoginStep::Input { value, .. } = &mut self.step {
            let cleaned: String = text.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
            value.push_str(&cleaned);
            true
        } else {
            false
        }
    }

    pub(in crate::tui) fn handle_key(
        &mut self,
        key: KeyEvent,
        clipboard: &mut impl ClipboardWriter,
    ) -> LoginKeyOutcome {
        if matches!(key.code, KeyCode::Esc)
            || (matches!(key.code, KeyCode::Char('c'))
                && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            self.cancel();
            return LoginKeyOutcome::Cancelled;
        }

        match &mut self.step {
            LoginStep::Select {
                options,
                selected,
                reply,
                ..
            } => {
                match (key.code, key.modifiers) {
                    (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                        *selected = selected
                            .checked_sub(1)
                            .unwrap_or_else(|| options.len().saturating_sub(1));
                    }
                    (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                        if !options.is_empty() {
                            *selected = (*selected + 1) % options.len();
                        }
                    }
                    (KeyCode::Enter, _) => {
                        let idx = *selected;
                        if let Some(tx) = reply.take() {
                            let _ = tx.send(Ok(idx));
                        }
                        self.step = LoginStep::Waiting("Continuing…".to_string());
                    }
                    _ => {}
                }
                LoginKeyOutcome::Consumed
            }
            LoginStep::Input { value, reply, .. } => {
                match (key.code, key.modifiers) {
                    (KeyCode::Enter, _) => {
                        let submitted = std::mem::take(value);
                        if let Some(tx) = reply.take() {
                            let _ = tx.send(Ok(submitted));
                        }
                        self.step = LoginStep::Waiting("Authenticating…".to_string());
                    }
                    (KeyCode::Backspace, _) => {
                        value.pop();
                    }
                    (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                        value.clear();
                    }
                    (KeyCode::Char(c), m)
                        if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
                    {
                        value.push(c);
                    }
                    _ => {}
                }
                LoginKeyOutcome::Consumed
            }
            LoginStep::Waiting(_) => {
                if matches!(key.code, KeyCode::Enter)
                    && let Some((uri, code, status)) = &mut self.device_code
                    && status.is_none()
                {
                    let copied = clipboard.set_text(code).is_ok();
                    let _ = self.browser.open(uri);
                    *status = Some(if copied {
                        "Code copied to clipboard".to_string()
                    } else {
                        "Copy code manually".to_string()
                    });
                }
                LoginKeyOutcome::Consumed
            }
        }
    }

    pub(in crate::tui) fn desired_height(&self, max_height: u16) -> u16 {
        let mut rows = 5usize; // top border + title + spacer + hints + bottom border
        if let Some((_, instructions)) = &self.auth_url {
            rows += 3 + usize::from(instructions.is_some());
        }
        if self.device_code.is_some() {
            rows += 5;
        }
        rows += self.info_lines.len().min(3);
        rows += match &self.step {
            LoginStep::Waiting(_) => 2,
            LoginStep::Select { options, .. } => options.len().clamp(1, 6) + 2,
            LoginStep::Input { placeholder, .. } => 3 + usize::from(placeholder.is_some()),
        };
        u16::try_from(rows)
            .unwrap_or(max_height)
            .clamp(6, max_height)
    }

    /// Render the inline login dialog, returning its lines plus an optional clickable
    /// `(url, screen_rect)` for OSC 8 hyperlink emission.
    pub(in crate::tui) fn render(
        &self,
        area: Rect,
        animation_frame: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Option<(String, Rect)>) {
        const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let width = usize::from(area.width.max(1));
        let border = dynamic_border_line(area.width, FgToken::Border, theme);
        let accent = theme.fg(FgToken::Accent);
        let dim = theme.fg(FgToken::Dim);
        let muted = theme.fg(FgToken::Muted);
        let text = theme.fg(FgToken::Text);
        let warning = theme.fg(FgToken::Warning);

        let mut lines = vec![
            border.clone(),
            Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!("Login to {}", self.provider),
                    accent.add_modifier(Modifier::BOLD),
                ),
            ]),
        ];
        let mut link_rect: Option<(String, Rect)> = None;
        let click_hint = if cfg!(target_os = "macos") {
            "Cmd+click to open"
        } else {
            "Ctrl+click to open"
        };

        if let Some((url, instructions)) = &self.auth_url {
            lines.push(Line::default());
            let shown_url = truncate_end(url, width.saturating_sub(2));
            let row_y = area.y.saturating_add(lines.len() as u16);
            let url_w = UnicodeWidthStr::width(shown_url.as_str()) as u16;
            if row_y < area.bottom() && url_w > 0 {
                link_rect = Some((
                    url.clone(),
                    Rect::new(area.x.saturating_add(1), row_y, url_w.min(area.width), 1),
                ));
            }
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(shown_url, accent.add_modifier(Modifier::UNDERLINED)),
            ]));
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(click_hint, dim),
            ]));
            if let Some(instructions) = instructions {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(truncate_end(instructions, width.saturating_sub(2)), warning),
                ]));
            }
        }

        if let Some((uri, code, status)) = &self.device_code {
            lines.push(Line::default());
            let shown_uri = truncate_end(uri, width.saturating_sub(2));
            let row_y = area.y.saturating_add(lines.len() as u16);
            let uri_w = UnicodeWidthStr::width(shown_uri.as_str()) as u16;
            if row_y < area.bottom() && uri_w > 0 {
                link_rect = Some((
                    uri.clone(),
                    Rect::new(area.x.saturating_add(1), row_y, uri_w.min(area.width), 1),
                ));
            }
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(shown_uri, accent.add_modifier(Modifier::UNDERLINED)),
            ]));
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(click_hint, dim),
            ]));
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(format!("Enter code: {code}"), warning),
            ]));
            let action_line = status
                .as_deref()
                .unwrap_or("(enter to open browser and copy code)");
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(truncate_end(action_line, width.saturating_sub(2)), dim),
            ]));
        }

        for info in self.info_lines.iter().rev().take(2).rev() {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(truncate_end(info, width.saturating_sub(2)), muted),
            ]));
        }

        lines.push(Line::default());
        match &self.step {
            LoginStep::Waiting(message) => {
                let spinner = SPINNER[animation_frame % SPINNER.len()];
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(format!("{spinner} "), accent),
                    Span::styled(truncate_end(message, width.saturating_sub(4)), muted),
                ]));
                lines.push(key_hints_line(&[("esc", "cancel")], theme));
            }
            LoginStep::Select {
                title,
                options,
                selected,
                ..
            } => {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(truncate_end(title, width.saturating_sub(2)), text),
                ]));
                for (idx, option) in options.iter().enumerate() {
                    lines.push(arrow_select_row(
                        idx == *selected,
                        None,
                        option,
                        "",
                        width.saturating_sub(4),
                        width,
                        theme,
                    ));
                }
                lines.push(key_hints_line(
                    &[("↑↓", "select"), ("enter", "confirm"), ("esc", "cancel")],
                    theme,
                ));
            }
            LoginStep::Input {
                message,
                placeholder,
                secret,
                value,
                ..
            } => {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(truncate_end(message, width.saturating_sub(2)), text),
                ]));
                if let Some(ph) = placeholder {
                    lines.push(Line::from(vec![
                        Span::raw(" "),
                        Span::styled(format!("e.g., {ph}"), dim),
                    ]));
                }
                let shown = if *secret {
                    "•".repeat(value.chars().count())
                } else {
                    value.clone()
                };
                lines.push(Line::from(vec![
                    Span::styled(" > ", accent),
                    Span::styled(truncate_end(&shown, width.saturating_sub(5)), text),
                    Span::styled("▏", accent),
                ]));
                lines.push(key_hints_line(
                    &[("enter", "submit"), ("esc", "cancel")],
                    theme,
                ));
            }
        }
        lines.push(border);
        (lines, link_rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::clipboard::ClipboardWriter;
    use crate::tui::theme::Theme;

    #[derive(Default)]
    struct TestClipboard(Vec<String>);
    impl ClipboardWriter for TestClipboard {
        fn set_text(&mut self, text: &str) -> Result<(), String> {
            self.0.push(text.to_string());
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestBrowser {
        opened: std::sync::Mutex<Vec<String>>,
    }

    impl TestBrowser {
        fn opened_urls(&self) -> Vec<String> {
            self.opened.lock().unwrap().clone()
        }
    }

    impl BrowserOpener for TestBrowser {
        fn open(&self, url: &str) -> Result<(), String> {
            self.opened.lock().unwrap().push(url.to_string());
            Ok(())
        }
    }

    #[test]
    fn login_dialog_handles_select_secret_input_and_device_code_copy() {
        let browser = Arc::new(TestBrowser::default());
        let mut dialog =
            LoginDialogState::with_browser("anthropic".to_string(), None, browser.clone());
        let mut clip = TestClipboard::default();

        // 1. Auth method select step
        let (tx, mut rx) = oneshot::channel();
        assert!(
            dialog
                .apply_event(LoginUiEvent::Select {
                    title: "Select auth".into(),
                    options: vec!["OAuth".into(), "API key".into()],
                    reply: tx,
                })
                .is_none()
        );
        dialog.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut clip);
        dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut clip);
        assert_eq!(rx.try_recv().unwrap().unwrap(), 1);

        // 2. Masked secret input step
        let (tx, mut rx) = oneshot::channel();
        dialog.apply_event(LoginUiEvent::Input {
            message: "API key for anthropic".into(),
            placeholder: None,
            secret: true,
            reply: tx,
        });
        dialog.paste("sk-secret-123");
        let theme = Theme::builtin_dark();
        let (lines, _) = dialog.render(Rect::new(0, 0, 80, 12), 0, &theme);
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Login to anthropic"));
        assert!(text.contains("•••••••••••••"));
        assert!(!text.contains("sk-secret-123"));
        dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut clip);
        assert_eq!(rx.try_recv().unwrap().unwrap(), "sk-secret-123");

        // 3. Device code step copies code and requests browser open once on Enter
        dialog.apply_event(LoginUiEvent::DeviceCode {
            verification_uri: "https://example.com/device".into(),
            user_code: "ABCD-1234".into(),
        });
        assert!(clip.0.is_empty());
        assert!(browser.opened_urls().is_empty());

        dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut clip);
        dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut clip);
        assert_eq!(clip.0, vec!["ABCD-1234"]);
        assert_eq!(browser.opened_urls(), vec!["https://example.com/device"]);
    }

    #[tokio::test]
    async fn tui_auth_prompter_uses_injected_browser_opener() {
        let browser = Arc::new(TestBrowser::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompter = TuiAuthPrompter::with_browser(tx, browser.clone());

        prompter
            .show_auth_url("https://example.com/auth", Some("Finish in browser"))
            .await;

        assert_eq!(browser.opened_urls(), vec!["https://example.com/auth"]);
        match rx.try_recv().expect("auth url event") {
            LoginUiEvent::AuthUrl { url, instructions } => {
                assert_eq!(url, "https://example.com/auth");
                assert_eq!(instructions.as_deref(), Some("Finish in browser"));
            }
            _ => panic!("expected AuthUrl event"),
        }
    }
}
