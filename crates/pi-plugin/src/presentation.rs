//! Frontend-agnostic semantic presentation IR and composable presenter middleware chain.
//!
//! Plugins describe transcript cards (tools and custom messages) using pure data values here—
//! never Ratatui widgets or ANSI escape sequences—while product frontends own terminal styling,
//! theme slot resolution, layout caching, animations, and hyperlinks.

use std::borrow::Cow;
use std::sync::Arc;

use pi_core::ToolCallId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::PluginId;
use crate::activity::ActivityLookup;

/// Built-in semantic theme colors mapped by each frontend to its active palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SemanticColor {
    Text,
    Muted,
    Dim,
    Accent,
    Info,
    Success,
    Warning,
    Error,
    Border,
    BorderAccent,
    BorderMuted,
    ThinkingText,
    ToolTitle,
    ToolOutput,
    CustomMessageLabel,
    CustomMessageText,
    ToolPendingBg,
    ToolSuccessBg,
    ToolErrorBg,
    CustomMessageBg,
    SelectedBg,
    BashMode,
    MdHeading,
    MdLink,
    MdLinkUrl,
    MdCode,
    MdCodeBlock,
    MdQuote,
    MdListBullet,
    ToolDiffAdded,
    ToolDiffRemoved,
    ToolDiffContext,
    SyntaxComment,
    SyntaxKeyword,
    SyntaxFunction,
    SyntaxVariable,
    SyntaxString,
    SyntaxNumber,
    SyntaxType,
    SyntaxOperator,
    SyntaxPunctuation,
}

/// Color reference supporting built-in semantic tokens, theme-customizable named slots with
/// guaranteed semantic fallbacks, and explicit RGB values for visualizations.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum StyleColor {
    Semantic {
        color: SemanticColor,
    },
    /// Theme-customizable slot (e.g. `"subagent.role.scout"`). Frontends check the active theme's
    /// optional `slots` map first and fall back to `fallback` automatically when unset.
    Slot {
        key: Cow<'static, str>,
        fallback: SemanticColor,
    },
    Rgb {
        r: u8,
        g: u8,
        b: u8,
    },
}

impl StyleColor {
    pub const fn semantic(color: SemanticColor) -> Self {
        Self::Semantic { color }
    }

    pub const fn slot(key: &'static str, fallback: SemanticColor) -> Self {
        Self::Slot {
            key: Cow::Borrowed(key),
            fallback,
        }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::Rgb { r, g, b }
    }
}

/// Typographic emphasis flags interpreted by frontends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StyleModifiers {
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

/// Complete frontend-agnostic style applied to one span, paragraph, or frame accent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ViewStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<StyleColor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<StyleColor>,
    #[serde(default)]
    pub modifiers: StyleModifiers,
}

impl ViewStyle {
    pub const fn new() -> Self {
        Self {
            fg: None,
            bg: None,
            modifiers: StyleModifiers {
                bold: false,
                italic: false,
                dim: false,
                underline: false,
                strikethrough: false,
            },
        }
    }

    pub const fn fg(color: StyleColor) -> Self {
        Self {
            fg: Some(color),
            bg: None,
            modifiers: StyleModifiers {
                bold: false,
                italic: false,
                dim: false,
                underline: false,
                strikethrough: false,
            },
        }
    }

    pub const fn semantic(color: SemanticColor) -> Self {
        Self::fg(StyleColor::Semantic { color })
    }

    pub const fn slot(key: &'static str, fallback: SemanticColor) -> Self {
        Self::fg(StyleColor::slot(key, fallback))
    }

    pub const fn bold(mut self) -> Self {
        self.modifiers.bold = true;
        self
    }

    pub const fn italic(mut self) -> Self {
        self.modifiers.italic = true;
        self
    }

    pub const fn dim(mut self) -> Self {
        self.modifiers.dim = true;
        self
    }

