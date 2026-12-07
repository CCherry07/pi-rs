//! Incremental measurement and multi-key layout cache for scrollable Ratatui transcripts.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ratatui::style::Color;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::App;
use super::terminal::TerminalAppearance;
use super::transcript::{ToolState, TranscriptItem};
use super::view::{
    composer_embeds_working, format_elapsed_compact, render_rich_transcript_item,
    startup_header_height,
};

#[derive(Debug, Clone)]
pub(in crate::tui) struct CachedTranscriptBlock {
    pub(in crate::tui) transcript_index: Option<usize>,
    pub(in crate::tui) extension_index: Option<usize>,
    pub(in crate::tui) tool_group_key: Option<String>,
    pub(in crate::tui) lines: Arc<Vec<Line<'static>>>,
    pub(in crate::tui) links: Arc<Vec<crate::markdown::RenderedLink>>,
    pub(in crate::tui) images: Arc<Vec<crate::markdown::RenderedImage>>,
    pub(in crate::tui) tui_spots: Arc<Vec<pi_plugin::ratatui::TuiSpot>>,
    pub(in crate::tui) is_prompt_boundary: bool,
    pub(in crate::tui) working: bool,
    pub(in crate::tui) start: usize,
    pub(in crate::tui) height: usize,
    pub(in crate::tui) background_spans: Arc<Vec<(usize, usize, Color)>>,
    /// Visual row start offset for each logical line in `lines`, populated only when at least
    /// one logical line wraps across multiple visual rows. `None` guarantees 1:1 logical-to-visual
    /// row mapping so `draw_transcript` can slice and paint visible lines directly in O(viewport).
    pub(in crate::tui) wrapped_row_starts: Option<Arc<Vec<usize>>>,
}

#[derive(Debug)]
struct CachedTranscriptItemRender {
    source: TranscriptItem,
    meta_stamp: u64,
    dynamic_stamp: u64,
    /// Outer `None` means lazily deferred until a middleware requests `render_entry_default`;
    /// outer `Some(inner)` holds the cached block (which may itself be `None` for hidden items).
    block: std::cell::RefCell<Option<Option<CachedTranscriptBlock>>>,
    /// Secondary cached render at a narrowed width (e.g. inside an open turn rail), keeping
    /// `TuiHost::render_entry_default(index, narrowed_w)` O(1) across streaming updates.
    narrow_block: std::cell::RefCell<Option<(u16, Option<CachedTranscriptBlock>)>>,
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
    app.ui_settings
        .presentation_density
        .as_str()
        .hash(&mut hasher);
    app.ui_settings
        .presentation_icon_set
        .as_str()
        .hash(&mut hasher);
    std::mem::discriminant(&app.ui_settings.quiet_startup).hash(&mut hasher);
    hasher.finish()
}

fn item_meta_stamp(app: &App, index: usize) -> u64 {
    app.transcript_meta.get(&index).map_or(0, |meta| {
        let mut hasher = DefaultHasher::new();
        meta.hash(&mut hasher);
        hasher.finish().max(1)
    })
}

