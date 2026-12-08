//! Host adapter bridging `apps/pi-cli` terminal services onto `pi_plugin::ratatui`.
//!
//! Keeps `apps/pi-cli` a thin, plugin-agnostic terminal shell while giving both in-process
//! (`pi-plugin-tidy`, etc.) and external native `cdylib` Ratatui plugins full access to the
//! host theme, width-aware transcript cache, Markdown/Diff/Syntax/LaTeX renderers, interactive
//! overlays, and `TuiEffect` execution.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use pi_core::AbortSignal;
use pi_plugin::ratatui::{
    AttachmentTransform, DiffRenderRequest, ErasedTuiOverlay, MarkdownOpts, RenderedBlock,
    RenderedView, ThemeBgToken, ThemeToken, TranscriptAssistantSegment, TranscriptEntry,
    TranscriptEntryKind, TranscriptEntryMeta, TranscriptShellState, TranscriptToolState,
    TuiAppearance, TuiCursor, TuiEffect, TuiHost, TuiKeyCode, TuiKeyEvent, TuiKeyModifiers,
    TuiLayoutEnv, TuiMouseButton, TuiMouseEvent, TuiMouseEventKind, TuiOverlayHost,
    TuiOverlayLauncher, TuiRegionPlacement, TuiTheme, parse_hex_rgb,
};
use pi_plugin::{PluginContextError, PluginContextResult, SessionEntryKind, SessionEntryView};
use pi_session::{AgentSession, PiSession, SessionEntry, SharedSessionRecord};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc;

use super::clipboard::ClipboardWriter;
use super::diff::{
    SplitDiffOptions, render_diff_lines_with_width, render_split_diff, render_unified_diff,
};
use super::state::App;
use super::terminal::TerminalAppearance;
use super::theme::{BgToken, FgToken, Theme};
use super::transcript::{AssistantSegment, ShellState, ToolState, TranscriptItem};
use crate::markdown::{
    Appearance as MarkdownAppearance, MarkdownRenderOptions, MarkdownTheme, RenderedImage,
    RenderedLink, highlight, latex,
};

/// Incoming interactive overlay request launched by a plugin via [`TuiOverlayLauncher`].
pub(crate) struct TuiOverlayRequest {
    pub(crate) overlay: Box<dyn ErasedTuiOverlay>,
    pub(crate) signal: AbortSignal,
}

pub(crate) type TuiOverlayReceiver = mpsc::UnboundedReceiver<TuiOverlayRequest>;

struct ChannelOverlayHost {
    tx: mpsc::UnboundedSender<TuiOverlayRequest>,
}

impl TuiOverlayHost for ChannelOverlayHost {
    fn open_overlay(
        &self,
        overlay: Box<dyn ErasedTuiOverlay>,
        signal: AbortSignal,
    ) -> PluginContextResult<()> {
        self.tx
            .send(TuiOverlayRequest { overlay, signal })
            .map_err(|_| {
                PluginContextError::Unavailable("interactive TUI event loop closed".to_string())
            })
    }
}

/// Creates a paired [`TuiOverlayLauncher`] (injected into `ProductSessionFactory`) and
/// [`TuiOverlayReceiver`] (drained by the TUI event loop).
pub(crate) fn tui_overlay_channel() -> (TuiOverlayLauncher, TuiOverlayReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        TuiOverlayLauncher::new(Arc::new(ChannelOverlayHost { tx })),
        rx,
    )
}

/// Host-private hyperlink and Kitty image attachments preserved inside `RenderedView`/`RenderedBlock`.
#[derive(Clone, Default)]
pub(in crate::tui) struct HostBlockAttachments {
    pub(in crate::tui) links: Arc<Vec<RenderedLink>>,
    pub(in crate::tui) images: Arc<Vec<RenderedImage>>,
}

