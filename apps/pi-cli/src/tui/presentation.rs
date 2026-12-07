//! Generic frontend renderer for [`pi_plugin::Presentation`] IR and [`pi_plugin::ActivitySnapshot`]s.
//!
//! Zero plugin-specific or subagent-specific hardcoding lives here: any feature plugin or
//! third-party presenter middleware emits pure semantic [`Presentation`] values and background
//! [`ActivitySnapshot`]s, and this module renders them through the active [`theme::Theme`] with
//! full support for Markdown, OSC-8 hyperlinks, inline images, syntax-highlighted code, diffs,
//! recursive trees, and 256-color quantization.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use pi_core::ToolCallId;
use pi_plugin::{
    ActivityId, ActivityLookup, ActivitySnapshot, FrameStyle, Presentation, PresentationDensity,
    PresentationIconSet, PresentationPreferences, StatusIcon, TreeNode, ViewBlock, ViewLine,
};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::diff::replace_tabs;
use super::theme::{FgToken, Theme};
use super::view::RenderedTranscriptItem;

const SPINNER_FRAMES_UNICODE: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_FRAMES_ASCII: [&str; 4] = ["-", "\\", "|", "/"];
const TOOL_IMAGE_ROWS: u16 = 10;

#[derive(Clone, Copy)]
struct RenderChrome {
    rail_cont: &'static str,
    branch_mid: &'static str,
    branch_end: &'static str,
    code_sep: &'static str,
    ellipsis: &'static str,
    dot_sep: &'static str,
    top_left: &'static str,
    top_right: &'static str,
    bot_left: &'static str,
    bot_right: &'static str,
    horiz: &'static str,
    vert_left: &'static str,
    vert_right: &'static str,
    spinner: &'static [&'static str],
}

impl RenderChrome {
    fn from_icon_set(icon_set: PresentationIconSet) -> Self {
        match icon_set {
            PresentationIconSet::Ascii => Self {
                rail_cont: "|  ",
                branch_mid: "+- ",
                branch_end: "`- ",
                code_sep: " | ",
                ellipsis: "...",
                dot_sep: " | ",
                top_left: "+",
                top_right: "+",
                bot_left: "+",
                bot_right: "+",
                horiz: "-",
                vert_left: "| ",
                vert_right: " |",
                spinner: &SPINNER_FRAMES_ASCII,
            },
            PresentationIconSet::Unicode | PresentationIconSet::Nerd => Self {
                rail_cont: "│  ",
                branch_mid: "├─ ",
                branch_end: "└─ ",
                code_sep: " │ ",
                ellipsis: "…",
                dot_sep: " · ",
                top_left: "╭",
                top_right: "╮",
                bot_left: "╰",
                bot_right: "╯",
                horiz: "─",
                vert_left: "│ ",
                vert_right: " │",
                spinner: &SPINNER_FRAMES_UNICODE,
            },
        }
    }
}

/// Domain-neutral summary of active background activities for editor borders and working banners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) struct ActivityBorderSummary {
    pub(in crate::tui) count: usize,
    pub(in crate::tui) singular_kind: String,
    pub(in crate::tui) plural_kind: String,
    pub(in crate::tui) detail: String,
}

impl ActivityBorderSummary {
    pub(in crate::tui) fn kind_word(&self) -> &str {
        if self.count == 1 {
            &self.singular_kind
        } else {
            &self.plural_kind
        }
    }

    pub(in crate::tui) fn capitalized_singular(&self) -> String {
        let mut chars = self.singular_kind.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            None => "Activity".to_string(),
        }
    }
}

/// Session-scoped store of plugin-published [`ActivitySnapshot`]s held by the TUI [`super::App`].
#[derive(Debug, Default, Clone)]
pub(in crate::tui) struct ActivityState {
    items: BTreeMap<ActivityId, ActivitySnapshot>,
    by_tool_call: HashMap<ToolCallId, ActivityId>,
    revision: u64,
}

impl ActivityState {
    pub(in crate::tui) fn from_snapshots(snapshots: &[ActivitySnapshot]) -> Self {
        let mut state = Self::default();
        for snapshot in snapshots {
            state.insert_raw(snapshot.clone());
        }
        if !state.items.is_empty() {
            state.revision = 1;
        }
        state
    }

    pub(in crate::tui) fn sync_from_snapshot(&mut self, snapshots: &[ActivitySnapshot]) {
        if snapshots.len() == self.items.len()
            && snapshots
                .iter()
                .all(|snap| self.items.get(&snap.id).is_some_and(|cur| cur == snap))
        {
            return;
        }
        self.items.clear();
        self.by_tool_call.clear();
        for snapshot in snapshots {
            self.insert_raw(snapshot.clone());
        }
        self.bump_revision();
    }

    pub(in crate::tui) fn upsert(&mut self, activity: ActivitySnapshot) {
        if self
            .items
            .get(&activity.id)
            .is_some_and(|current| current == &activity)
        {
            return;
        }
        self.insert_raw(activity);
        self.bump_revision();
    }

    pub(in crate::tui) fn remove(&mut self, id: &ActivityId) {
        if let Some(removed) = self.items.remove(id) {
            if let Some(call_id) = removed.linked_tool_call_id {
                self.by_tool_call.remove(&call_id);
            }
            self.bump_revision();
        }
    }