fn item_dynamic_stamp(
    app: &App,
    index: usize,
    item: &TranscriptItem,
    mw_entries: Option<&[pi_plugin::ratatui::TranscriptEntry]>,
    mw_env: Option<&pi_plugin::ratatui::TuiLayoutEnv<'_>>,
) -> u64 {
    let mut meta_hasher = DefaultHasher::new();
    let mut has_stamp = false;
    if let Some(meta) = app.transcript_meta.get(&index) {
        meta.hash(&mut meta_hasher);
        has_stamp = true;
    }
    if let (Some(entries), Some(env)) = (mw_entries, mw_env)
        && let Some(mw_stamp) = app.tui_registry.item_dynamic_stamp(entries, index, env)
    {
        4u8.hash(&mut meta_hasher);
        mw_stamp.hash(&mut meta_hasher);
        has_stamp = true;
    }
    if let Some(doc) = app.extension_surface.transcript_presentation(index) {
        if doc.contains_spinner() {
            3u8.hash(&mut meta_hasher);
            app.animation_frame.hash(&mut meta_hasher);
            return meta_hasher.finish().max(1);
        }
        return if has_stamp {
            meta_hasher.finish().max(1)
        } else {
            0
        };
    }
    match item {
        TranscriptItem::Tool {
            id, name, state, ..
        } if app.presenters.has_tool_presenter(name)
            || app.tui_registry.has_tool_widget_renderers() =>
        {
            let item_running = matches!(state, ToolState::Pending | ToolState::Running);
            let uses_activities = app.presenters.tool_presenter_uses_activities(name)
                || pi_plugin::ActivityLookup::by_tool_call(&app.activities, id).is_some();
            if !item_running && !uses_activities {
                return if has_stamp {
                    meta_hasher.finish().max(1)
                } else {
                    0
                };
            }
            let spinning = item_running || (uses_activities && app.activities.has_spinning());
            1u8.hash(&mut meta_hasher);
            if uses_activities {
                app.activities.revision().hash(&mut meta_hasher);
            }
            if item_running {
                let elapsed_secs = app
                    .tool_started_at
                    .get(id)
                    .map(|started| started.elapsed().as_secs())
                    .unwrap_or(0);
                elapsed_secs.hash(&mut meta_hasher);
            }
            if spinning {
                app.animation_frame.hash(&mut meta_hasher);
                if uses_activities {
                    app.activities
                        .max_running_elapsed_secs()
                        .hash(&mut meta_hasher);
                }
            }
            meta_hasher.finish().max(1)
        }
        TranscriptItem::Custom {
            entry,
            message: true,
            ..
        } => {
            let custom_type = entry
                .get("customType")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if !app
                .presenters
                .message_presenter_uses_activities(custom_type)
            {
                return if has_stamp {
                    meta_hasher.finish().max(1)
                } else {
                    0
                };
            }
            let spinning = app.activities.has_spinning();
            2u8.hash(&mut meta_hasher);
            app.activities.revision().hash(&mut meta_hasher);
            if spinning {
                app.animation_frame.hash(&mut meta_hasher);
                app.activities
                    .max_running_elapsed_secs()
                    .hash(&mut meta_hasher);
            }
            meta_hasher.finish().max(1)
        }
        _ => {
            if has_stamp {
                meta_hasher.finish().max(1)
            } else {
                0
            }
        }
    }
}