pub(in crate::tui) fn extract_attachments(
    attachments: &Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> (Arc<Vec<RenderedLink>>, Arc<Vec<RenderedImage>>) {
    if let Some(any) = attachments
        && let Some(host) = any.downcast_ref::<HostBlockAttachments>()
    {
        return (Arc::clone(&host.links), Arc::clone(&host.images));
    }
    (Arc::new(Vec::new()), Arc::new(Vec::new()))
}

pub(in crate::tui) fn map_fg_token(token: ThemeToken) -> FgToken {
    match token {
        ThemeToken::Accent => FgToken::Accent,
        ThemeToken::Border => FgToken::Border,
        ThemeToken::BorderAccent => FgToken::BorderAccent,
        ThemeToken::BorderMuted => FgToken::BorderMuted,
        ThemeToken::Success => FgToken::Success,
        ThemeToken::Error => FgToken::Error,
        ThemeToken::Warning => FgToken::Warning,
        ThemeToken::Muted => FgToken::Muted,
        ThemeToken::Dim => FgToken::Dim,
        ThemeToken::Text => FgToken::Text,
        ThemeToken::ThinkingText => FgToken::ThinkingText,
        ThemeToken::ScrollbarTrack => FgToken::ScrollbarTrack,
        ThemeToken::ScrollbarThumb => FgToken::ScrollbarThumb,
        ThemeToken::SearchMatchText => FgToken::SearchMatchText,
        ThemeToken::UserMessageText => FgToken::UserMessageText,
        ThemeToken::CustomMessageText => FgToken::CustomMessageText,
        ThemeToken::CustomMessageLabel => FgToken::CustomMessageLabel,
        ThemeToken::ToolTitle => FgToken::ToolTitle,
        ThemeToken::ToolOutput => FgToken::ToolOutput,
        ThemeToken::MdHeading => FgToken::MdHeading,
        ThemeToken::MdLink => FgToken::MdLink,
        ThemeToken::MdLinkUrl => FgToken::MdLinkUrl,
        ThemeToken::MdCode => FgToken::MdCode,
        ThemeToken::MdCodeBlock => FgToken::MdCodeBlock,
        ThemeToken::MdCodeBlockBorder => FgToken::MdCodeBlockBorder,
        ThemeToken::MdQuote => FgToken::MdQuote,
        ThemeToken::MdQuoteBorder => FgToken::MdQuoteBorder,
        ThemeToken::MdHr => FgToken::MdHr,
        ThemeToken::MdListBullet => FgToken::MdListBullet,
        ThemeToken::ToolDiffAdded => FgToken::ToolDiffAdded,
        ThemeToken::ToolDiffRemoved => FgToken::ToolDiffRemoved,
        ThemeToken::ToolDiffContext => FgToken::ToolDiffContext,
        ThemeToken::SyntaxComment => FgToken::SyntaxComment,
        ThemeToken::SyntaxKeyword => FgToken::SyntaxKeyword,
        ThemeToken::SyntaxFunction => FgToken::SyntaxFunction,
        ThemeToken::SyntaxVariable => FgToken::SyntaxVariable,
        ThemeToken::SyntaxString => FgToken::SyntaxString,
        ThemeToken::SyntaxNumber => FgToken::SyntaxNumber,
        ThemeToken::SyntaxType => FgToken::SyntaxType,
        ThemeToken::SyntaxOperator => FgToken::SyntaxOperator,
        ThemeToken::SyntaxPunctuation => FgToken::SyntaxPunctuation,
        ThemeToken::ThinkingOff => FgToken::ThinkingOff,
        ThemeToken::ThinkingMinimal => FgToken::ThinkingMinimal,
        ThemeToken::ThinkingLow => FgToken::ThinkingLow,
        ThemeToken::ThinkingMedium => FgToken::ThinkingMedium,
        ThemeToken::ThinkingHigh => FgToken::ThinkingHigh,
        ThemeToken::ThinkingXhigh => FgToken::ThinkingXhigh,
        ThemeToken::ThinkingMax => FgToken::ThinkingMax,
        ThemeToken::BashMode => FgToken::BashMode,
    }
}

pub(in crate::tui) fn map_bg_token(token: ThemeBgToken) -> BgToken {
    match token {
        ThemeBgToken::SelectedBg => BgToken::SelectedBg,
        ThemeBgToken::SearchMatchBg => BgToken::SearchMatchBg,
        ThemeBgToken::UserMessageBg => BgToken::UserMessageBg,
        ThemeBgToken::CustomMessageBg => BgToken::CustomMessageBg,
        ThemeBgToken::ToolPendingBg => BgToken::ToolPendingBg,
        ThemeBgToken::ToolSuccessBg => BgToken::ToolSuccessBg,
        ThemeBgToken::ToolErrorBg => BgToken::ToolErrorBg,
    }
}

/// Adapts the host's [`Theme`] onto [`TuiTheme`].
pub(in crate::tui) struct ThemeAdapter<'a> {
    pub(in crate::tui) theme: &'a Theme,
    pub(in crate::tui) ascii_only: bool,
    pub(in crate::tui) quantize_256: bool,
}

impl TuiTheme for ThemeAdapter<'_> {
    fn appearance(&self) -> TuiAppearance {
        if self.theme.fg_color(FgToken::Text).is_none()
            && self.theme.fg_color(FgToken::Muted).is_none()
        {
            TuiAppearance::Ansi
        } else {
            match self.theme.appearance {
                TerminalAppearance::Dark => TuiAppearance::Dark,
                TerminalAppearance::Light => TuiAppearance::Light,
            }
        }
    }

    fn fg(&self, token: ThemeToken) -> Style {
        self.theme.fg(map_fg_token(token))
    }

    fn fg_color(&self, token: ThemeToken) -> Option<Color> {
        self.theme.fg_color(map_fg_token(token))
    }

    fn bg(&self, token: ThemeBgToken) -> Option<Color> {
        self.theme.bg_color(map_bg_token(token))
    }

    fn resolve_color(&self, spec: &str) -> Option<Color> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some((r, g, b)) = parse_hex_rgb(trimmed) {
            return Some(self.theme.rgb_color(r, g, b));
        }
        if let Some(color) = self.theme.slot_color(trimmed) {
            return Some(color);
        }
        if let Some(token) = ThemeToken::from_key(trimmed) {
            return self.fg_color(token);
        }
        if let Some(bg) = ThemeBgToken::from_key(trimmed) {
            return self.bg(bg);
        }
        None
    }

    fn rgb(&self, r: u8, g: u8, b: u8) -> Color {
        self.theme.rgb_color(r, g, b)
    }

    fn quantize_256(&self) -> bool {
        self.quantize_256
    }

    fn ascii_only(&self) -> bool {
        self.ascii_only
    }
}

/// Callback type for looking up or rendering one default transcript entry at a given width.
pub(in crate::tui) type EntryRenderFn<'a> = dyn Fn(usize, usize) -> Option<RenderedBlock> + 'a;

/// Concrete [`TuiHost`] implementation backed by `apps/pi-cli`'s theme, cache, and renderers.
pub(in crate::tui) struct CliTuiHost<'a> {
    pub(in crate::tui) app: &'a App,
    pub(in crate::tui) theme: ThemeAdapter<'a>,
    pub(in crate::tui) appearance: TerminalAppearance,
    pub(in crate::tui) markdown_appearance: MarkdownAppearance,
    pub(in crate::tui) entry_renderer: Option<&'a EntryRenderFn<'a>>,
}

impl<'a> CliTuiHost<'a> {
    pub(in crate::tui) fn new(
        app: &'a App,
        theme: &'a Theme,
        appearance: TerminalAppearance,
        markdown_appearance: MarkdownAppearance,
        entry_renderer: Option<&'a EntryRenderFn<'a>>,
    ) -> Self {
        let ascii_only =
            app.ui_settings.presentation_icon_set == pi_settings::PresentationIconSetSetting::Ascii;
        Self {
            app,
            theme: ThemeAdapter {
                theme,
                ascii_only,
                quantize_256: app.quantize_256,
            },
            appearance,
            markdown_appearance,
            entry_renderer,
        }
    }
}