    pub(in crate::tui) fn revision(&self) -> u64 {
        self.revision
    }

    pub(in crate::tui) fn has_spinning(&self) -> bool {
        self.items
            .values()
            .any(|activity| activity.status.is_spinning())
    }

    pub(in crate::tui) fn max_running_elapsed_secs(&self) -> u64 {
        let now = unix_now_ms();
        self.items
            .values()
            .filter(|activity| activity.status.is_spinning())
            .filter_map(|activity| activity.started_at_ms)
            .map(|start| now.saturating_sub(start) / 1_000)
            .max()
            .unwrap_or(0)
    }

    pub(in crate::tui) fn active_border_summary(
        &self,
        max_labels: usize,
    ) -> Option<ActivityBorderSummary> {
        let mut active: Vec<&ActivitySnapshot> = self
            .items
            .values()
            .filter(|activity| activity.status.is_in_flight())
            .collect();
        if active.is_empty() {
            return None;
        }
        active.sort_by(|left, right| {
            left.started_at_ms
                .unwrap_or(u64::MAX)
                .cmp(&right.started_at_ms.unwrap_or(u64::MAX))
                .then_with(|| left.id.cmp(&right.id))
        });

        let first_kind = active[0].kind.trim();
        let shared_kind = (!first_kind.is_empty()
            && active
                .iter()
                .all(|activity| activity.kind.trim() == first_kind))
        .then_some(first_kind);
        let singular_kind = shared_kind.unwrap_or("activity").to_string();
        let plural_kind = pluralize_kind(&singular_kind);

        let limit = max_labels.max(1);
        let mut labels: Vec<String> = active
            .iter()
            .take(limit)
            .map(|activity| {
                activity
                    .status_bar_label
                    .as_deref()
                    .filter(|label| !label.trim().is_empty())
                    .or_else(|| {
                        activity
                            .status_bar_compact_label
                            .as_deref()
                            .filter(|label| !label.trim().is_empty())
                    })
                    .unwrap_or(activity.kind.as_str())
                    .to_string()
            })
            .collect();
        if active.len() > limit {
            labels.push(format!("+{}", active.len() - limit));
        }

        Some(ActivityBorderSummary {
            count: active.len(),
            singular_kind,
            plural_kind,
            detail: labels.join(", "),
        })
    }

    fn insert_raw(&mut self, activity: ActivitySnapshot) {
        if let Some(previous) = self.items.get(&activity.id)
            && let Some(prev_call) = &previous.linked_tool_call_id
            && activity.linked_tool_call_id.as_ref() != Some(prev_call)
        {
            self.by_tool_call.remove(prev_call);
        }
        if let Some(call_id) = &activity.linked_tool_call_id {
            self.by_tool_call
                .insert(call_id.clone(), activity.id.clone());
        }
        self.items.insert(activity.id.clone(), activity);
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1).max(1);
    }
}

impl ActivityLookup for ActivityState {
    fn get(&self, id: &ActivityId) -> Option<&ActivitySnapshot> {
        self.items.get(id)
    }

    fn by_tool_call(&self, tool_call_id: &ToolCallId) -> Option<&ActivitySnapshot> {
        let id = self.by_tool_call.get(tool_call_id)?;
        self.items.get(id)
    }

    fn all(&self) -> Vec<&ActivitySnapshot> {
        self.items.values().collect()
    }
}

fn pluralize_kind(singular: &str) -> String {
    if let Some(stem) = singular.strip_suffix('y')
        && !stem.ends_with(['a', 'e', 'i', 'o', 'u'])
    {
        return format!("{stem}ies");
    }
    if singular.ends_with('s') || singular.ends_with('x') {
        return format!("{singular}es");
    }
    format!("{singular}s")
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(in crate::tui) struct PresentationRenderCtx<'a> {
    pub(in crate::tui) pad: usize,
    pub(in crate::tui) width: usize,
    pub(in crate::tui) expand_hint: &'a str,
    pub(in crate::tui) code_indent: &'a str,
    pub(in crate::tui) hyperlinks: bool,
    pub(in crate::tui) mermaid_mode: pi_settings::MermaidModeSetting,
    pub(in crate::tui) show_images: bool,
    pub(in crate::tui) animation_frame: usize,
    pub(in crate::tui) preferences: PresentationPreferences,
    pub(in crate::tui) theme: &'a Theme,
}

#[derive(Default)]
struct RenderedAccumulator {
    lines: Vec<Line<'static>>,
    links: Vec<crate::markdown::RenderedLink>,
    images: Vec<crate::markdown::RenderedImage>,
    hidden_lines: usize,
}

pub(in crate::tui) fn render_presentation(
    doc: &Presentation,
    ctx: &PresentationRenderCtx<'_>,
) -> RenderedTranscriptItem {
    match &doc.frame {
        FrameStyle::Rail { color } => render_rail_presentation(doc, color, ctx),
        FrameStyle::Boxed { bg } => render_boxed_presentation(doc, bg.as_ref(), ctx),
        FrameStyle::Bordered { title, color } => {
            render_bordered_presentation(doc, title.as_deref(), color, ctx)
        }
        FrameStyle::Plain => render_plain_presentation(doc, ctx),
    }
}