    pub const fn underline(mut self) -> Self {
        self.modifiers.underline = true;
        self
    }

    pub fn with_bg(mut self, color: StyleColor) -> Self {
        self.bg = Some(color);
        self
    }
}

/// One styled inline text run inside a [`ViewLine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewSpan {
    pub text: String,
    #[serde(default)]
    pub style: ViewStyle,
}

impl ViewSpan {
    pub fn raw(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: ViewStyle::default(),
        }
    }

    pub fn styled(text: impl Into<String>, style: ViewStyle) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

/// One logical line composed of inline styled spans.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewLine {
    pub spans: Vec<ViewSpan>,
}

impl ViewLine {
    pub fn new(spans: Vec<ViewSpan>) -> Self {
        Self { spans }
    }

    pub fn push(&mut self, span: ViewSpan) {
        self.spans.push(span);
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
}

/// Semantic status glyph. Frontends animate [`StatusIcon::Spinner`] locally at their own frame
/// rate without re-invoking plugins on animation ticks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum StatusIcon {
    Spinner {
        #[serde(default)]
        style: ViewStyle,
    },
    Symbol {
        glyph: Cow<'static, str>,
        #[serde(default)]
        style: ViewStyle,
    },
}

impl StatusIcon {
    pub fn spinner(style: ViewStyle) -> Self {
        Self::Spinner { style }
    }

    pub fn symbol(glyph: &'static str, style: ViewStyle) -> Self {
        Self::Symbol {
            glyph: Cow::Borrowed(glyph),
            style,
        }
    }
}

/// Outer framing of a transcript card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FrameStyle {
    Plain,
    Boxed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bg: Option<StyleColor>,
    },
    /// Left vertical rail (`│`), used by tree/subagent cards.
    Rail {
        color: StyleColor,
    },
    /// Four-sided transparent rounded box with a plain string title.
    Bordered {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        color: StyleColor,
    },
}

/// Recursive tree row rendered with `├─` / `└─` / `│` guide rails in TUI or nested lists in GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<StatusIcon>,
    pub label: ViewLine,
    #[serde(default)]
    pub body: Vec<ViewBlock>,
    #[serde(default)]
    pub children: Vec<TreeNode>,
}

impl TreeNode {
    pub fn leaf(icon: Option<StatusIcon>, label: ViewLine) -> Self {
        Self {
            icon,
            label,
            body: Vec::new(),
            children: Vec::new(),
        }
    }

    pub fn with_body(mut self, body: Vec<ViewBlock>) -> Self {
        self.body = body;
        self
    }

    pub fn with_children(mut self, children: Vec<TreeNode>) -> Self {
        self.children = children;
        self
    }

    pub fn contains_spinner(&self) -> bool {
        matches!(self.icon, Some(StatusIcon::Spinner { .. }))
            || self.body.iter().any(ViewBlock::contains_spinner)
            || self.children.iter().any(Self::contains_spinner)
    }
}

/// Composable body blocks inside a [`Presentation`] card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ViewBlock {
    Line(ViewLine),
    Paragraph {
        text: String,
        #[serde(default)]
        style: ViewStyle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_lines: Option<usize>,
        /// When `true`, truncates from the head so the last `max_lines` wrapped lines remain
        /// visible (e.g. shell output tail), emitting an `earlier lines` hint above them.
        #[serde(default)]
        tail: bool,
    },
    Markdown {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_lines: Option<usize>,
    },
    Code {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_line: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_lines: Option<usize>,
    },
    Diff {
        diff: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_changed_line: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_lines: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_lines: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        split: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        split_min_width: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_expand_hint: Option<bool>,
    },
    Tree {
        nodes: Vec<TreeNode>,
    },
    Image {
        mime_type: String,
        data: String,
        #[serde(default)]
        alt: String,
    },
    KeyValues {
        entries: Vec<(String, String)>,
    },
}

