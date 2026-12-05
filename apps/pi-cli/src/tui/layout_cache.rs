//! Incremental measurement and multi-key layout cache for scrollable Ratatui transcripts.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ratatui::style::Color;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::App;
use super::terminal::TerminalAppearance;
use super::transcript::TranscriptItem;
use super::view::{
    composer_embeds_working, format_elapsed_compact, render_rich_transcript_item,
    startup_header_height,
};

#[derive(Debug, Clone)]
pub(in crate::tui) struct CachedTranscriptBlock {
    pub(in crate::tui) transcript_index: Option<usize>,
    pub(in crate::tui) extension_index: Option<usize>,
    pub(in crate::tui) lines: Arc<Vec<Line<'static>>>,
    pub(in crate::tui) links: Arc<Vec<crate::markdown::RenderedLink>>,
    pub(in crate::tui) images: Arc<Vec<crate::markdown::RenderedImage>>,
    pub(in crate::tui) is_prompt_boundary: bool,
    pub(in crate::tui) working: bool,
    pub(in crate::tui) start: usize,
    pub(in crate::tui) height: usize,
    pub(in crate::tui) background_spans: Arc<Vec<(usize, usize, Color)>>,
}

#[derive(Debug)]
struct CachedTranscriptItemRender {
    source: TranscriptItem,
    block: Option<CachedTranscriptBlock>,
}

#[derive(Debug)]
pub(in crate::tui) struct CachedTranscriptLayout {
    pub(in crate::tui) blocks: Vec<CachedTranscriptBlock>,
    pub(in crate::tui) startup_height: usize,
    pub(in crate::tui) line_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptLayoutKey {
    width: u16,
    gutter: u16,
    appearance: TerminalAppearance,
    markdown_appearance: crate::markdown::Appearance,
    working_elapsed_width: usize,
    tools_expanded: bool,
    hide_thinking: bool,
    output_pad: u8,
    theme_revision: u64,
    overrides_revision: u64,
    hide_working: bool,
    extension_revision: u64,
    display_settings_hash: u64,
}

fn hash_display_settings(app: &App) -> u64 {
    let mut hasher = DefaultHasher::new();
    app.ui_settings.hidden_thinking_label.hash(&mut hasher);
    app.ui_settings.code_block_indent.hash(&mut hasher);
    app.ui_settings.mermaid_mode.as_str().hash(&mut hasher);
    app.ui_settings.show_images.hash(&mut hasher);
    std::mem::discriminant(&app.ui_settings.quiet_startup).hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug)]
pub(in crate::tui) struct TranscriptLayoutEntry {
    key: TranscriptLayoutKey,
    show_startup_header: bool,
    show_working_placeholder: bool,
    items: Vec<CachedTranscriptItemRender>,
    working_block: Option<CachedTranscriptBlock>,
    pub(in crate::tui) layout: Arc<CachedTranscriptLayout>,
}

#[derive(Debug, Default)]
pub(in crate::tui) struct TranscriptLayoutCache {
    pub(in crate::tui) entries: Vec<TranscriptLayoutEntry>,
}