fn render_rail_presentation(
    doc: &Presentation,
    rail_color: &pi_plugin::StyleColor,
    ctx: &PresentationRenderCtx<'_>,
) -> RenderedTranscriptItem {
    let chrome = RenderChrome::from_icon_set(ctx.preferences.icon_set);
    let pad_str = " ".repeat(ctx.pad);
    let rail_style = ctx.theme.resolve_fg_style(rail_color);
    let mut acc = RenderedAccumulator::default();

    let header_spans = build_header_spans(doc.icon.as_ref(), &doc.header, ctx);
    let header_indent = vec![Span::raw(pad_str.clone())];
    let header_cont = vec![
        Span::raw(pad_str.clone()),
        Span::styled(chrome.rail_cont, rail_style),
    ];
    acc.lines.extend(wrap_spans_with_prefixes(
        header_spans,
        &header_indent,
        &header_cont,
        ctx.width,
    ));

    let body_prefix = vec![
        Span::raw(pad_str.clone()),
        Span::styled(chrome.rail_cont, rail_style),
    ];
    let tree_base_prefix = vec![Span::raw(pad_str.clone())];
    let has_footer = doc.footer.is_some();

    for (idx, block) in doc.body.iter().enumerate() {
        let is_last_block = idx + 1 == doc.body.len();
        match block {
            ViewBlock::Tree { nodes } => {
                render_tree_nodes(
                    nodes,
                    &tree_base_prefix,
                    rail_style,
                    !is_last_block || has_footer,
                    ctx,
                    &mut acc,
                );
            }
            other => {
                render_block_with_prefix(other, &body_prefix, rail_style, ctx, &mut acc);
            }
        }
    }

    if acc.hidden_lines > 0 {
        let mut footer_spans = vec![
            Span::raw(pad_str),
            Span::styled(chrome.branch_end, rail_style),
            Span::styled(
                format!(
                    "{} {} more lines ({} to expand)",
                    chrome.ellipsis, acc.hidden_lines, ctx.expand_hint
                ),
                ctx.theme.fg(FgToken::Dim),
            ),
        ];
        if let Some(footer) = &doc.footer
            && !is_generic_expand_footer(footer)
        {
            footer_spans.push(Span::styled(chrome.dot_sep, ctx.theme.fg(FgToken::Dim)));
            footer_spans.extend(render_view_line_spans(footer, ctx.theme));
        }
        acc.lines.push(Line::from(footer_spans));
    } else if let Some(footer) = &doc.footer {
        let first_prefix = vec![
            Span::raw(pad_str.clone()),
            Span::styled(chrome.branch_end, rail_style),
        ];
        let cont_prefix = vec![Span::raw(format!("{pad_str}   "))];
        acc.lines.extend(wrap_spans_with_prefixes(
            render_view_line_spans(footer, ctx.theme),
            &first_prefix,
            &cont_prefix,
            ctx.width,
        ));
    }

    RenderedTranscriptItem {
        lines: acc.lines,
        background: None,
        links: acc.links,
        images: acc.images,
        tui_spots: Vec::new(),
    }
}

fn render_boxed_presentation(
    doc: &Presentation,
    bg: Option<&pi_plugin::StyleColor>,
    ctx: &PresentationRenderCtx<'_>,
) -> RenderedTranscriptItem {
    let background: Option<Color> = bg.and_then(|color| ctx.theme.resolve_style_color(color, true));
    let mut rendered = render_plain_presentation(doc, ctx);
    if ctx.preferences.density == PresentationDensity::Compact {
        return RenderedTranscriptItem {
            lines: rendered.lines,
            background,
            links: rendered.links,
            images: rendered.images,
            tui_spots: rendered.tui_spots,
        };
    }
    let mut boxed_lines = Vec::with_capacity(rendered.lines.len() + 2);
    boxed_lines.push(Line::default());
    boxed_lines.extend(rendered.lines);
    boxed_lines.push(Line::default());
    for link in &mut rendered.links {
        link.line = link.line.saturating_add(1);
    }
    for image in &mut rendered.images {
        image.line = image.line.saturating_add(1);
    }
    RenderedTranscriptItem {
        lines: boxed_lines,
        background,
        links: rendered.links,
        images: rendered.images,
        tui_spots: rendered.tui_spots,
    }
}