impl ViewBlock {
    pub fn contains_spinner(&self) -> bool {
        match self {
            Self::Tree { nodes } => nodes.iter().any(TreeNode::contains_spinner),
            _ => false,
        }
    }
}

/// Complete frontend-agnostic presentation of one transcript item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Presentation {
    pub frame: FrameStyle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<StatusIcon>,
    pub header: ViewLine,
    #[serde(default)]
    pub body: Vec<ViewBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<ViewLine>,
    #[serde(default)]
    pub collapsible: bool,
}

impl Presentation {
    pub fn contains_spinner(&self) -> bool {
        matches!(self.icon, Some(StatusIcon::Spinner { .. }))
            || self.body.iter().any(ViewBlock::contains_spinner)
    }
}

/// User display-density preference forwarded to presenters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PresentationDensity {
    Compact,
    #[default]
    Comfortable,
}

/// User icon-set preference forwarded to presenters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PresentationIconSet {
    #[default]
    Unicode,
    Ascii,
    Nerd,
}

/// Shared visual preferences available to every presenter without coupling plugins to settings files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PresentationPreferences {
    pub density: PresentationDensity,
    pub icon_set: PresentationIconSet,
}

/// Read-only inputs for rendering one tool call transcript item.
pub struct ToolPresentationContext<'a> {
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a str,
    pub args: &'a Value,
    /// Optional fallback summary when historical sessions omit raw JSON arguments.
    pub fallback_detail: Option<&'a str>,
    pub fallback_output: Option<&'a str>,
    pub render_result: Option<&'a Value>,
    /// Optional frontend-computed pre-execution preview payload (e.g. streaming edit diff).
    pub preview: Option<&'a Value>,
    pub is_pending: bool,
    pub is_running: bool,
    pub is_error: bool,
    pub error_message: Option<&'a str>,
    pub duration_ms: Option<f64>,
    pub cwd: &'a str,
    pub expanded: bool,
    pub expand_hint: &'a str,
    pub width: usize,
    pub activities: &'a dyn ActivityLookup,
    pub preferences: PresentationPreferences,
}

impl<'a> ToolPresentationContext<'a> {
    pub fn is_partial(&self) -> bool {
        self.is_pending || self.is_running
    }

    pub fn details(&self) -> Option<&'a Value> {
        self.render_result.and_then(|res| res.get("details"))
    }
}

/// Read-only inputs for rendering one custom message transcript item.
pub struct MessagePresentationContext<'a> {
    pub custom_type: &'a str,
    pub entry: &'a Value,
    pub fallback: &'a str,
    pub expanded: bool,
    pub expand_hint: &'a str,
    pub width: usize,
    pub activities: &'a dyn ActivityLookup,
    pub preferences: PresentationPreferences,
}

impl<'a> MessagePresentationContext<'a> {
    pub fn details(&self) -> Option<&'a Value> {
        self.entry.get("details")
    }
}

/// Middleware-style presenter for tool transcript items.
///
/// Later-registered presenters run first and may return a fresh [`Presentation`], delegate to
/// `next()`, or invoke `next()` and transform the resulting [`Presentation`] (for example swapping
/// `FrameStyle` or adding custom metadata badges).
pub trait ToolPresenter: Send + Sync {
    /// Fast predicate used by frontends to decide whether this presenter handles `tool_name`.
    fn matches_tool(&self, tool_name: &str) -> bool;

    /// Reports whether settled presentations for `tool_name` read live [`ActivityLookup`] snapshots
    /// and should therefore re-render when background activity state or spinner ticks advance.
    fn subscribes_to_activities(&self, _tool_name: &str) -> bool {
        false
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation>;
}

/// Middleware-style presenter for custom message transcript items.
pub trait MessagePresenter: Send + Sync {
    /// Fast predicate used by frontends to decide whether this presenter handles `custom_type`.
    fn matches_custom_type(&self, custom_type: &str) -> bool;