impl TuiHost for CliTuiHost<'_> {
    fn theme(&self) -> &dyn TuiTheme {
        &self.theme
    }

    fn render_entry_default(&self, index: usize, width: usize) -> Option<RenderedBlock> {
        if let Some(render_fn) = self.entry_renderer {
            return render_fn(index, width);
        }
        let item = self.app.transcript.get(index)?;
        let w = u16::try_from(width.max(1)).unwrap_or(u16::MAX);
        let working_secs = self
            .app
            .working_started_at
            .map(|started| started.elapsed().as_secs())
            .unwrap_or(0);
        let rendered = super::view::render_rich_transcript_item(
            self.app,
            index,
            item,
            w,
            self.appearance,
            self.markdown_appearance,
            self.theme.theme,
            working_secs,
        );
        if rendered.lines.is_empty() {
            return None;
        }
        let (_, mut spans) =
            super::layout_cache::measure_wrapped_lines_and_backgrounds(&rendered.lines, w);
        if let Some(bg) = rendered.background {
            spans = vec![(0, rendered.lines.len(), bg)];
        }
        let attachments = HostBlockAttachments {
            links: Arc::new(rendered.links),
            images: Arc::new(rendered.images),
        };
        Some(RenderedBlock {
            transcript_index: Some(index),
            extension_index: None,
            group_key: None,
            lines: Arc::new(rendered.lines),
            spots: Arc::new(rendered.tui_spots),
            background_spans: Arc::new(spans),
            is_prompt_boundary: matches!(
                item,
                TranscriptItem::User(_) | TranscriptItem::Assistant { .. }
            ),
            working: false,
            gap_before: None,
            host_attachments: Some(Arc::new(attachments)),
        })
    }

    fn render_tool_body(
        &self,
        index: usize,
        width: usize,
        expanded: bool,
        unframed: bool,
    ) -> Option<RenderedView> {
        let rendered = render_tool_via_registry(
            self.app,
            index,
            width,
            expanded,
            unframed,
            self.appearance,
            self.markdown_appearance,
            self.theme.theme,
        )?;
        if rendered.lines.is_empty() {
            return None;
        }
        let background_spans = rendered
            .background
            .map(|bg| vec![(0, rendered.lines.len(), bg)])
            .unwrap_or_default();
        let attachments = HostBlockAttachments {
            links: Arc::new(rendered.links),
            images: Arc::new(rendered.images),
        };
        Some(RenderedView {
            lines: rendered.lines,
            spots: rendered.tui_spots,
            background_spans,
            host_attachments: Some(Arc::new(attachments)),
        })
    }

    fn render_markdown(&self, source: &str, opts: MarkdownOpts<'_>) -> RenderedView {
        let md_theme = MarkdownTheme::from_theme(self.theme.theme);
        let hooks = if opts.run_middleware && self.app.tui_registry.has_markdown_middleware() {
            Some(self.app.tui_registry.as_ref())
        } else {
            None
        };
        let rendered = crate::markdown::render_with_options(
            source,
            opts.streaming,
            md_theme,
            MarkdownRenderOptions {
                width: opts.width,
                padding_x: opts.padding_x,
                padding_y: opts.padding_y,
                code_block_indent: opts.code_block_indent,
                default_style: opts.default_style,
                hyperlinks: opts.hyperlinks,
                mermaid_mode: self.app.ui_settings.mermaid_mode,
                allow_mermaid: opts.allow_mermaid,
                show_images: opts.show_images,
                image_rows: 10,
                quantize_256: self.app.quantize_256,
                ascii_only: self.theme.ascii_only,
                tui_registry: hooks,
                tui_host: hooks.map(|_| self as &dyn TuiHost),
                chip_prefix: opts.chip_prefix.unwrap_or("md"),
                hovered_spot: None,
            },
        );
        let attachments = HostBlockAttachments {
            links: Arc::new(rendered.links),
            images: Arc::new(rendered.images),
        };
        RenderedView {
            lines: rendered.lines,
            spots: rendered.tui_spots,
            background_spans: Vec::new(),
            host_attachments: Some(Arc::new(attachments)),
        }
    }

    fn render_diff(&self, req: DiffRenderRequest<'_>) -> Option<Vec<Line<'static>>> {
        let expand_hint = self.app.expand_key_hint();
        let looks_like_git_diff = req.diff.lines().any(|line| {
            line.starts_with("@@ ")
                || line.starts_with("diff --git ")
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
        });
        let numbered = !looks_like_git_diff
            && req.diff.lines().any(|line| {
                let mut chars = line.chars();
                matches!(chars.next(), Some('+' | '-' | ' '))
                    && chars
                        .as_str()
                        .trim_start()
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit())
            });
        let make_opts = || SplitDiffOptions {
            diff: req.diff,
            width: req.width,
            theme: self.theme.theme,
            file_path: req.file_path,
            max_lines: req.max_lines,
            numbered,
            show_expand_hint: req.show_expand_hint,
            expand_hint: &expand_hint,
            ascii: self.theme.ascii_only,
        };
        if req.split
            && req.width >= req.split_min_width
            && let Some(lines) = render_split_diff(make_opts())
        {
            return Some(lines);
        }
        if let Some(lines) = render_unified_diff(make_opts()) {
            return Some(lines);
        }
        let max_width = u16::try_from(req.width.max(1)).ok();
        let mut lines = render_diff_lines_with_width(req.diff, self.theme.theme, "", max_width);
        if let Some(limit) = req.max_lines
            && limit > 0
            && lines.len() > limit
        {
            let hidden = lines.len() - limit;
            lines.truncate(limit);
            let hint = if req.show_expand_hint {
                format!("… ({hidden} more lines, {expand_hint} to expand)")
            } else {
                format!("… ({hidden} more lines)")
            };
            lines.push(Line::from(Span::styled(
                hint,
                self.theme.theme.fg(FgToken::Dim),
            )));
        }
        Some(lines)
    }

    fn highlight_code(&self, lang: &str, source: &str) -> Vec<Line<'static>> {
        let base = self.theme.theme.fg(FgToken::MdCodeBlock);
        let Some(parsed_lang) = highlight::lang_for_tag(lang) else {
            return source
                .split('\n')
                .map(|line| Line::from(Span::styled(line.to_string(), base)))
                .collect();
        };
        let token_rows = highlight::tokenize(parsed_lang, source);
        let raw_lines: Vec<&str> = source.split('\n').collect();
        raw_lines
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                let Some(tokens) = token_rows.get(idx) else {
                    return Line::from(Span::styled((*line).to_string(), base));
                };
                if tokens.is_empty() {
                    return Line::from(Span::styled((*line).to_string(), base));
                }
                let mut spans = Vec::new();
                let mut cursor = 0usize;
                for tok in tokens {
                    if tok.range.start > cursor && tok.range.start <= line.len() {
                        spans.push(Span::styled(
                            line[cursor..tok.range.start].to_string(),
                            base,
                        ));
                    }
                    if tok.range.end <= line.len() && tok.range.start <= tok.range.end {
                        let style = match tok.class {
                            highlight::TokenClass::Keyword => {
                                self.theme.theme.fg(FgToken::SyntaxKeyword)
                            }
                            highlight::TokenClass::Number | highlight::TokenClass::Literal => {
                                self.theme.theme.fg(FgToken::SyntaxNumber)
                            }
                            highlight::TokenClass::String => {
                                self.theme.theme.fg(FgToken::SyntaxString)
                            }
                            highlight::TokenClass::Comment => {
                                self.theme.theme.fg(FgToken::SyntaxComment)
                            }
                            highlight::TokenClass::Type => self.theme.theme.fg(FgToken::SyntaxType),
                            highlight::TokenClass::Function => {
                                self.theme.theme.fg(FgToken::SyntaxFunction)
                            }
                            highlight::TokenClass::Meta => {
                                self.theme.theme.fg(FgToken::SyntaxOperator)
                            }
                            highlight::TokenClass::Added => {
                                self.theme.theme.fg(FgToken::ToolDiffAdded)
                            }
                            highlight::TokenClass::Removed => {
                                self.theme.theme.fg(FgToken::ToolDiffRemoved)
                            }
                        };
                        spans.push(Span::styled(line[tok.range.clone()].to_string(), style));
                        cursor = tok.range.end;
                    }
                }
                if cursor < line.len() {
                    spans.push(Span::styled(line[cursor..].to_string(), base));
                }
                Line::from(spans)
            })
            .collect()
    }

    fn render_latex(&self, source: &str, render_math: bool, width: usize) -> Vec<Line<'static>> {
        latex::render_latex_preview_lines(source, render_math, Some(width), self.theme.theme)
    }

    fn extension_statuses(&self) -> Vec<(String, String)> {
        self.app.extension_surface.extension_statuses()
    }

    fn transform_attachments(
        &self,
        attachments: Option<Arc<dyn std::any::Any + Send + Sync>>,
        transform: AttachmentTransform,
    ) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        let any = attachments?;
        let host = any.downcast_ref::<HostBlockAttachments>()?;
        if host.links.is_empty() && host.images.is_empty() {
            return None;
        }
        if transform == AttachmentTransform::default() {
            return Some(any);
        }

        let mut links = Vec::with_capacity(host.links.len());
        for link in host.links.iter() {
            if link.line < transform.skip_rows {
                continue;
            }
            let rel_line = link.line - transform.skip_rows;
            if transform.max_rows.is_some_and(|max| rel_line >= max) {
                continue;
            }
            let col_start = link.col_start;
            let mut col_end = link.col_end;
            if let Some(max_cols) = transform.max_cols {
                if col_start >= max_cols {
                    continue;
                }
                col_end = col_end.min(max_cols);
            }
            if col_end <= col_start {
                continue;
            }
            links.push(RenderedLink {
                line: rel_line.saturating_add(transform.row_offset),
                col_start: col_start.saturating_add(transform.col_offset),
                col_end: col_end.saturating_add(transform.col_offset),
                url: link.url.clone(),
            });
        }

        let mut images = Vec::with_capacity(host.images.len());
        for img in host.images.iter() {
            if img.line < transform.skip_rows {
                continue;
            }
            let rel_line = img.line - transform.skip_rows;
            if transform.max_rows.is_some_and(|max| rel_line >= max) {
                continue;
            }
            let mut height = img.height;
            if let Some(max) = transform.max_rows {
                let avail = u16::try_from(max.saturating_sub(rel_line)).unwrap_or(u16::MAX);
                height = height.min(avail);
                if height == 0 {
                    continue;
                }
            }
            images.push(RenderedImage {
                line: rel_line.saturating_add(transform.row_offset),
                height,
                url: img.url.clone(),
                alt: img.alt.clone(),
            });
        }

        if links.is_empty() && images.is_empty() {
            return None;
        }
        Some(Arc::new(HostBlockAttachments {
            links: Arc::new(links),
            images: Arc::new(images),
        }))
    }

    fn merge_attachments(
        &self,
        attachments: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        let mut iter = attachments.into_iter().filter(|any| {
            any.downcast_ref::<HostBlockAttachments>()
                .is_some_and(|h| !h.links.is_empty() || !h.images.is_empty())
        });
        let first = iter.next()?;
        let Some(second) = iter.next() else {
            return Some(first);
        };
        let mut links = Vec::new();
        let mut images = Vec::new();
        for any in [first, second].into_iter().chain(iter) {
            if let Some(host) = any.downcast_ref::<HostBlockAttachments>() {
                links.extend(host.links.iter().cloned());
                images.extend(host.images.iter().cloned());
            }
        }
        if links.is_empty() && images.is_empty() {
            return None;
        }
        Some(Arc::new(HostBlockAttachments {
            links: Arc::new(links),
            images: Arc::new(images),
        }))
    }
}

