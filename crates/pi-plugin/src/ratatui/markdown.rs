//! Markdown rendering options, diff requests, and composable [`MarkdownMiddleware`].

use ratatui_core::style::Style;
use ratatui_core::text::Span;

use super::{RenderedView, TuiHost, TuiSpotKey, TuiTheme};

/// Options passed to [`TuiHost::render_markdown`].
#[derive(Debug, Clone, Copy)]
pub struct MarkdownOpts<'a> {
    pub width: Option<usize>,
    pub padding_x: usize,
    pub padding_y: usize,
    pub code_block_indent: &'a str,
    pub default_style: Option<Style>,
    pub hyperlinks: bool,
    pub streaming: bool,
    pub allow_mermaid: bool,
    pub show_images: bool,
    /// Prefix used when generating deterministic interactive spot IDs (e.g. copy chips).
    pub chip_prefix: Option<&'a str>,
    /// Whether registered [`MarkdownMiddleware`] hooks should run for this call.
    pub run_middleware: bool,
}

impl Default for MarkdownOpts<'_> {
    fn default() -> Self {
        Self {
            width: None,
            padding_x: 0,
            padding_y: 0,
            code_block_indent: "  ",
            default_style: None,
            hyperlinks: true,
            streaming: false,
            allow_mermaid: true,
            show_images: true,
            chip_prefix: None,
            run_middleware: true,
        }
    }
}

/// Read-only context provided to [`MarkdownMiddleware`] callbacks.
pub struct MarkdownContext<'a> {
    pub width: Option<usize>,
    pub code_block_indent: &'a str,
    pub chip_prefix: &'a str,
    /// Monotonic index of the current fenced code block or blockquote within this document.
    pub block_index: usize,
    /// True when rendering inside a nested container (such as a blockquote).
    pub nested: bool,
    pub hovered_spot: Option<&'a TuiSpotKey>,
    pub theme: &'a dyn TuiTheme,
}

/// Request passed to [`TuiHost::render_diff`].
#[derive(Debug, Clone, Copy)]
pub struct DiffRenderRequest<'a> {
    pub diff: &'a str,
    pub file_path: Option<&'a str>,
    pub width: usize,
    pub split: bool,
    pub split_min_width: usize,
    pub max_lines: Option<usize>,
    pub context_lines: Option<usize>,
    pub show_expand_hint: bool,
}

/// Composable hook over the host's Markdown renderer.
///
/// Plugins use this to rewrite Markdown before parsing (e.g. LaTeX environments),
/// augment inline spans (e.g. hex color swatches), customize fenced code blocks
/// (e.g. ruled headers, copy chips, split diffs, LaTeX previews), or decorate blockquotes.
pub trait MarkdownMiddleware: Send + Sync {
    /// Monotonic revision bumped whenever config/visual state affecting Markdown output changes.
    fn revision(&self) -> u64 {
        0
    }

    /// Optional source rewrite before Markdown block parsing.
    fn preprocess(&self, _source: &str, _ctx: &MarkdownContext<'_>) -> Option<String> {
        None
    }

    /// Transforms inline spans inside paragraphs, headings, lists, and tables.
    fn transform_inline(
        &self,
        spans: Vec<Span<'static>>,
        _ctx: &MarkdownContext<'_>,
    ) -> Vec<Span<'static>> {
        spans
    }

    /// Optionally renders a fenced code block (returning `None` falls through to the next hook
    /// or stock renderer).
    fn render_code_block(
        &self,
        _lang: &str,
        _code: &str,
        _ctx: &MarkdownContext<'_>,
        _host: &dyn TuiHost,
    ) -> Option<RenderedView> {
        None
    }

    /// Decorates a rendered blockquote (for example attaching a hover/copy chip spot).
    fn decorate_blockquote(
        &self,
        _quote_text: &str,
        rendered: RenderedView,
        _ctx: &MarkdownContext<'_>,
        _host: &dyn TuiHost,
    ) -> RenderedView {
        rendered
    }
}