    /// Reports whether items of `custom_type` support per-item collapse/expand toggling.
    fn is_collapsible(&self, _custom_type: &str, _entry: &Value) -> bool {
        true
    }

    /// Reports whether presentations for `custom_type` read live [`ActivityLookup`] snapshots.
    fn subscribes_to_activities(&self, _custom_type: &str) -> bool {
        false
    }

    fn present_custom_message(
        &self,
        ctx: &MessagePresentationContext<'_>,
        next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation>;
}

#[derive(Clone)]
struct RegisteredToolPresenter {
    _owner: PluginId,
    presenter: Arc<dyn ToolPresenter>,
}

#[derive(Clone)]
struct RegisteredMessagePresenter {
    _owner: PluginId,
    presenter: Arc<dyn MessagePresenter>,
}

/// Frozen generation-local presenter registry queried synchronously by product frontends.
#[derive(Default, Clone)]
pub struct PresentationRegistry {
    tool_presenters: Vec<RegisteredToolPresenter>,
    message_presenters: Vec<RegisteredMessagePresenter>,
}

impl std::fmt::Debug for PresentationRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PresentationRegistry")
            .field("tool_presenters", &self.tool_presenters.len())
            .field("message_presenters", &self.message_presenters.len())
            .finish()
    }
}

impl PresentationRegistry {
    /// Builds an immutable [`PresentationRegistry`] from registered presenter entries.
    pub fn from_registered(
        tool_presenters: Vec<(PluginId, Arc<dyn ToolPresenter>)>,
        message_presenters: Vec<(PluginId, Arc<dyn MessagePresenter>)>,
    ) -> Self {
        Self {
            tool_presenters: tool_presenters
                .into_iter()
                .map(|(owner, presenter)| RegisteredToolPresenter {
                    _owner: owner,
                    presenter,
                })
                .collect(),
            message_presenters: message_presenters
                .into_iter()
                .map(|(owner, presenter)| RegisteredMessagePresenter {
                    _owner: owner,
                    presenter,
                })
                .collect(),
        }
    }

    pub fn has_tool_presenter(&self, tool_name: &str) -> bool {
        self.tool_presenters
            .iter()
            .any(|entry| entry.presenter.matches_tool(tool_name))
    }

    pub fn tool_presenter_uses_activities(&self, tool_name: &str) -> bool {
        self.tool_presenters.iter().any(|entry| {
            entry.presenter.matches_tool(tool_name)
                && entry.presenter.subscribes_to_activities(tool_name)
        })
    }

    pub fn has_message_presenter(&self, custom_type: &str) -> bool {
        self.message_presenters
            .iter()
            .any(|entry| entry.presenter.matches_custom_type(custom_type))
    }

    pub fn message_presenter_uses_activities(&self, custom_type: &str) -> bool {
        self.message_presenters.iter().any(|entry| {
            entry.presenter.matches_custom_type(custom_type)
                && entry.presenter.subscribes_to_activities(custom_type)
        })
    }

    pub fn is_custom_message_collapsible(&self, custom_type: &str, entry: &Value) -> bool {
        self.message_presenters.iter().any(|reg| {
            reg.presenter.matches_custom_type(custom_type)
                && reg.presenter.is_collapsible(custom_type, entry)
        })
    }

    /// Runs matching tool presenters in reverse registration order (last registered outermost)
    /// so later/user plugins can override or wrap earlier/built-in presenters via `next()`.
    pub fn present_tool(&self, ctx: &ToolPresentationContext<'_>) -> Option<Presentation> {
        let chain: Vec<&Arc<dyn ToolPresenter>> = self
            .tool_presenters
            .iter()
            .filter(|entry| entry.presenter.matches_tool(ctx.tool_name))
            .map(|entry| &entry.presenter)
            .collect();
        invoke_tool_chain(&chain, ctx)
    }