/// Converts a `crossterm` [`KeyEvent`] into a terminal-agnostic [`TuiKeyEvent`].
pub(in crate::tui) fn to_tui_key_event(key: KeyEvent) -> Option<TuiKeyEvent> {
    let code = match key.code {
        KeyCode::Char(c) => TuiKeyCode::Char(c),
        KeyCode::Enter => TuiKeyCode::Enter,
        KeyCode::Esc => TuiKeyCode::Esc,
        KeyCode::Backspace => TuiKeyCode::Backspace,
        KeyCode::Delete => TuiKeyCode::Delete,
        KeyCode::Tab => TuiKeyCode::Tab,
        KeyCode::BackTab => TuiKeyCode::BackTab,
        KeyCode::Up => TuiKeyCode::Up,
        KeyCode::Down => TuiKeyCode::Down,
        KeyCode::Left => TuiKeyCode::Left,
        KeyCode::Right => TuiKeyCode::Right,
        KeyCode::Home => TuiKeyCode::Home,
        KeyCode::End => TuiKeyCode::End,
        KeyCode::PageUp => TuiKeyCode::PageUp,
        KeyCode::PageDown => TuiKeyCode::PageDown,
        KeyCode::F(n) => TuiKeyCode::F(n),
        _ => return None,
    };
    let modifiers = TuiKeyModifiers {
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
    };
    Some(TuiKeyEvent { code, modifiers })
}