fn render_plain_presentation(
    doc: &Presentation,
    ctx: &PresentationRenderCtx<'_>,
) -> RenderedTranscriptItem {
    let chrome = RenderChrome::from_icon_set(ctx.preferences.icon_set);
    let pad_str = " ".repeat(ctx.pad);
    let prefix = vec![Span::raw(pad_str.clone())];
    let rail_style = ctx.theme.fg(FgToken::BorderMuted);
    let mut acc = RenderedAccumulator::default();

    let header_spans = build_header_spans(doc.icon.as_ref(), &doc.header, ctx);
    if !header_spans.is_empty() {
        acc.lines.extend(wrap_spans_with_prefixes(
            header_spans,
            &prefix,
            &prefix,
            ctx.width,
        ));
    }

    for block in &doc.body {
        render_block_with_prefix(block, &prefix, rail_style, ctx, &mut acc);
    }

    if acc.hidden_lines > 0 {
        acc.lines.push(Line::from(vec![
            Span::raw(pad_str.clone()),
            Span::styled(
                format!(
                    "{} {} more lines ({} to expand)",
                    chrome.ellipsis, acc.hidden_lines, ctx.expand_hint
                ),
                ctx.theme.fg(FgToken::Dim),
            ),
        ]));
    }
    if let Some(footer) = &doc.footer
        && (acc.hidden_lines == 0 || !is_generic_expand_footer(footer))
    {
        acc.lines.extend(wrap_spans_with_prefixes(
            render_view_line_spans(footer, ctx.theme),
            &prefix,
            &prefix,
            ctx.width,
        ));
    }

    RenderedTranscriptItem {
        lines: acc.lines,
        background: None,
        links: acc.links,
        images: acc.images,
        tui_spots: Vec::new(),
    }
}

fn render_bordered_presentation(
    doc: &Presentation,
    title: Option<&str>,
    border_color: &pi_plugin::StyleColor,
    ctx: &PresentationRenderCtx<'_>,
) -> RenderedTranscriptItem {
    let chrome = RenderChrome::from_icon_set(ctx.preferences.icon_set);
    let pad_str = " ".repeat(ctx.pad);
    let border_style = ctx.theme.resolve_fg_style(border_color);
    let available = ctx.width.saturating_sub(ctx.pad.saturating_mul(2)).max(6);
    let inner_width = available.saturating_sub(4).max(1);

    let inner_ctx = PresentationRenderCtx {
        pad: 0,
        width: inner_width,
        expand_hint: ctx.expand_hint,
        code_indent: ctx.code_indent,
        hyperlinks: ctx.hyperlinks,
        mermaid_mode: ctx.mermaid_mode,
        show_images: ctx.show_images,
        animation_frame: ctx.animation_frame,
        preferences: ctx.preferences,
        theme: ctx.theme,
    };
    let mut acc = RenderedAccumulator::default();
    let empty_prefix: Vec<Span<'static>> = Vec::new();

    let header_spans = build_header_spans(doc.icon.as_ref(), &doc.header, &inner_ctx);
    acc.lines.extend(wrap_spans_with_prefixes(
        header_spans,
        &empty_prefix,
        &empty_prefix,
        inner_width,
    ));
    for block in &doc.body {
        render_block_with_prefix(block, &empty_prefix, border_style, &inner_ctx, &mut acc);
    }
    if acc.hidden_lines > 0 {
        acc.lines.push(Line::from(Span::styled(
            format!(
                "{} {} more lines ({} to expand)",
                chrome.ellipsis, acc.hidden_lines, inner_ctx.expand_hint
            ),
            inner_ctx.theme.fg(FgToken::Dim),
        )));
    }
    if let Some(footer) = &doc.footer
        && (acc.hidden_lines == 0 || !is_generic_expand_footer(footer))
    {
        acc.lines.extend(wrap_spans_with_prefixes(
            render_view_line_spans(footer, inner_ctx.theme),
            &empty_prefix,
            &empty_prefix,
            inner_width,
        ));
    }

    let mut out_lines = Vec::with_capacity(acc.lines.len() + 2);
    let top_bar = if let Some(title_text) = title.filter(|t| !t.trim().is_empty()) {
        let label = format!(" {} ", title_text.trim());
        let label_w = UnicodeWidthStr::width(label.as_str());
        let inner_dash = available.saturating_sub(2);
        let remaining = inner_dash.saturating_sub(label_w + 1);
        Line::from(vec![
            Span::raw(pad_str.clone()),
            Span::styled(format!("{}{}", chrome.top_left, chrome.horiz), border_style),
            Span::styled(label, border_style),
            Span::styled(
                format!("{}{}", chrome.horiz.repeat(remaining), chrome.top_right),
                border_style,
            ),
        ])
    } else {
        Line::from(vec![
            Span::raw(pad_str.clone()),
            Span::styled(
                format!(
                    "{}{}{}",
                    chrome.top_left,
                    chrome.horiz.repeat(available.saturating_sub(2)),
                    chrome.top_right
                ),
                border_style,
            ),
        ])
    };
    out_lines.push(top_bar);

    let col_offset = ctx.pad + 2;
    for link in &mut acc.links {
        link.line = link.line.saturating_add(1);
        link.col_start = link.col_start.saturating_add(col_offset);
        link.col_end = link.col_end.saturating_add(col_offset);
    }
    for image in &mut acc.images {
        image.line = image.line.saturating_add(1);
    }

    for line in acc.lines {
        let content_w = line_display_width(&line);
        let fill = inner_width.saturating_sub(content_w);
        let mut row = Vec::with_capacity(line.spans.len() + 4);
        row.push(Span::raw(pad_str.clone()));
        row.push(Span::styled(chrome.vert_left, border_style));
        row.extend(line.spans);
        if fill > 0 {
            row.push(Span::raw(" ".repeat(fill)));
        }
        row.push(Span::styled(chrome.vert_right, border_style));
        out_lines.push(Line::from(row));
    }

    out_lines.push(Line::from(vec![
        Span::raw(pad_str),
        Span::styled(
            format!(
                "{}{}{}",
                chrome.bot_left,
                chrome.horiz.repeat(available.saturating_sub(2)),
                chrome.bot_right
            ),
            border_style,
        ),
    ]));

    RenderedTranscriptItem {
        lines: out_lines,
        background: None,
        links: acc.links,
        images: acc.images,
        tui_spots: Vec::new(),
    }
}