    /// Runs matching custom-message presenters in reverse registration order via `next()`.
    pub fn present_custom_message(
        &self,
        ctx: &MessagePresentationContext<'_>,
    ) -> Option<Presentation> {
        let chain: Vec<&Arc<dyn MessagePresenter>> = self
            .message_presenters
            .iter()
            .filter(|entry| entry.presenter.matches_custom_type(ctx.custom_type))
            .map(|entry| &entry.presenter)
            .collect();
        invoke_message_chain(&chain, ctx)
    }
}

fn invoke_tool_chain(
    chain: &[&Arc<dyn ToolPresenter>],
    ctx: &ToolPresentationContext<'_>,
) -> Option<Presentation> {
    let (last, rest) = chain.split_last()?;
    let next = || invoke_tool_chain(rest, ctx);
    last.present_tool(ctx, &next)
}

fn invoke_message_chain(
    chain: &[&Arc<dyn MessagePresenter>],
    ctx: &MessagePresentationContext<'_>,
) -> Option<Presentation> {
    let (last, rest) = chain.split_last()?;
    let next = || invoke_message_chain(rest, ctx);
    last.present_custom_message(ctx, &next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::EmptyActivityLookup;
    use serde_json::json;

    struct BasePresenter;
    impl ToolPresenter for BasePresenter {
        fn matches_tool(&self, tool_name: &str) -> bool {
            tool_name == "spawn_agent"
        }

        fn present_tool(
            &self,
            _ctx: &ToolPresentationContext<'_>,
            _next: &dyn Fn() -> Option<Presentation>,
        ) -> Option<Presentation> {
            Some(Presentation {
                frame: FrameStyle::Rail {
                    color: StyleColor::slot("subagent.rail.idle", SemanticColor::BorderMuted),
                },
                icon: Some(StatusIcon::symbol(
                    "✓",
                    ViewStyle::semantic(SemanticColor::Success),
                )),
                header: ViewLine::new(vec![ViewSpan::raw("base")]),
                body: Vec::new(),
                footer: None,
                collapsible: true,
            })
        }
    }

    struct ThemeWrapperPresenter;
    impl ToolPresenter for ThemeWrapperPresenter {
        fn matches_tool(&self, _tool_name: &str) -> bool {
            true
        }

        fn present_tool(
            &self,
            _ctx: &ToolPresentationContext<'_>,
            next: &dyn Fn() -> Option<Presentation>,
        ) -> Option<Presentation> {
            let mut doc = next()?;
            doc.frame = FrameStyle::Bordered {
                title: Some("custom".to_string()),
                color: StyleColor::semantic(SemanticColor::Accent),
            };
            doc.header.push(ViewSpan::raw(" [wrapped]"));
            Some(doc)
        }
    }

    #[test]
    fn presenter_middleware_chain_allows_wrapping_and_transforming_base_ir() {
        let registry = PresentationRegistry::from_registered(
            vec![
                (PluginId::new("subagents"), Arc::new(BasePresenter)),
                (
                    PluginId::new("custom-theme-pack"),
                    Arc::new(ThemeWrapperPresenter),
                ),
            ],
            Vec::new(),
        );
        let call_id = ToolCallId::new("call-1");
        let args = json!({});
        let empty = EmptyActivityLookup;
        let ctx = ToolPresentationContext {
            tool_call_id: &call_id,
            tool_name: "spawn_agent",
            args: &args,
            fallback_detail: None,
            fallback_output: None,
            render_result: None,
            preview: None,
            is_pending: false,
            is_running: false,
            is_error: false,
            error_message: None,
            duration_ms: None,
            cwd: ".",
            expanded: false,
            expand_hint: "ctrl+o",
            width: 80,
            activities: &empty,
            preferences: PresentationPreferences::default(),
        };
        let doc = registry.present_tool(&ctx).expect("wrapped presentation");
        assert!(matches!(doc.frame, FrameStyle::Bordered { .. }));
        assert_eq!(doc.header.spans.len(), 2);
        assert_eq!(doc.header.spans[0].text, "base");
        assert_eq!(doc.header.spans[1].text, " [wrapped]");
    }

    #[test]
    fn presentation_ir_round_trips_every_variant_through_serde_json() {
        let full = Presentation {
            frame: FrameStyle::Bordered {
                title: Some("demo".to_string()),
                color: StyleColor::slot("tool.path", SemanticColor::Accent),
            },
            icon: Some(StatusIcon::spinner(
                ViewStyle::semantic(SemanticColor::Accent).bold(),
            )),
            header: ViewLine::new(vec![
                ViewSpan::styled("tool", ViewStyle::semantic(SemanticColor::ToolTitle).bold()),
                ViewSpan::styled(" path", ViewStyle::fg(StyleColor::rgb(0x12, 0x34, 0x56))),
            ]),
            body: vec![
                ViewBlock::Line(ViewLine::new(vec![ViewSpan::raw("line")])),
                ViewBlock::Paragraph {
                    text: "tail output".to_string(),
                    style: ViewStyle::semantic(SemanticColor::ToolOutput),
                    max_lines: Some(5),
                    tail: true,
                },
                ViewBlock::Markdown {
                    text: "**bold**".to_string(),
                    max_lines: Some(10),
                },
                ViewBlock::Code {
                    code: "let x = 1;".to_string(),
                    language: Some("rs".to_string()),
                    start_line: Some(1),
                    max_lines: Some(4),
                },
                ViewBlock::Diff {
                    diff: "-1 a\n+1 b".to_string(),
                    first_changed_line: Some(1),
                    file_path: Some("src/lib.rs".to_string()),
                    max_lines: Some(20),
                    context_lines: Some(4),
                    split: Some(true),
                    split_min_width: Some(72),
                    show_expand_hint: Some(true),
                },
                ViewBlock::Tree {
                    nodes: vec![TreeNode::leaf(
                        Some(StatusIcon::symbol(
                            "✓",
                            ViewStyle::semantic(SemanticColor::Success),
                        )),
                        ViewLine::new(vec![ViewSpan::raw("child")]),
                    )],
                },
                ViewBlock::Image {
                    mime_type: "image/png".to_string(),
                    data: "AAAA".to_string(),
                    alt: "preview".to_string(),
                },
                ViewBlock::KeyValues {
                    entries: vec![("scope".to_string(), "global".to_string())],
                },
            ],
            footer: Some(ViewLine::new(vec![ViewSpan::styled(
                "(ctrl+o to expand)",
                ViewStyle::semantic(SemanticColor::Dim),
            )])),
            collapsible: true,
        };
        let encoded = serde_json::to_value(&full).expect("Presentation serializes to JSON");
        assert_eq!(encoded["frame"]["kind"], "bordered");
        assert_eq!(encoded["frame"]["color"]["type"], "slot");
        assert_eq!(encoded["icon"]["kind"], "spinner");
        assert_eq!(encoded["icon"]["style"]["fg"]["type"], "semantic");
        assert_eq!(encoded["icon"]["style"]["fg"]["color"], "accent");
        assert_eq!(encoded["body"][0]["type"], "line");
        assert_eq!(encoded["body"][1]["maxLines"], 5);
        assert_eq!(encoded["body"][2]["maxLines"], 10);
        assert_eq!(encoded["body"][3]["startLine"], 1);
        assert_eq!(encoded["body"][3]["maxLines"], 4);
        assert_eq!(encoded["body"][4]["firstChangedLine"], 1);
        assert_eq!(encoded["body"][4]["filePath"], "src/lib.rs");
        assert_eq!(encoded["body"][6]["mimeType"], "image/png");
        let decoded: Presentation =
            serde_json::from_value(encoded).expect("Presentation deserializes from JSON");
        assert_eq!(decoded, full);
    }
}