/// Converts a `crossterm` [`MouseEvent`] into a [`TuiMouseEvent`].
pub(in crate::tui) fn to_tui_mouse_event(mouse: MouseEvent, area: Rect) -> Option<TuiMouseEvent> {
    let (kind, button, wheel_delta) = match mouse.kind {
        MouseEventKind::Down(btn) => (TuiMouseEventKind::Press, map_mouse_btn(btn), None),
        MouseEventKind::Up(btn) => (TuiMouseEventKind::Release, map_mouse_btn(btn), None),
        MouseEventKind::Drag(btn) => (TuiMouseEventKind::Drag, map_mouse_btn(btn), None),
        MouseEventKind::Moved => (TuiMouseEventKind::Move, TuiMouseButton::None, None),
        MouseEventKind::ScrollUp => (TuiMouseEventKind::Wheel, TuiMouseButton::None, Some(-1)),
        MouseEventKind::ScrollDown => (TuiMouseEventKind::Wheel, TuiMouseButton::None, Some(1)),
        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => return None,
    };
    Some(TuiMouseEvent {
        kind,
        button,
        x: i32::from(mouse.column) - i32::from(area.x),
        y: i32::from(mouse.row) - i32::from(area.y),
        screen_x: mouse.column,
        screen_y: mouse.row,
        width: area.width,
        height: area.height,
        shift: mouse.modifiers.contains(KeyModifiers::SHIFT),
        alt: mouse.modifiers.contains(KeyModifiers::ALT),
        ctrl: mouse.modifiers.contains(KeyModifiers::CONTROL),
        wheel_delta,
        click_count: None,
    })
}

fn map_mouse_btn(btn: MouseButton) -> TuiMouseButton {
    match btn {
        MouseButton::Left => TuiMouseButton::Left,
        MouseButton::Right => TuiMouseButton::Right,
        MouseButton::Middle => TuiMouseButton::Middle,
    }
}

/// Projects one transcript item at `index` into a domain-neutral [`TranscriptEntry`].
pub(in crate::tui) fn build_single_transcript_entry(
    app: &App,
    index: usize,
) -> Option<TranscriptEntry> {
    let item = app.transcript.get(index)?;
    let expanded = app.item_expanded(index);
    let kind = match item {
        TranscriptItem::User(text) => TranscriptEntryKind::User { text: text.clone() },
        TranscriptItem::Notice(text) => TranscriptEntryKind::Notice { text: text.clone() },
        TranscriptItem::Custom {
            entry,
            fallback,
            message,
        } => TranscriptEntryKind::Custom {
            entry: entry.clone(),
            fallback: fallback.clone(),
            is_message: *message,
        },
        TranscriptItem::Assistant {
            text,
            thinking,
            segments,
            streaming,
            error,
        } => TranscriptEntryKind::Assistant {
            text: text.clone(),
            thinking: thinking.clone(),
            segments: segments
                .iter()
                .map(|seg| match seg {
                    AssistantSegment::Thinking(s) => {
                        TranscriptAssistantSegment::Thinking(s.clone())
                    }
                    AssistantSegment::Text(s) => TranscriptAssistantSegment::Text(s.clone()),
                })
                .collect(),
            streaming: *streaming,
            error: error.clone(),
        },
        TranscriptItem::Tool {
            id,
            name,
            detail,
            input,
            output,
            render_result,
            state,
        } => TranscriptEntryKind::Tool {
            id: id.clone(),
            name: name.clone(),
            detail: detail.clone(),
            input: input.clone(),
            output: output.clone(),
            render_result: render_result.clone(),
            state: match state {
                ToolState::Pending => TranscriptToolState::Pending,
                ToolState::Running => TranscriptToolState::Running,
                ToolState::Succeeded => TranscriptToolState::Succeeded,
                ToolState::Failed(msg) => TranscriptToolState::Failed(msg.clone()),
            },
            started_elapsed_ms: app
                .tool_started_at
                .get(id)
                .map(|started| started.elapsed().as_millis() as u64),
            expanded,
            preview_diff: app
                .tool_edit_previews
                .get(id)
                .and_then(|entry| entry.preview.as_ref())
                .and_then(|res| res.as_ref().ok())
                .cloned(),
            has_extension_override: app
                .extension_surface
                .transcript_presentation(index)
                .is_some()
                || app.extension_surface.transcript_lines(index).is_some(),
        },
        TranscriptItem::Shell {
            command,
            output,
            excluded_from_context,
            state,
        } => TranscriptEntryKind::Shell {
            command: command.clone(),
            output: output.clone(),
            excluded_from_context: *excluded_from_context,
            state: match state {
                ShellState::Running => TranscriptShellState::Running,
                ShellState::Finished {
                    exit_code,
                    cancelled,
                    timed_out,
                    truncated,
                } => TranscriptShellState::Finished {
                    exit_code: *exit_code,
                    cancelled: *cancelled,
                    timed_out: *timed_out,
                    truncated: *truncated,
                },
                ShellState::Failed(msg) => TranscriptShellState::Failed(msg.clone()),
            },
        },
        TranscriptItem::CompactionSummary {
            tokens_before,
            summary,
        } => TranscriptEntryKind::CompactionSummary {
            tokens_before: *tokens_before,
            summary: summary.clone(),
        },
        TranscriptItem::BranchSummary { summary } => TranscriptEntryKind::BranchSummary {
            summary: summary.clone(),
        },
        TranscriptItem::SkillInvocation { name, content } => TranscriptEntryKind::SkillInvocation {
            name: name.clone(),
            content: content.clone(),
        },
    };
    let meta = app
        .transcript_meta
        .get(&index)
        .map(|m| TranscriptEntryMeta {
            timestamp_ms: m.timestamp_ms,
            provider: m.provider.clone(),
            model: m.model.clone(),
            duration_ms: m.duration_ms,
            output_tokens: m.output_tokens,
            stop_reason: m.stop_reason.clone(),
            has_tool_calls: m.has_tool_calls,
            is_error: m.is_error,
            expanded,
            skill_has_trailing_user: m.skill_has_trailing_user,
            message_key: m.message_key.clone(),
        })
        .unwrap_or(TranscriptEntryMeta {
            expanded,
            ..Default::default()
        });
    Some(TranscriptEntry { index, kind, meta })
}