fn render_block_with_prefix(
    block: &ViewBlock,
    prefix: &[Span<'static>],
    rail_style: Style,
    ctx: &PresentationRenderCtx<'_>,
    acc: &mut RenderedAccumulator,
) {
    let prefix_w = spans_display_width(prefix);
    let inner_width = ctx.width.saturating_sub(prefix_w).max(1);

    match block {
        ViewBlock::Line(line) => {
            if line.spans.is_empty() {
                acc.lines.push(Line::default());
            } else {
                acc.lines.extend(wrap_spans_with_prefixes(
                    render_view_line_spans(line, ctx.theme),
                    prefix,
                    prefix,
                    ctx.width,
                ));
            }
        }
        ViewBlock::Paragraph {
            text,
            style,
            max_lines,
            tail,
        } => {
            let resolved = ctx.theme.resolve_view_style(style);
            let mut wrapped_lines: Vec<Line<'static>> = Vec::new();
            for raw in text.split('\n') {
                let normalized = replace_tabs(raw.trim_end_matches('\r'));
                if normalized.is_empty() {
                    wrapped_lines.push(Line::default());
                    continue;
                }
                let spans = vec![Span::styled(normalized, resolved)];
                wrapped_lines.extend(wrap_spans_with_prefixes(spans, &[], &[], inner_width));
            }
            if *tail {
                let (shown, hidden) = apply_tail_max_lines(wrapped_lines, *max_lines);
                if hidden > 0 {
                    acc.lines.push(prepend_prefix(
                        prefix,
                        Line::from(vec![
                            Span::styled(
                                format!("... ({hidden} earlier lines, "),
                                ctx.theme.fg(FgToken::Muted),
                            ),
                            Span::styled(ctx.expand_hint.to_string(), ctx.theme.fg(FgToken::Dim)),
                            Span::styled(" to expand)", ctx.theme.fg(FgToken::Muted)),
                        ]),
                    ));
                }
                for line in shown {
                    acc.lines.push(prepend_prefix(prefix, line));
                }
            } else {
                let (shown, hidden) = apply_max_lines(wrapped_lines, *max_lines);
                acc.hidden_lines = acc.hidden_lines.saturating_add(hidden);
                for line in shown {
                    acc.lines.push(prepend_prefix(prefix, line));
                }
            }
        }
        ViewBlock::Markdown { text, max_lines } => {
            let md_theme = crate::markdown::MarkdownTheme::from_theme(ctx.theme);
            let rendered = crate::markdown::render_with_options(
                text,
                false,
                md_theme,
                crate::markdown::MarkdownRenderOptions {
                    width: Some(inner_width),
                    padding_x: 0,
                    padding_y: 0,
                    code_block_indent: ctx.code_indent,
                    default_style: None,
                    hyperlinks: ctx.hyperlinks,
                    mermaid_mode: ctx.mermaid_mode,
                    allow_mermaid: true,
                    show_images: ctx.show_images,
                    ascii_only: ctx.preferences.icon_set == PresentationIconSet::Ascii,
                    ..Default::default()
                },
            );
            let base_line = acc.lines.len();
            let total = rendered.lines.len();
            let limit = max_lines.unwrap_or(total).min(total);
            let hidden = total.saturating_sub(limit);
            acc.hidden_lines = acc.hidden_lines.saturating_add(hidden);

            for line in rendered.lines.into_iter().take(limit) {
                acc.lines.push(prepend_prefix(prefix, line));
            }
            for mut link in rendered.links {
                if link.line < limit {
                    link.line = link.line.saturating_add(base_line);
                    link.col_start = link.col_start.saturating_add(prefix_w);
                    link.col_end = link.col_end.saturating_add(prefix_w);
                    acc.links.push(link);
                }
            }
            for mut image in rendered.images {
                if image.line < limit {
                    image.line = image.line.saturating_add(base_line);
                    acc.images.push(image);
                }
            }
        }
        ViewBlock::Code {
            code,
            language,
            start_line,
            max_lines,
        } => {
            let chrome = RenderChrome::from_icon_set(ctx.preferences.icon_set);
            let lang = language.as_deref().and_then(lang_for_tag_or_path);
            let normalized = replace_tabs(&code.replace('\r', ""));
            let raw_lines: Vec<&str> = normalized.split('\n').collect();
            let total = raw_lines.len();
            let limit = max_lines.unwrap_or(total).min(total);
            acc.hidden_lines = acc.hidden_lines.saturating_add(total.saturating_sub(limit));

            let gutter_width = start_line.map(|start| {
                let last = start.saturating_add(limit.saturating_sub(1));
                last.to_string().len()
            });
            let mut carry = crate::markdown::highlight::Carry::None;
            let plain_default = if start_line.is_none() {
                ctx.theme.fg(FgToken::ToolOutput)
            } else {
                ctx.theme.fg(FgToken::MdCodeBlock)
            };
            let highlighted_gap = if start_line.is_none() {
                ctx.theme.fg(FgToken::Text)
            } else {
                ctx.theme.fg(FgToken::MdCodeBlock)
            };
            for (idx, raw) in raw_lines.into_iter().take(limit).enumerate() {
                let mut line_spans = Vec::new();
                if let (Some(start), Some(gw)) = (*start_line, gutter_width) {
                    let num = start.saturating_add(idx);
                    line_spans.push(Span::styled(
                        format!("{num:>gw$}{}", chrome.code_sep),
                        ctx.theme.fg(FgToken::Dim),
                    ));
                }
                let highlighted = highlight_code_line(
                    raw,
                    lang,
                    &mut carry,
                    plain_default,
                    highlighted_gap,
                    ctx.theme,
                );
                line_spans.extend(highlighted);
                acc.lines.extend(wrap_spans_with_prefixes(
                    line_spans, prefix, prefix, ctx.width,
                ));
            }
        }
        ViewBlock::Diff {
            diff,
            file_path,
            max_lines,
            split,
            split_min_width,
            show_expand_hint,
            ..
        } => {
            let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;
            let want_split = split.unwrap_or(false);
            let min_w = split_min_width.unwrap_or(72);
            if want_split
                && inner_width >= min_w
                && let Some(split_lines) =
                    super::diff::render_split_diff(super::diff::SplitDiffOptions {
                        diff,
                        width: inner_width,
                        theme: ctx.theme,
                        file_path: file_path.as_deref(),
                        max_lines: *max_lines,
                        numbered: true,
                        show_expand_hint: show_expand_hint.unwrap_or(true),
                        expand_hint: ctx.expand_hint,
                        ascii,
                    })
            {
                for line in split_lines {
                    acc.lines.push(prepend_prefix(prefix, line));
                }
            } else {
                let max_w = u16::try_from(inner_width).ok();
                let diff_lines =
                    super::diff::render_diff_lines_with_width(diff, ctx.theme, "", max_w);
                let (shown, hidden) = apply_max_lines(diff_lines, *max_lines);
                acc.hidden_lines = acc.hidden_lines.saturating_add(hidden);
                for line in shown {
                    acc.lines.push(prepend_prefix(prefix, line));
                }
            }
        }
        ViewBlock::Tree { nodes } => {
            render_tree_nodes(nodes, prefix, rail_style, false, ctx, acc);
        }
        ViewBlock::Image {
            mime_type,
            data,
            alt,
        } => {
            let label = if alt.trim().is_empty() {
                format!("[image: {mime_type}]")
            } else {
                format!("[image: {alt}]")
            };
            if !data.is_empty() {
                let line_index = acc.lines.len();
                let height = if ctx.show_images { TOOL_IMAGE_ROWS } else { 1 };
                acc.images.push(crate::markdown::RenderedImage {
                    line: line_index,
                    height,
                    alt: if alt.trim().is_empty() {
                        mime_type.clone()
                    } else {
                        alt.clone()
                    },
                    url: format!("data:{mime_type};base64,{data}"),
                });
                acc.lines.push(prepend_prefix(
                    prefix,
                    Line::from(Span::styled(label, ctx.theme.fg(FgToken::Dim))),
                ));
                for _ in 1..height {
                    acc.lines.push(Line::default());
                }
            } else {
                acc.lines.push(prepend_prefix(
                    prefix,
                    Line::from(Span::styled(label, ctx.theme.fg(FgToken::Dim))),
                ));
            }
        }
        ViewBlock::KeyValues { entries } => {
            let max_key_w = entries
                .iter()
                .map(|(key, _)| UnicodeWidthStr::width(key.as_str()))
                .max()
                .unwrap_or(0)
                .min(24);
            for (key, value) in entries {
                let key_w = UnicodeWidthStr::width(key.as_str());
                let pad_spaces = max_key_w.saturating_sub(key_w) + 2;
                let spans = vec![
                    Span::styled(key.clone(), ctx.theme.fg(FgToken::Dim)),
                    Span::raw(" ".repeat(pad_spaces)),
                    Span::styled(value.clone(), ctx.theme.fg(FgToken::Muted)),
                ];
                acc.lines
                    .extend(wrap_spans_with_prefixes(spans, prefix, prefix, ctx.width));
            }
        }
    }
}

fn render_tree_nodes(
    nodes: &[TreeNode],
    base_prefix: &[Span<'static>],
    rail_style: Style,
    has_following_sibling: bool,
    ctx: &PresentationRenderCtx<'_>,
    acc: &mut RenderedAccumulator,
) {
    let chrome = RenderChrome::from_icon_set(ctx.preferences.icon_set);
    for (idx, node) in nodes.iter().enumerate() {
        let is_last = idx + 1 == nodes.len() && !has_following_sibling;
        let connector = if is_last {
            chrome.branch_end
        } else {
            chrome.branch_mid
        };
        let continuation = if is_last { "   " } else { chrome.rail_cont };

        let mut first_prefix = base_prefix.to_vec();
        first_prefix.push(Span::styled(connector, rail_style));

        let mut cont_prefix = base_prefix.to_vec();
        cont_prefix.push(Span::styled(continuation, rail_style));

        let label_spans = build_header_spans(node.icon.as_ref(), &node.label, ctx);
        acc.lines.extend(wrap_spans_with_prefixes(
            label_spans,
            &first_prefix,
            &cont_prefix,
            ctx.width,
        ));

        let nested_has_children = !node.children.is_empty();
        for body_block in &node.body {
            let prev_hidden = acc.hidden_lines;
            render_block_with_prefix(body_block, &cont_prefix, rail_style, ctx, acc);
            let added_hidden = acc.hidden_lines.saturating_sub(prev_hidden);
            if added_hidden > 0 {
                acc.hidden_lines = prev_hidden;
                let mut more_line = cont_prefix.clone();
                more_line.push(Span::styled(
                    format!("{} {added_hidden} more lines", chrome.ellipsis),
                    ctx.theme.fg(FgToken::Dim),
                ));
                acc.lines.push(Line::from(more_line));
            }
        }

        if nested_has_children {
            render_tree_nodes(&node.children, &cont_prefix, rail_style, false, ctx, acc);
        }
    }
}

fn build_header_spans(
    icon: Option<&StatusIcon>,
    line: &ViewLine,
    ctx: &PresentationRenderCtx<'_>,
) -> Vec<Span<'static>> {
    let chrome = RenderChrome::from_icon_set(ctx.preferences.icon_set);
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    if let Some(icon) = icon {
        let (glyph, style) = match icon {
            StatusIcon::Spinner { style } => (
                chrome.spinner[ctx.animation_frame % chrome.spinner.len()],
                ctx.theme.resolve_view_style(style),
            ),
            StatusIcon::Symbol { glyph, style } => {
                (glyph.as_ref(), ctx.theme.resolve_view_style(style))
            }
        };
        if !glyph.is_empty() {
            spans.push(Span::styled(format!("{glyph} "), style));
        }
    }
    spans.extend(render_view_line_spans(line, ctx.theme));
    spans
}

fn render_view_line_spans(line: &ViewLine, theme: &Theme) -> Vec<Span<'static>> {
    line.spans
        .iter()
        .map(|span| Span::styled(span.text.clone(), theme.resolve_view_style(&span.style)))
        .collect()
}