#[derive(Debug)]
pub(in crate::tui) struct TranscriptLayoutEntry {
    key: TranscriptLayoutKey,
    tui_revision: u64,
    show_startup_header: bool,
    show_working_placeholder: bool,
    working_activity_stamp: u64,
    items: Vec<CachedTranscriptItemRender>,
    mw_entries: Vec<pi_plugin::ratatui::TranscriptEntry>,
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
    let ext_presentation = app.extension_surface.transcript_presentation(index);
    let rendered = ext_presentation
        .is_none()
        .then(|| app.extension_surface.transcript_lines(index))
        .flatten();
    let extension_index = rendered.as_ref().map(|_| index);
    if matches!(item, TranscriptItem::Custom { message: false, .. })
        && ext_presentation.is_none()
        && rendered.is_none()
    {
        return None;
    }
    if rendered.as_ref().is_some_and(Vec::is_empty) {
        return None;
    }
    if (app.extension_surface.hide_working() || composer_embeds_working(app))
        && ext_presentation.is_none()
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
    let working = ext_presentation.is_none()
        && rendered.is_none()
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
    let (lines, links, images, tui_spots, content_height, background_spans, wrapped_row_starts) =
        if let Some(doc) = ext_presentation {
            let expand_hint = app.expand_key_hint();
            let rendered_item = super::presentation::render_presentation(
                doc,
                &super::presentation::PresentationRenderCtx {
                    pad: usize::from(app.ui_settings.output_pad),
                    width: usize::from(width.max(1)),
                    expand_hint: &expand_hint,
                    code_indent: &app.ui_settings.code_block_indent,
                    hyperlinks: super::terminal::supports_osc8_hyperlinks(),
                    mermaid_mode: app.ui_settings.mermaid_mode,
                    show_images: app.ui_settings.show_images,
                    animation_frame: app.animation_frame,
                    preferences: app.ui_settings.presentation_preferences(),
                    theme: &theme,
                },
            );
            if rendered_item.lines.is_empty() {
                return None;
            }
            let (content_height, mut spans, row_starts) =
                measure_wrapped_lines_detailed(&rendered_item.lines, width.max(1));
            if let Some(card_bg) = rendered_item.background {
                spans = vec![(0, content_height, card_bg)];
            }
            (
                Arc::new(rendered_item.lines),
                Arc::new(rendered_item.links),
                Arc::new(rendered_item.images),
                Arc::new(rendered_item.tui_spots),
                content_height,
                Arc::new(spans),
                row_starts.map(Arc::new),
            )
        } else if let Some(lines) = rendered {
            let (height, spans, row_starts) = measure_wrapped_lines_detailed(&lines, width.max(1));
            (
                Arc::new(lines),
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                height,
                Arc::new(spans),
                row_starts.map(Arc::new),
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
            let (content_height, mut spans, row_starts) =
                measure_wrapped_lines_detailed(&rendered_item.lines, width.max(1));
            if let Some(card_bg) = rendered_item.background {
                spans = vec![(0, content_height, card_bg)];
            }
            (
                Arc::new(rendered_item.lines),
                Arc::new(rendered_item.links),
                Arc::new(rendered_item.images),
                Arc::new(rendered_item.tui_spots),
                content_height,
                Arc::new(spans),
                row_starts.map(Arc::new),
            )
        };
    let height = content_height;
    Some(CachedTranscriptBlock {
        transcript_index,
        extension_index,
        tool_group_key: None,
        lines,
        links,
        images,
        tui_spots,
        is_prompt_boundary,
        working,
        start: 0,
        height,
        background_spans,
        wrapped_row_starts,
    })
}

fn assemble_transcript_layout(
    app: &App,
    width: u16,
    appearance: TerminalAppearance,
    startup_height: usize,
    items: &[CachedTranscriptItemRender],
    working_block: Option<&CachedTranscriptBlock>,
    mw_entries: Option<&[pi_plugin::ratatui::TranscriptEntry]>,
) -> Arc<CachedTranscriptLayout> {
    if app.tui_registry.has_transcript_middleware() {
        return assemble_transcript_layout_with_middleware(
            app,
            width,
            appearance,
            startup_height,
            items,
            working_block,
            mw_entries,
        );
    }
    let mut next_start = startup_height;
    let mut blocks = Vec::with_capacity(
        items
            .len()
            .saturating_add(usize::from(working_block.is_some())),
    );
    let push_positioned = |blocks: &mut Vec<CachedTranscriptBlock>,
                           next_start: &mut usize,
                           block: &CachedTranscriptBlock| {
        if *next_start > 0 {
            *next_start = next_start.saturating_add(1);
        }
        let mut positioned = block.clone();
        positioned.start = *next_start;
        *next_start = next_start.saturating_add(positioned.height);
        blocks.push(positioned);
    };
    for item in items {
        if let Some(Some(block)) = item.block.borrow().as_ref() {
            push_positioned(&mut blocks, &mut next_start, block);
        }
    }
    if let Some(working) = working_block {
        push_positioned(&mut blocks, &mut next_start, working);
    }
    let line_count = next_start.saturating_add(usize::from(next_start > 0));
    Arc::new(CachedTranscriptLayout {
        blocks,
        startup_height,
        line_count,
    })
}

fn cached_to_rendered_block(block: &CachedTranscriptBlock) -> pi_plugin::ratatui::RenderedBlock {
    let attachments = super::ratatui_host::HostBlockAttachments {
        links: Arc::clone(&block.links),
        images: Arc::clone(&block.images),
    };
    pi_plugin::ratatui::RenderedBlock {
        transcript_index: block.transcript_index,
        extension_index: block.extension_index,
        group_key: block.tool_group_key.clone(),
        lines: Arc::clone(&block.lines),
        spots: Arc::clone(&block.tui_spots),
        background_spans: Arc::clone(&block.background_spans),
        is_prompt_boundary: block.is_prompt_boundary,
        working: block.working,
        gap_before: None,
        host_attachments: Some(Arc::new(attachments)),
    }
}

fn assemble_transcript_layout_with_middleware(
    app: &App,
    width: u16,
    appearance: TerminalAppearance,
    startup_height: usize,
    items: &[CachedTranscriptItemRender],
    working_block: Option<&CachedTranscriptBlock>,
    precomputed_entries: Option<&[pi_plugin::ratatui::TranscriptEntry]>,
) -> Arc<CachedTranscriptLayout> {
    let theme = app.active_theme(appearance);
    let md_appearance = app.effective_markdown_appearance(appearance);
    let working_secs = app.working_elapsed_seconds();
    let owned_entries;
    let entries: &[pi_plugin::ratatui::TranscriptEntry] = match precomputed_entries {
        Some(slice) => slice,
        None => {
            owned_entries = super::ratatui_host::build_transcript_entries(app);
            &owned_entries
        }
    };
    let expand_hint = app.expand_key_hint();
    let env = super::ratatui_host::build_layout_env(
        app,
        usize::from(width),
        usize::from(app.ui_settings.output_pad),
        &expand_hint,
    );
    let entry_renderer =
        |index: usize, req_width: usize| -> Option<pi_plugin::ratatui::RenderedBlock> {
            let cached = items.get(index)?;
            let req_u16 = u16::try_from(req_width.max(1)).unwrap_or(u16::MAX);
            if req_u16 == width {
                if let Some(opt_block) = cached.block.borrow().as_ref() {
                    return opt_block.as_ref().map(cached_to_rendered_block);
                }
                let rendered = render_transcript_block(
                    app,
                    index,
                    &cached.source,
                    width,
                    appearance,
                    md_appearance,
                    working_secs,
                );
                let out = rendered.as_ref().map(cached_to_rendered_block);
                *cached.block.borrow_mut() = Some(rendered);
                return out;
            }
            if let Some((cached_w, opt_block)) = cached.narrow_block.borrow().as_ref()
                && *cached_w == req_u16
            {
                return opt_block.as_ref().map(cached_to_rendered_block);
            }
            let rendered = render_transcript_block(
                app,
                index,
                &cached.source,
                req_u16,
                appearance,
                md_appearance,
                working_secs,
            );
            let out = rendered.as_ref().map(cached_to_rendered_block);
            *cached.narrow_block.borrow_mut() = Some((req_u16, rendered));
            out
        };
    let host = super::ratatui_host::CliTuiHost::new(
        app,
        &theme,
        appearance,
        md_appearance,
        Some(&entry_renderer),
    );
    let stock_next = |_entries: &[pi_plugin::ratatui::TranscriptEntry],
                      _env: &pi_plugin::ratatui::TuiLayoutEnv<'_>,
                      host: &dyn pi_plugin::ratatui::TuiHost| {
        let blocks = (0..items.len())
            .filter_map(|index| host.render_entry_default(index, usize::from(width)))
            .collect();
        pi_plugin::ratatui::TranscriptLayout {
            blocks,
            next_repaint_in_ms: None,
        }
    };
    let result = app
        .tui_registry
        .run_transcript_middleware(entries, &env, &host, &stock_next);
    app.tui_next_repaint_at.set(
        result
            .next_repaint_in_ms
            .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms)),
    );
    let mut next_start = startup_height;
    let mut blocks = Vec::with_capacity(
        result
            .blocks
            .len()
            .saturating_add(usize::from(working_block.is_some())),
    );
    for rb in result.blocks {
        let gap = rb.gap_before.unwrap_or(1);
        if next_start > 0 && gap > 0 {
            next_start = next_start.saturating_add(gap);
        }
        let (links, images) = super::ratatui_host::extract_attachments(&rb.host_attachments);
        let (height, measured_bgs, row_starts) =
            measure_wrapped_lines_detailed(&rb.lines, width.max(1));
        let background_spans = if rb.background_spans.is_empty() {
            Arc::new(measured_bgs)
        } else {
            rb.background_spans
        };
        let start = next_start;
        next_start = next_start.saturating_add(height);
        blocks.push(CachedTranscriptBlock {
            transcript_index: rb.transcript_index,
            extension_index: rb.extension_index,
            tool_group_key: rb.group_key,
            lines: rb.lines,
            links,
            images,
            tui_spots: rb.spots,
            is_prompt_boundary: rb.is_prompt_boundary,
            working: rb.working,
            start,
            height,
            background_spans,
            wrapped_row_starts: row_starts.map(Arc::new),
        });
    }
    if let Some(working) = working_block {
        if next_start > 0 {
            next_start = next_start.saturating_add(1);
        }
        let mut positioned = working.clone();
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
    let tui_revision = {
        let mut h = DefaultHasher::new();
        app.tui_ui_revision.hash(&mut h);
        app.tui_registry.combined_revision().hash(&mut h);
        h.finish()
    };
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
    let working_activity_stamp = if show_working_placeholder {
        app.activities.revision()
    } else {
        0
    };
    let has_mw = app.tui_registry.has_transcript_middleware();
    let expand_hint = has_mw.then(|| app.expand_key_hint());
    let mw_env = expand_hint.as_deref().map(|hint| {
        super::ratatui_host::build_layout_env(
            app,
            usize::from(width),
            usize::from(app.ui_settings.output_pad),
            hint,
        )
    });
    {
        let mut cache = app.transcript_layout_cache.borrow_mut();
        if let Some(entry) = cache.entries.iter_mut().find(|entry| entry.key == key) {
            let mw_entries_ready = !has_mw || entry.mw_entries.len() == app.transcript.len();
            if entry.tui_revision == tui_revision
                && entry.show_startup_header == show_startup_header
                && entry.show_working_placeholder == show_working_placeholder
                && entry.working_activity_stamp == working_activity_stamp
                && entry.layout.startup_height == startup_height
                && entry.items.len() == app.transcript.len()
                && mw_entries_ready
                && entry
                    .items
                    .iter()
                    .enumerate()
                    .zip(&app.transcript)
                    .rev()
                    .all(|((index, cached), current)| {
                        cached.source == *current
                            && cached.meta_stamp == item_meta_stamp(app, index)
                            && cached.dynamic_stamp
                                == item_dynamic_stamp(
                                    app,
                                    index,
                                    current,
                                    has_mw.then_some(entry.mw_entries.as_slice()),
                                    mw_env.as_ref(),
                                )
                    })
            {
                return Arc::clone(&entry.layout);
            }
            let tui_rev_changed = entry.tui_revision != tui_revision;
            if entry.items.len() > app.transcript.len() {
                entry.items.truncate(app.transcript.len());
            }
            if has_mw {
                if entry.mw_entries.len() > app.transcript.len() {
                    entry.mw_entries.truncate(app.transcript.len());
                }
                for (index, current) in app.transcript.iter().enumerate() {
                    let meta_stamp = item_meta_stamp(app, index);
                    let needs_refresh = index >= entry.mw_entries.len()
                        || index >= entry.items.len()
                        || entry.items[index].source != *current
                        || entry.items[index].meta_stamp != meta_stamp
                        || matches!(
                            current,
                            TranscriptItem::Tool {
                                state: ToolState::Pending | ToolState::Running,
                                ..
                            }
                        );
                    if needs_refresh
                        && let Some(projected) =
                            super::ratatui_host::build_single_transcript_entry(app, index)
                    {
                        if index < entry.mw_entries.len() {
                            entry.mw_entries[index] = projected;
                        } else {
                            entry.mw_entries.push(projected);
                        }
                    }
                }
            } else {
                entry.mw_entries.clear();
            }
            let mw_slice = has_mw.then_some(entry.mw_entries.as_slice());
            for (index, current) in app.transcript.iter().enumerate() {
                let meta_stamp = item_meta_stamp(app, index);
                let stamp = item_dynamic_stamp(app, index, current, mw_slice, mw_env.as_ref());
                if index < entry.items.len() {
                    let item_dirty = entry.items[index].source != *current
                        || entry.items[index].meta_stamp != meta_stamp
                        || entry.items[index].dynamic_stamp != stamp
                        || tui_rev_changed;
                    if item_dirty {
                        if has_mw {
                            *entry.items[index].block.borrow_mut() = None;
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
                            *entry.items[index].block.borrow_mut() = Some(block);
                        }
                        if entry.items[index].source != *current {
                            entry.items[index].source.clone_from(current);
                        }
                        entry.items[index].meta_stamp = meta_stamp;
                        entry.items[index].dynamic_stamp = stamp;
                        *entry.items[index].narrow_block.borrow_mut() = None;
                    }
                } else {
                    let block = if has_mw {
                        None
                    } else {
                        Some(render_transcript_block(
                            app,
                            index,
                            current,
                            width,
                            appearance,
                            markdown_appearance,
                            working_elapsed_seconds,
                        ))
                    };
                    entry.items.push(CachedTranscriptItemRender {
                        source: current.clone(),
                        meta_stamp,
                        dynamic_stamp: stamp,
                        block: std::cell::RefCell::new(block),
                        narrow_block: std::cell::RefCell::new(None),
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
            entry.tui_revision = tui_revision;
            entry.show_startup_header = show_startup_header;
            entry.show_working_placeholder = show_working_placeholder;
            entry.working_activity_stamp = working_activity_stamp;
            entry.layout = assemble_transcript_layout(
                app,
                width,
                appearance,
                startup_height,
                &entry.items,
                entry.working_block.as_ref(),
                has_mw.then_some(entry.mw_entries.as_slice()),
            );
            return Arc::clone(&entry.layout);
        }
    }

    let mw_entries = if has_mw {
        super::ratatui_host::build_transcript_entries(app)
    } else {
        Vec::new()
    };
    let mw_slice = has_mw.then_some(mw_entries.as_slice());
    let mut items = Vec::with_capacity(app.transcript.len());
    for (index, current) in app.transcript.iter().enumerate() {
        let meta_stamp = item_meta_stamp(app, index);
        let stamp = item_dynamic_stamp(app, index, current, mw_slice, mw_env.as_ref());
        let block = if has_mw {
            None
        } else {
            Some(render_transcript_block(
                app,
                index,
                current,
                width,
                appearance,
                markdown_appearance,
                working_elapsed_seconds,
            ))
        };
        items.push(CachedTranscriptItemRender {
            source: current.clone(),
            meta_stamp,
            dynamic_stamp: stamp,
            block: std::cell::RefCell::new(block),
            narrow_block: std::cell::RefCell::new(None),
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
    let layout = assemble_transcript_layout(
        app,
        width,
        appearance,
        startup_height,
        &items,
        working_block.as_ref(),
        mw_slice,
    );
    let mut cache = app.transcript_layout_cache.borrow_mut();
    if cache.entries.len() >= 8 {
        cache.entries.remove(0);
    }
    cache.entries.push(TranscriptLayoutEntry {
        key,
        tui_revision,
        show_startup_header,
        show_working_placeholder,
        working_activity_stamp,
        items,
        mw_entries,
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

fn line_fits_single_row(line: &Line<'_>, max_width: usize) -> bool {
    let mut total = 0usize;
    for span in &line.spans {
        let text = span.content.as_ref();
        if text.is_ascii() {
            if text.bytes().any(|b| b < 0x20) {
                return false;
            }
            total += text.len();
        } else {
            if text.chars().any(char::is_control) {
                return false;
            }
            total += unicode_width::UnicodeWidthStr::width(text);
        }
        if total > max_width {
            return false;
        }
    }
    true
}

pub(in crate::tui) fn measure_wrapped_lines_and_backgrounds(
    lines: &[Line<'_>],
    width: u16,
) -> (usize, Vec<(usize, usize, Color)>) {
    let (height, ranges, _) = measure_wrapped_lines_detailed(lines, width);
    (height, ranges)
}

pub(in crate::tui) type BackgroundSpan = (usize, usize, Color);
type MeasuredWrappedLines = (usize, Vec<BackgroundSpan>, Option<Vec<usize>>);

fn measure_wrapped_lines_detailed(lines: &[Line<'_>], width: u16) -> MeasuredWrappedLines {
    let width = width.max(1);
    let max_width = usize::from(width);
    if lines
        .iter()
        .all(|line| line_fits_single_row(line, max_width))
    {
        let mut ranges: Vec<(usize, usize, Color)> = Vec::new();
        for (row, line) in lines.iter().enumerate() {
            if let Some(bg) = line.style.bg {
                let end = row + 1;
                if let Some((_, previous_end, prev_bg)) = ranges.last_mut()
                    && *previous_end == row
                    && *prev_bg == bg
                {
                    *previous_end = end;
                } else {
                    ranges.push((row, end, bg));
                }
            }
        }
        return (lines.len().max(1), ranges, None);
    }
    let mut ranges: Vec<(usize, usize, Color)> = Vec::new();
    let mut row_starts = Vec::with_capacity(lines.len());
    let mut row = 0usize;
    for line in lines {
        row_starts.push(row);
        let height = if line_fits_single_row(line, max_width) {
            1
        } else {
            Paragraph::new(line.clone())
                .wrap(Wrap { trim: false })
                .line_count(width)
                .max(1)
        };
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
    (row.max(1), ranges, Some(row_starts))
}