/// Projects `App::transcript` and `App::transcript_meta` into domain-neutral [`TranscriptEntry`]s.
pub(in crate::tui) fn build_transcript_entries(app: &App) -> Vec<TranscriptEntry> {
    (0..app.transcript.len())
        .filter_map(|index| build_single_transcript_entry(app, index))
        .collect()
}

/// Renders one tool transcript entry through registered [`pi_plugin::ratatui::ToolWidgetRenderer`]s,
/// falling back to the host's stock presentation/card renderer.
#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn render_tool_via_registry(
    app: &App,
    index: usize,
    width: usize,
    expanded: bool,
    unframed: bool,
    appearance: TerminalAppearance,
    markdown_appearance: MarkdownAppearance,
    theme: &Theme,
) -> Option<super::view::RenderedTranscriptItem> {
    let entry = build_single_transcript_entry(app, index)?;
    let TranscriptEntryKind::Tool { ref name, .. } = entry.kind else {
        return None;
    };
    let expand_hint = app.expand_key_hint();
    let pad = if unframed {
        0
    } else {
        usize::from(app.ui_settings.output_pad)
    };
    let env = build_layout_env(app, width, pad, &expand_hint);
    let host = CliTuiHost::new(app, theme, appearance, markdown_appearance, None);
    let stock_next = |_entry: &TranscriptEntry,
                      req_width: usize,
                      req_expanded: bool,
                      req_unframed: bool,
                      _env: &TuiLayoutEnv<'_>,
                      _host: &dyn TuiHost| {
        let rendered = super::view::render_stock_tool_item(
            app,
            index,
            req_width,
            req_expanded,
            req_unframed,
            theme,
        );
        if rendered.lines.is_empty() {
            return None;
        }
        let background_spans = rendered
            .background
            .map(|bg| vec![(0, rendered.lines.len(), bg)])
            .unwrap_or_default();
        let attachments = HostBlockAttachments {
            links: Arc::new(rendered.links),
            images: Arc::new(rendered.images),
        };
        Some(RenderedView {
            lines: rendered.lines,
            spots: rendered.tui_spots,
            background_spans,
            host_attachments: Some(Arc::new(attachments)),
        })
    };
    let view = app.tui_registry.render_tool_widget(
        &entry,
        name,
        width,
        expanded,
        unframed,
        &env,
        &host,
        &stock_next,
    )?;
    Some(rendered_view_to_transcript_item(view))
}

/// Renders one custom message transcript entry through registered
/// [`pi_plugin::ratatui::MessageWidgetRenderer`]s, falling back to the host's stock renderer.
#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn render_message_via_registry(
    app: &App,
    index: usize,
    width: usize,
    appearance: TerminalAppearance,
    markdown_appearance: MarkdownAppearance,
    theme: &Theme,
) -> Option<super::view::RenderedTranscriptItem> {
    let entry = build_single_transcript_entry(app, index)?;
    let expand_hint = app.expand_key_hint();
    let pad = usize::from(app.ui_settings.output_pad);
    let env = build_layout_env(app, width, pad, &expand_hint);
    let host = CliTuiHost::new(app, theme, appearance, markdown_appearance, None);
    let stock_next = |_entry: &TranscriptEntry,
                      req_width: usize,
                      _env: &TuiLayoutEnv<'_>,
                      _host: &dyn TuiHost| {
        let rendered = super::view::render_stock_custom_message_item(app, index, req_width, theme);
        if rendered.lines.is_empty() {
            return None;
        }
        let background_spans = rendered
            .background
            .map(|bg| vec![(0, rendered.lines.len(), bg)])
            .unwrap_or_default();
        let attachments = HostBlockAttachments {
            links: Arc::new(rendered.links),
            images: Arc::new(rendered.images),
        };
        Some(RenderedView {
            lines: rendered.lines,
            spots: rendered.tui_spots,
            background_spans,
            host_attachments: Some(Arc::new(attachments)),
        })
    };
    let view = app
        .tui_registry
        .render_message_widget(&entry, width, &env, &host, &stock_next)?;
    Some(rendered_view_to_transcript_item(view))
}

fn rendered_view_to_transcript_item(view: RenderedView) -> super::view::RenderedTranscriptItem {
    let (links_arc, images_arc) = extract_attachments(&view.host_attachments);
    let background = if view.background_spans.len() == 1
        && view.background_spans[0].0 == 0
        && view.background_spans[0].1 == view.lines.len()
    {
        Some(view.background_spans[0].2)
    } else {
        None
    };
    super::view::RenderedTranscriptItem {
        lines: view.lines,
        background,
        links: (*links_arc).clone(),
        images: (*images_arc).clone(),
        tui_spots: view.spots,
    }
}

/// Builds the read-only [`TuiLayoutEnv`] for one render or hit-test pass.
pub(in crate::tui) fn build_layout_env<'a>(
    app: &'a App,
    width: usize,
    pad: usize,
    expand_hint: &'a str,
) -> TuiLayoutEnv<'a> {
    let prefs = app.ui_settings.presentation_preferences();
    TuiLayoutEnv {
        width,
        pad,
        tools_expanded: app.tools_expanded,
        hide_thinking: app.ui_settings.hide_thinking_block,
        is_running: app.is_running,
        animation_frame: app.animation_frame,
        now_ms: chrono::Utc::now().timestamp_millis(),
        hovered_spot: None,
        activities: &app.activities,
        density: prefs.density,
        icon_set: prefs.icon_set,
        active_provider: &app.provider,
        active_model: &app.model,
        expand_hint,
        code_block_indent: &app.ui_settings.code_block_indent,
        hyperlinks: super::terminal::supports_osc8_hyperlinks(),
        show_images: app.ui_settings.show_images
            && super::extensions::ExtensionSurface::image_protocol_supported(),
        cwd: &app.cwd,
        env: &app.runtime_env,
    }
}