fn is_generic_expand_footer(footer: &ViewLine) -> bool {
    if footer.spans.len() != 1 {
        return false;
    }
    let text = footer.spans[0].text.trim();
    text.starts_with('(')
        && text.ends_with(')')
        && (text.contains("for details") || text.contains("to expand"))
}

fn lang_for_tag_or_path(raw: &str) -> Option<crate::markdown::highlight::Lang> {
    if let Some(lang) = crate::markdown::highlight::lang_for_tag(raw) {
        return Some(lang);
    }
    let path = Path::new(raw);
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && let Some(lang) = crate::markdown::highlight::lang_for_tag(ext)
    {
        return Some(lang);
    }
    let name = path.file_name()?.to_str()?;
    crate::markdown::highlight::lang_for_tag(name)
}

fn highlight_code_line(
    raw: &str,
    lang: Option<crate::markdown::highlight::Lang>,
    carry: &mut crate::markdown::highlight::Carry,
    plain_default: Style,
    highlighted_gap: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let Some(lang) = lang else {
        return vec![Span::styled(raw.to_string(), plain_default)];
    };
    let (tokens, next_carry) = crate::markdown::highlight::tokenize_line(lang, raw, *carry);
    *carry = next_carry;
    if tokens.is_empty() {
        return vec![Span::styled(raw.to_string(), highlighted_gap)];
    }
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    for token in tokens {
        if token.range.start > cursor {
            spans.push(Span::styled(
                raw[cursor..token.range.start].to_string(),
                highlighted_gap,
            ));
        }
        let style = token_class_style(token.class, theme);
        spans.push(Span::styled(raw[token.range.clone()].to_string(), style));
        cursor = token.range.end;
    }
    if cursor < raw.len() {
        spans.push(Span::styled(raw[cursor..].to_string(), highlighted_gap));
    }
    spans
}