fn render_transcript_block(
    app: &App,
    index: usize,
    item: &TranscriptItem,
    width: u16,
    appearance: TerminalAppearance,
    markdown_appearance: crate::markdown::Appearance,
    working_elapsed_seconds: u64,
) -> Option<CachedTranscriptBlock> {
    let rendered = app.extension_surface.transcript_lines(index);
    let extension_index = rendered.as_ref().map(|_| index);
    if matches!(item, TranscriptItem::Custom { message: false, .. }) && rendered.is_none() {
        return None;
    }
    if rendered.as_ref().is_some_and(Vec::is_empty) {
        return None;
    }
    if (app.extension_surface.hide_working() || composer_embeds_working(app))
        && rendered.is_none()
        && matches!(
            item,
            TranscriptItem::Assistant {
                text,
                thinking,
                segments,
                streaming: true,
                error: None,
            } if text.is_empty() && thinking.is_empty() && segments.is_empty()
        )
    {
        return None;
    }
    let theme = app.active_theme(appearance);
    let working = rendered.is_none()
        && matches!(
            item,
            TranscriptItem::Assistant {
                text,
                thinking,
                segments,
                streaming: true,
                ..
            } if text.is_empty() && thinking.is_empty() && segments.is_empty()
        );
    let is_prompt_boundary = matches!(
        item,
        TranscriptItem::User(_) | TranscriptItem::Assistant { .. }
    );
    let transcript_index = (index < app.transcript.len()).then_some(index);
    let (lines, links, images, content_height, background_spans) = if let Some(lines) = rendered {
        let height = lines.len();
        (
            Arc::new(lines),
            Arc::new(Vec::new()),
            Arc::new(Vec::new()),
            height,
            Arc::new(Vec::new()),
        )
    } else {
        let rendered_item = render_rich_transcript_item(
            app,
            index,
            item,
            width,
            appearance,
            markdown_appearance,
            &theme,
            working_elapsed_seconds,
        );
        if rendered_item.lines.is_empty() {
            return None;
        }
        let (content_height, mut spans) =
            measure_wrapped_lines_and_backgrounds(&rendered_item.lines, width.max(1));
        if let Some(card_bg) = rendered_item.background {
            spans = vec![(0, content_height, card_bg)];
        }
        (
            Arc::new(rendered_item.lines),
            Arc::new(rendered_item.links),
            Arc::new(rendered_item.images),
            content_height,
            Arc::new(spans),
        )
    };
    let height = content_height;
    Some(CachedTranscriptBlock {
        transcript_index,
        extension_index,
        lines,
        links,
        images,
        is_prompt_boundary,
        working,
        start: 0,
        height,
        background_spans,
    })
}

fn assemble_transcript_layout(
    startup_height: usize,
    items: &[CachedTranscriptItemRender],
    working_block: Option<&CachedTranscriptBlock>,
) -> Arc<CachedTranscriptLayout> {
    let mut next_start = startup_height;
    let mut blocks = Vec::with_capacity(
        items
            .len()
            .saturating_add(usize::from(working_block.is_some())),
    );
    for block in items
        .iter()
        .filter_map(|item| item.block.as_ref())
        .chain(working_block)
    {
        if next_start > 0 {
            next_start = next_start.saturating_add(1);
        }
        let mut positioned = block.clone();
        positioned.start = next_start;
        next_start = next_start.saturating_add(positioned.height);
        blocks.push(positioned);
    }
    let line_count = next_start.saturating_add(usize::from(next_start > 0));
    Arc::new(CachedTranscriptLayout {
        blocks,
        startup_height,
        line_count,
    })
}