/// Converts a `SharedSessionRecord` into a [`SessionEntryView`] for [`pi_plugin::ratatui::TuiLifecycleEvent`].
pub(in crate::tui) fn session_record_to_entry_view(
    record: &SharedSessionRecord,
) -> Option<SessionEntryView> {
    let kind = match record.entry.as_ref() {
        SessionEntry::Message(_) => SessionEntryKind::Message,
        SessionEntry::CustomMessage(_) => SessionEntryKind::CustomMessage,
        SessionEntry::ModelChange(_) => SessionEntryKind::ModelChange,
        SessionEntry::ThinkingLevelChange(_) => SessionEntryKind::ThinkingLevelChange,
        SessionEntry::ActiveToolsChange(_) => SessionEntryKind::ActiveToolsChange,
        SessionEntry::Compaction(_) => SessionEntryKind::Compaction,
        SessionEntry::BranchSummary(_) => SessionEntryKind::BranchSummary,
        SessionEntry::Custom(_) => SessionEntryKind::Custom,
        SessionEntry::ContextEdit(_) => SessionEntryKind::ContextEdit,
    };
    let raw = serde_json::value::to_raw_value(record.as_ref()).ok()?;
    SessionEntryView::from_shared_record(record.clone(), kind, Arc::from(raw)).ok()
}

/// Executes one [`TuiEffect`] against `App`, clipboard, and session handles.
/// Returns `true` if the host should trigger a generation `/reload`.
pub(in crate::tui) fn execute_tui_effect(
    effect: TuiEffect,
    app: &mut App,
    mut clipboard: Option<&mut dyn ClipboardWriter>,
    session: Option<&Arc<AgentSession>>,
) -> bool {
    let mut needs_reload = false;
    execute_tui_effect_inner(effect, app, &mut clipboard, session, &mut needs_reload);
    needs_reload
}

fn execute_tui_effect_inner(
    effect: TuiEffect,
    app: &mut App,
    clipboard: &mut Option<&mut dyn ClipboardWriter>,
    session: Option<&Arc<AgentSession>>,
    needs_reload: &mut bool,
) {
    match effect {
        TuiEffect::None => {}
        TuiEffect::Handled => {
            app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
        }
        TuiEffect::CopyToClipboard { text, notice } => {
            if let Some(cb) = clipboard.as_deref_mut() {
                match cb.set_text(&text) {
                    Ok(()) => {
                        app.flash(notice.as_deref().unwrap_or("Copied!"));
                        app.status = format!("Copied {} characters", text.chars().count());
                    }
                    Err(error) => {
                        app.status = format!("Copy failed: {error}");
                    }
                }
            }
            app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
        }
        TuiEffect::ToggleItem { transcript_index } => {
            app.toggle_item_expansion(transcript_index);
            app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
        }
        TuiEffect::PersistCustomEntry { custom_type, data } => {
            if let Some(session) = session
                && let Ok(raw) = serde_json::value::to_raw_value(&data)
            {
                let _ = session.append_custom_entry(&custom_type, Some(Arc::from(raw)));
            }
        }
        TuiEffect::RequestReload => {
            *needs_reload = true;
        }
        TuiEffect::Notify { message, .. } => {
            app.status = message;
        }
        TuiEffect::OpenUrl(url) => {
            super::controller::open_http_url_in_browser(&url);
        }
        TuiEffect::RunCommand(cmd) => {
            let trimmed = cmd.trim();
            if !trimmed.is_empty() {
                app.pending_tui_commands.push(trimmed.to_string());
                app.tui_ui_revision = app.tui_ui_revision.wrapping_add(1);
            }
        }
        TuiEffect::RequestRepaintAfterMs(ms) => {
            let deadline = Instant::now() + Duration::from_millis(ms.max(16));
            app.tui_effect_repaint_at = Some(
                app.tui_effect_repaint_at
                    .map_or(deadline, |existing| existing.min(deadline)),
            );
        }
        TuiEffect::Batch(effects) => {
            for item in effects {
                execute_tui_effect_inner(item, app, clipboard, session, needs_reload);
            }
        }
    }
}

/// Spawns a background `/reload` when a [`TuiEffect::RequestReload`] fires from an interactive
/// overlay or spot click.
pub(in crate::tui) fn spawn_tui_reload(
    app: &mut App,
    session: &Arc<AgentSession>,
    session_handle: &PiSession,
    effect_sender: &mpsc::UnboundedSender<super::slash_commands::EffectDone>,
) {
    super::slash_commands::spawn_reload_effect(app, session, session_handle, effect_sender);
}

/// Computes total vertical height requested by registered [`pi_plugin::ratatui::TuiRegionWidget`]s
/// for one [`TuiRegionPlacement`].
pub(in crate::tui) fn tui_regions_height(
    app: &App,
    placement: TuiRegionPlacement,
    width: u16,
    max_height: u16,
) -> u16 {
    let regions = app.tui_registry.regions_for(placement);
    if regions.is_empty() || width == 0 || max_height == 0 {
        return 0;
    }
    let appearance = app.effective_appearance();
    let theme = app.active_theme(appearance);
    let md_app = app.effective_markdown_appearance(appearance);
    let host = CliTuiHost::new(app, &theme, appearance, md_app, None);
    let expand_hint = app.expand_key_hint();
    let env = build_layout_env(
        app,
        usize::from(width),
        usize::from(app.ui_settings.output_pad),
        &expand_hint,
    );
    let mut total = 0u16;
    for region in regions {
        let h = region.desired_height(width, &env, &host);
        total = total.saturating_add(h).min(max_height);
    }
    total
}