fn token_class_style(class: crate::markdown::highlight::TokenClass, theme: &Theme) -> Style {
    use crate::markdown::highlight::TokenClass;
    match class {
        TokenClass::Keyword => theme.fg(FgToken::SyntaxKeyword),
        TokenClass::Literal | TokenClass::Number => theme.fg(FgToken::SyntaxNumber),
        TokenClass::String => theme.fg(FgToken::SyntaxString),
        TokenClass::Comment => theme.fg(FgToken::SyntaxComment),
        TokenClass::Type => theme.fg(FgToken::SyntaxType),
        TokenClass::Function => theme.fg(FgToken::SyntaxFunction),
        TokenClass::Meta => theme.fg(FgToken::SyntaxVariable),
        TokenClass::Added => theme.fg(FgToken::ToolDiffAdded),
        TokenClass::Removed => theme.fg(FgToken::ToolDiffRemoved),
    }
}

fn apply_max_lines(
    lines: Vec<Line<'static>>,
    max_lines: Option<usize>,
) -> (Vec<Line<'static>>, usize) {
    let total = lines.len();
    let Some(max) = max_lines else {
        return (lines, 0);
    };
    if total <= max {
        return (lines, 0);
    }
    (lines.into_iter().take(max).collect(), total - max)
}

fn apply_tail_max_lines(
    lines: Vec<Line<'static>>,
    max_lines: Option<usize>,
) -> (Vec<Line<'static>>, usize) {
    let total = lines.len();
    let Some(max) = max_lines else {
        return (lines, 0);
    };
    if total <= max {
        return (lines, 0);
    }
    let hidden = total - max;
    (lines.into_iter().skip(hidden).collect(), hidden)
}