pub(in crate::tui) fn cached_transcript_layout(
    app: &App,
    width: u16,
    gutter: u16,
    appearance: TerminalAppearance,
) -> Arc<CachedTranscriptLayout> {
    let show_startup_header = app.show_startup_header && !app.extension_surface.has_header();
    let hide_transcript_working =
        app.extension_surface.hide_working() || composer_embeds_working(app);
    let show_working_placeholder = !hide_transcript_working
        && app.streaming_assistant.is_none()
        && !app.compacting
        && (app.working_started_at.is_some()
            || app.awaiting_assistant
            || app.status == "Working...");
    let appearance = app
        .theme_override
        .as_ref()
        .map_or(appearance, |theme| theme.appearance);
    let markdown_appearance = app.effective_markdown_appearance(appearance);
    let working_elapsed_seconds = app.working_elapsed_seconds();
    let key = TranscriptLayoutKey {
        width,
        gutter,
        appearance,
        markdown_appearance,
        working_elapsed_width: format_elapsed_compact(working_elapsed_seconds).len(),
        tools_expanded: app.tools_expanded,
        hide_thinking: app.hide_thinking_block,
        output_pad: app.ui_settings.output_pad,
        theme_revision: app.theme_revision,
        overrides_revision: app.overrides_revision,
        hide_working: hide_transcript_working,
        extension_revision: app.extension_surface.transcript_revision(),
        display_settings_hash: hash_display_settings(app),
    };
    let startup_height = if show_startup_header {
        usize::from(startup_header_height(app, width, gutter))
    } else {
        0
    };
    {
        let mut cache = app.transcript_layout_cache.borrow_mut();
        if let Some(entry) = cache.entries.iter_mut().find(|entry| entry.key == key) {
            if entry.show_startup_header == show_startup_header
                && entry.show_working_placeholder == show_working_placeholder
                && entry.layout.startup_height == startup_height
                && entry.items.len() == app.transcript.len()
                && entry
                    .items
                    .iter()
                    .zip(&app.transcript)
                    .rev()
                    .all(|(cached, current)| cached.source == *current)
            {
                return Arc::clone(&entry.layout);
            }
            if entry.items.len() > app.transcript.len() {
                entry.items.truncate(app.transcript.len());
            }
            for (index, current) in app.transcript.iter().enumerate() {
                if index < entry.items.len() {
                    if entry.items[index].source != *current {
                        let block = render_transcript_block(
                            app,
                            index,
                            current,
                            width,
                            appearance,
                            markdown_appearance,
                            working_elapsed_seconds,
                        );
                        entry.items[index].source.clone_from(current);
                        entry.items[index].block = block;
                    }
                } else {
                    let block = render_transcript_block(
                        app,
                        index,
                        current,
                        width,
                        appearance,
                        markdown_appearance,
                        working_elapsed_seconds,
                    );
                    entry.items.push(CachedTranscriptItemRender {
                        source: current.clone(),
                        block,
                    });
                }
            }
            entry.working_block = show_working_placeholder
                .then(|| {
                    let placeholder = TranscriptItem::Assistant {
                        thinking: String::new(),
                        text: String::new(),
                        segments: Vec::new(),
                        streaming: true,
                        error: None,
                    };
                    render_transcript_block(
                        app,
                        app.transcript.len(),
                        &placeholder,
                        width,
                        appearance,
                        markdown_appearance,
                        working_elapsed_seconds,
                    )
                })
                .flatten();
            entry.show_startup_header = show_startup_header;
            entry.show_working_placeholder = show_working_placeholder;
            entry.layout = assemble_transcript_layout(
                startup_height,
                &entry.items,
                entry.working_block.as_ref(),
            );
            return Arc::clone(&entry.layout);
        }
    }

    let mut items = Vec::with_capacity(app.transcript.len());
    for (index, current) in app.transcript.iter().enumerate() {
        let block = render_transcript_block(
            app,
            index,
            current,
            width,
            appearance,
            markdown_appearance,
            working_elapsed_seconds,
        );
        items.push(CachedTranscriptItemRender {
            source: current.clone(),
            block,
        });
    }
    let working_block = show_working_placeholder
        .then(|| {
            let placeholder = TranscriptItem::Assistant {
                thinking: String::new(),
                text: String::new(),
                segments: Vec::new(),
                streaming: true,
                error: None,
            };
            render_transcript_block(
                app,
                app.transcript.len(),
                &placeholder,
                width,
                appearance,
                markdown_appearance,
                working_elapsed_seconds,
            )
        })
        .flatten();
    let layout = assemble_transcript_layout(startup_height, &items, working_block.as_ref());
    let mut cache = app.transcript_layout_cache.borrow_mut();
    if cache.entries.len() >= 8 {
        cache.entries.remove(0);
    }
    cache.entries.push(TranscriptLayoutEntry {
        key,
        show_startup_header,
        show_working_placeholder,
        items,
        working_block,
        layout: Arc::clone(&layout),
    });
    layout
}

pub(in crate::tui) fn desired_transcript_height(app: &App, width: u16, gutter: u16) -> u16 {
    let height =
        cached_transcript_layout(app, width, gutter, app.effective_appearance()).line_count;
    u16::try_from(height).unwrap_or(u16::MAX)
}

pub(in crate::tui) fn measure_wrapped_lines_and_backgrounds(
    lines: &[Line<'_>],
    width: u16,
) -> (usize, Vec<(usize, usize, Color)>) {
    let width = width.max(1);
    if !lines.iter().any(|line| line.style.bg.is_some()) {
        let height = Paragraph::new(lines.to_vec())
            .wrap(Wrap { trim: false })
            .line_count(width)
            .max(1);
        return (height, Vec::new());
    }
    let mut ranges: Vec<(usize, usize, Color)> = Vec::new();
    let mut row = 0usize;
    for line in lines {
        let height = Paragraph::new(line.clone())
            .wrap(Wrap { trim: false })
            .line_count(width)
            .max(1);
        let end = row.saturating_add(height);
        if let Some(bg) = line.style.bg {
            if let Some((_, previous_end, prev_bg)) = ranges.last_mut()
                && *previous_end == row
                && *prev_bg == bg
            {
                *previous_end = end;
            } else {
                ranges.push((row, end, bg));
            }
        }
        row = end;
    }
    (row.max(1), ranges)
}