/// Renders all registered [`pi_plugin::ratatui::TuiRegionWidget`]s for `placement` stacked inside `area`.
pub(in crate::tui) fn draw_tui_regions(
    app: &App,
    placement: TuiRegionPlacement,
    area: Rect,
    buf: &mut Buffer,
) {
    if area.is_empty() {
        return;
    }
    let regions = app.tui_registry.regions_for(placement);
    if regions.is_empty() {
        return;
    }
    let appearance = app.effective_appearance();
    let theme = app.active_theme(appearance);
    let md_app = app.effective_markdown_appearance(appearance);
    let host = CliTuiHost::new(app, &theme, appearance, md_app, None);
    let expand_hint = app.expand_key_hint();
    let env = build_layout_env(
        app,
        usize::from(area.width),
        usize::from(app.ui_settings.output_pad),
        &expand_hint,
    );
    let mut cursor_y = area.y;
    for region in regions {
        let remaining = area.bottom().saturating_sub(cursor_y);
        if remaining == 0 {
            break;
        }
        let h = region
            .desired_height(area.width, &env, &host)
            .min(remaining);
        if h == 0 {
            continue;
        }
        let sub = Rect::new(area.x, cursor_y, area.width, h);
        region.render(sub, buf, &env, &host);
        app.last_tui_region_areas
            .borrow_mut()
            .push((placement, region.id().to_string(), sub));
        cursor_y = cursor_y.saturating_add(h);
    }
}

/// Queries the hover cursor shape for any painted [`pi_plugin::ratatui::TuiRegionWidget`] at `(col, row)`.
pub(in crate::tui) fn tui_region_hover_cursor(app: &App, col: u16, row: u16) -> Option<TuiCursor> {
    let hit = app
        .last_tui_region_areas
        .borrow()
        .iter()
        .rev()
        .find(|(_, _, rect)| {
            !rect.is_empty()
                && col >= rect.x
                && col < rect.right()
                && row >= rect.y
                && row < rect.bottom()
        })
        .cloned()?;
    let (placement, id, rect) = hit;
    let region = app
        .tui_registry
        .regions_for(placement)
        .into_iter()
        .find(|r| r.id() == id)?;
    let appearance = app.effective_appearance();
    let theme = app.active_theme(appearance);
    let md_app = app.effective_markdown_appearance(appearance);
    let host = CliTuiHost::new(app, &theme, appearance, md_app, None);
    let expand_hint = app.expand_key_hint();
    let env = build_layout_env(
        app,
        usize::from(rect.width),
        usize::from(app.ui_settings.output_pad),
        &expand_hint,
    );
    let local_x = col.saturating_sub(rect.x);
    let local_y = row.saturating_sub(rect.y);
    Some(region.hover_cursor(local_x, local_y, rect, &env, &host))
}

/// Dispatches a mouse event to the painted [`pi_plugin::ratatui::TuiRegionWidget`] under `(mouse.column, mouse.row)`.
/// Returns `Some(effect)` when a region handled the event with a non-`None` [`TuiEffect`].
pub(in crate::tui) fn dispatch_tui_region_mouse(app: &App, mouse: MouseEvent) -> Option<TuiEffect> {
    let hit = app
        .last_tui_region_areas
        .borrow()
        .iter()
        .rev()
        .find(|(_, _, rect)| {
            !rect.is_empty()
                && mouse.column >= rect.x
                && mouse.column < rect.right()
                && mouse.row >= rect.y
                && mouse.row < rect.bottom()
        })
        .cloned()?;
    let (placement, id, rect) = hit;
    let region = app
        .tui_registry
        .regions_for(placement)
        .into_iter()
        .find(|r| r.id() == id)?;
    let tui_mouse = to_tui_mouse_event(mouse, rect)?;
    let appearance = app.effective_appearance();
    let theme = app.active_theme(appearance);
    let md_app = app.effective_markdown_appearance(appearance);
    let host = CliTuiHost::new(app, &theme, appearance, md_app, None);
    let expand_hint = app.expand_key_hint();
    let env = build_layout_env(
        app,
        usize::from(rect.width),
        usize::from(app.ui_settings.output_pad),
        &expand_hint,
    );
    let effect = region.handle_mouse(tui_mouse, rect, &env, &host);
    (!effect.is_none()).then_some(effect)
}

/// Collects non-empty top-border hint strings from registered [`pi_plugin::ratatui::TuiEditorHint`] providers.
pub(in crate::tui) fn collect_tui_editor_hints(app: &App, width: u16) -> Vec<String> {
    if !app.tui_registry.has_editor_hints() || width == 0 {
        return Vec::new();
    }
    let appearance = app.effective_appearance();
    let theme = app.active_theme(appearance);
    let md_app = app.effective_markdown_appearance(appearance);
    let host = CliTuiHost::new(app, &theme, appearance, md_app, None);
    let expand_hint = app.expand_key_hint();
    let env = build_layout_env(
        app,
        usize::from(width),
        usize::from(app.ui_settings.output_pad),
        &expand_hint,
    );
    app.tui_registry
        .editor_hints(&env, &host)
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Computes a clamped screen [`Rect`] for a [`pi_plugin::ratatui::TuiOverlayPlacement::Popover`]
/// anchored near `(anchor_x, anchor_y)`.
pub(in crate::tui) fn compute_popover_rect(
    root: Rect,
    anchor_x: u16,
    anchor_y: u16,
    max_width: u16,
    max_height: u16,
) -> Rect {
    if root.is_empty() {
        return Rect::default();
    }
    let width = max_width.max(4).min(root.width);
    let desired_h = max_height.max(3).min(root.height);
    let max_x = root.right().saturating_sub(width);
    let x = anchor_x.saturating_sub(2).clamp(root.x, max_x.max(root.x));

    let avail_above = anchor_y.saturating_sub(root.y);
    let avail_below = root.bottom().saturating_sub(anchor_y.saturating_add(1));
    let (y, height) = if avail_above >= desired_h {
        (anchor_y.saturating_sub(desired_h), desired_h)
    } else if avail_below >= desired_h {
        (anchor_y.saturating_add(1), desired_h)
    } else if avail_above >= avail_below && avail_above > 0 {
        let clamped_h = avail_above.min(root.height);
        (anchor_y.saturating_sub(clamped_h), clamped_h)
    } else if avail_below > 0 {
        let clamped_h = avail_below.min(root.height);
        (
            anchor_y
                .saturating_add(1)
                .min(root.bottom().saturating_sub(clamped_h)),
            clamped_h,
        )
    } else {
        (root.y, desired_h)
    };
    Rect::new(x, y, width, height)
}