fn prepend_prefix(prefix: &[Span<'static>], mut line: Line<'static>) -> Line<'static> {
    if prefix.is_empty() {
        return line;
    }
    let mut spans = Vec::with_capacity(prefix.len() + line.spans.len());
    spans.extend(prefix.iter().cloned());
    spans.append(&mut line.spans);
    Line::from(spans)
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

fn line_display_width(line: &Line<'_>) -> usize {
    spans_display_width(&line.spans)
}

fn wrap_spans_with_prefixes(
    spans: Vec<Span<'static>>,
    first_prefix: &[Span<'static>],
    cont_prefix: &[Span<'static>],
    max_width: usize,
) -> Vec<Line<'static>> {
    let first_w = spans_display_width(first_prefix);
    let cont_w = spans_display_width(cont_prefix);
    let first_budget = max_width.saturating_sub(first_w).max(1);
    let cont_budget = max_width.saturating_sub(cont_w).max(1);

    let mut wrapped: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = first_prefix.to_vec();
    let mut used = 0usize;
    let mut budget = first_budget;

    for span in spans {
        let style = span.style;
        let mut remaining = span.content.into_owned();
        while !remaining.is_empty() {
            if let Some(newline_pos) = remaining.find('\n') {
                let before = remaining[..newline_pos].to_string();
                let after = remaining[newline_pos + 1..].to_string();
                push_wrapped_chunk(
                    &before,
                    style,
                    &mut wrapped,
                    &mut current,
                    &mut used,
                    &mut budget,
                    cont_prefix,
                    cont_budget,
                );
                wrapped.push(Line::from(std::mem::replace(
                    &mut current,
                    cont_prefix.to_vec(),
                )));
                used = 0;
                budget = cont_budget;
                remaining = after;
                continue;
            }
            push_wrapped_chunk(
                &remaining,
                style,
                &mut wrapped,
                &mut current,
                &mut used,
                &mut budget,
                cont_prefix,
                cont_budget,
            );
            break;
        }
    }

    if !current.is_empty() || wrapped.is_empty() {
        wrapped.push(Line::from(current));
    }
    wrapped
}

#[allow(clippy::too_many_arguments)]
fn push_wrapped_chunk(
    text: &str,
    style: Style,
    wrapped: &mut Vec<Line<'static>>,
    current: &mut Vec<Span<'static>>,
    used: &mut usize,
    budget: &mut usize,
    cont_prefix: &[Span<'static>],
    cont_budget: usize,
) {
    if text.is_empty() {
        return;
    }
    let text_w = UnicodeWidthStr::width(text);
    if *used + text_w <= *budget {
        current.push(Span::styled(text.to_string(), style));
        *used += text_w;
        return;
    }

    let mut slice = text;
    while !slice.is_empty() {
        let avail = budget.saturating_sub(*used);
        if avail == 0 {
            wrapped.push(Line::from(std::mem::replace(current, cont_prefix.to_vec())));
            *used = 0;
            *budget = cont_budget;
            continue;
        }
        let slice_w = UnicodeWidthStr::width(slice);
        if slice_w <= avail {
            current.push(Span::styled(slice.to_string(), style));
            *used += slice_w;
            break;
        }
        let (take_bytes, take_w) = take_fitting_prefix(slice, avail, *used == 0);
        if take_bytes == 0 {
            wrapped.push(Line::from(std::mem::replace(current, cont_prefix.to_vec())));
            *used = 0;
            *budget = cont_budget;
            continue;
        }
        let (head, tail) = slice.split_at(take_bytes);
        current.push(Span::styled(head.to_string(), style));
        *used += take_w;
        slice = tail.trim_start_matches(' ');
        if !slice.is_empty() {
            wrapped.push(Line::from(std::mem::replace(current, cont_prefix.to_vec())));
            *used = 0;
            *budget = cont_budget;
        }
    }
}

fn take_fitting_prefix(text: &str, max_width: usize, force_one_char: bool) -> (usize, usize) {
    let mut width = 0usize;
    let mut last_fit = 0usize;
    let mut last_fit_w = 0usize;
    let mut last_space = None;
    let mut last_space_w = 0usize;

    for (idx, ch) in text.char_indices() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + cw > max_width {
            if last_fit == 0 && force_one_char {
                let end = idx + ch.len_utf8();
                return (end, cw);
            }
            break;
        }
        width += cw;
        let end = idx + ch.len_utf8();
        last_fit = end;
        last_fit_w = width;
        if ch == ' ' {
            last_space = Some(idx);
            last_space_w = width.saturating_sub(cw);
        }
    }
    if let Some(space_idx) = last_space
        && space_idx > 0
        && last_fit < text.len()
    {
        return (space_idx, last_space_w);
    }
    (last_fit, last_fit_w)
}
