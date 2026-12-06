//! Incremental measurement and multi-key layout cache for scrollable Ratatui transcripts.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ratatui::style::{Color, Modifier};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

use super::App;
use super::state::ToolGroupTransitionKind;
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
    pub(in crate::tui) is_prompt_boundary: bool,
    pub(in crate::tui) working: bool,
    pub(in crate::tui) start: usize,
    pub(in crate::tui) height: usize,
    pub(in crate::tui) background_spans: Arc<Vec<(usize, usize, Color)>>,
}

#[derive(Debug)]
struct CachedTranscriptItemRender {
    source: TranscriptItem,
    dynamic_stamp: u64,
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
    app.ui_settings
        .presentation_density
        .as_str()
        .hash(&mut hasher);
    app.ui_settings
        .presentation_icon_set
        .as_str()
        .hash(&mut hasher);
    app.ui_settings.tidy_enabled.hash(&mut hasher);
    app.ui_settings.tidy.style.as_str().hash(&mut hasher);
    app.ui_settings.tidy.icons.hash(&mut hasher);
    app.ui_settings.tidy.group_tools.hash(&mut hasher);
    app.ui_settings.tidy.always_show_tools.hash(&mut hasher);
    app.ui_settings.tidy.frame_messages.hash(&mut hasher);
    app.ui_settings.tidy.show_duration.hash(&mut hasher);
    std::mem::discriminant(&app.ui_settings.quiet_startup).hash(&mut hasher);
    hasher.finish()
}

fn item_dynamic_stamp(app: &App, index: usize, item: &TranscriptItem) -> u64 {
    if let Some(doc) = app.extension_surface.transcript_presentation(index) {
        if doc.contains_spinner() {
            let mut hasher = DefaultHasher::new();
            3u8.hash(&mut hasher);
            app.animation_frame.hash(&mut hasher);
            return hasher.finish().max(1);
        }
        return 0;
    }
    match item {
        TranscriptItem::Tool {
            id, name, state, ..
        } if app.presenters.has_tool_presenter(name) => {
            let item_running = matches!(state, ToolState::Pending | ToolState::Running);
            let uses_activities = app.presenters.tool_presenter_uses_activities(name)
                || pi_plugin::ActivityLookup::by_tool_call(&app.activities, id).is_some();
            if !item_running && !uses_activities {
                return 0;
            }
            let spinning = item_running || (uses_activities && app.activities.has_spinning());
            let mut hasher = DefaultHasher::new();
            1u8.hash(&mut hasher);
            if uses_activities {
                app.activities.revision().hash(&mut hasher);
            }
            if item_running {
                let elapsed_secs = app
                    .tool_started_at
                    .get(id)
                    .map(|started| started.elapsed().as_secs())
                    .unwrap_or(0);
                elapsed_secs.hash(&mut hasher);
            }
            if spinning {
                app.animation_frame.hash(&mut hasher);
                if uses_activities {
                    app.activities.max_running_elapsed_secs().hash(&mut hasher);
                }
            }
            hasher.finish().max(1)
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
                return 0;
            }
            let spinning = app.activities.has_spinning();
            let mut hasher = DefaultHasher::new();
            2u8.hash(&mut hasher);
            app.activities.revision().hash(&mut hasher);
            if spinning {
                app.animation_frame.hash(&mut hasher);
                app.activities.max_running_elapsed_secs().hash(&mut hasher);
            }
            hasher.finish().max(1)
        }
        _ => 0,
    }
}

#[derive(Debug)]
pub(in crate::tui) struct TranscriptLayoutEntry {
    key: TranscriptLayoutKey,
    show_startup_header: bool,
    show_working_placeholder: bool,
    working_activity_stamp: u64,
    tool_group_transition_revision: u64,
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
    let (lines, links, images, content_height, background_spans) =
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
        } else if let Some(lines) = rendered {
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
        tool_group_key: None,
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

fn is_foldable_tidy_tool(app: &App, index: usize, item: &TranscriptItem) -> bool {
    let TranscriptItem::Tool {
        id, name, state, ..
    } = item
    else {
        return false;
    };
    if !matches!(state, ToolState::Succeeded) {
        return false;
    }
    if app
        .extension_surface
        .transcript_presentation(index)
        .is_some()
        || app.extension_surface.transcript_lines(index).is_some()
    {
        return false;
    }
    if app.item_expanded_overrides.get(&index).copied() == Some(true) {
        return false;
    }
    if app
        .ui_settings
        .tidy
        .always_show_tools
        .iter()
        .any(|keep| keep == name)
    {
        return false;
    }
    if pi_plugin::ActivityLookup::by_tool_call(&app.activities, id)
        .is_some_and(|act| act.status.is_in_flight())
    {
        return false;
    }
    true
}

fn format_group_duration(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    if ms < 1_000.0 {
        Some(format!("{}ms", ms.round() as u64))
    } else if ms < 60_000.0 {
        Some(format!("{:.1}s", ms / 1_000.0))
    } else {
        let secs = (ms / 1_000.0).round() as u64;
        Some(format!("{}m{:02}s", secs / 60, secs % 60))
    }
}

fn render_tool_group_block(
    app: &App,
    run: &[&CachedTranscriptItemRender],
    group_key: String,
    expanded: bool,
    width: u16,
    appearance: TerminalAppearance,
) -> CachedTranscriptBlock {
    let preferences = app.ui_settings.presentation_preferences();
    let ascii = preferences.icon_set == pi_plugin::PresentationIconSet::Ascii;
    let sep = if ascii { " | " } else { " · " };
    let chevron = if expanded {
        if ascii { "v" } else { "▾" }
    } else if ascii {
        ">"
    } else {
        "▸"
    };

    let mut counts: Vec<(&str, usize)> = Vec::new();
    let mut total_ms = 0.0_f64;
    let mut has_duration = false;
    for entry in run {
        if let TranscriptItem::Tool {
            name,
            render_result,
            ..
        } = &entry.source
        {
            if let Some((_, count)) = counts.iter_mut().find(|(tool, _)| *tool == name.as_str()) {
                *count += 1;
            } else {
                counts.push((name.as_str(), 1));
            }
            if let Some(ms) = render_result
                .as_ref()
                .and_then(|r| r.get("durationMs"))
                .and_then(serde_json::Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                total_ms += ms;
                has_duration = true;
            }
        }
    }
    let summary = counts
        .iter()
        .map(|(name, count)| {
            if *count == 1 {
                (*name).to_string()
            } else {
                format!("{count} {name}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");

    let expand_hint = app.expand_key_hint();
    let mut spans = vec![
        pi_plugin::ViewSpan::styled(
            format!("{chevron} {} tools", run.len()),
            pi_plugin::ViewStyle::slot("tool.title", pi_plugin::SemanticColor::ToolTitle).bold(),
        ),
        pi_plugin::ViewSpan::styled(
            format!("{sep}{summary}"),
            pi_plugin::ViewStyle::semantic(pi_plugin::SemanticColor::Muted),
        ),
    ];
    if app.ui_settings.tidy.show_duration
        && has_duration
        && let Some(dur) = format_group_duration(total_ms)
    {
        spans.push(pi_plugin::ViewSpan::styled(
            format!("{sep}{dur}"),
            pi_plugin::ViewStyle::semantic(pi_plugin::SemanticColor::Dim),
        ));
    }
    let hint_text = if expanded {
        " (click to fold)".to_string()
    } else {
        format!(" (click or {expand_hint} to expand)")
    };
    spans.push(pi_plugin::ViewSpan::styled(
        hint_text,
        pi_plugin::ViewStyle::semantic(pi_plugin::SemanticColor::Dim),
    ));

    let border_color =
        pi_plugin::StyleColor::slot("tidy.border.success", pi_plugin::SemanticColor::BorderMuted);
    let frame = match app.ui_settings.tidy.style {
        pi_settings::TidyStyleSetting::Rounded => pi_plugin::FrameStyle::Bordered {
            title: None,
            color: border_color,
        },
        pi_settings::TidyStyleSetting::Rail => pi_plugin::FrameStyle::Rail {
            color: border_color,
        },
    };
    let icon = app.ui_settings.tidy.icons.then(|| {
        pi_plugin::StatusIcon::symbol(
            if ascii { "+" } else { "✓" },
            pi_plugin::ViewStyle::slot("tidy.icon.success", pi_plugin::SemanticColor::Success),
        )
    });
    let doc = pi_plugin::Presentation {
        frame,
        icon,
        header: pi_plugin::ViewLine::new(spans),
        body: Vec::new(),
        footer: None,
        collapsible: true,
    };
    let theme = app.active_theme(appearance);
    let rendered = super::presentation::render_presentation(
        &doc,
        &super::presentation::PresentationRenderCtx {
            pad: usize::from(app.ui_settings.output_pad),
            width: usize::from(width.max(1)),
            expand_hint: &expand_hint,
            code_indent: &app.ui_settings.code_block_indent,
            hyperlinks: super::terminal::supports_osc8_hyperlinks(),
            mermaid_mode: app.ui_settings.mermaid_mode,
            show_images: app.ui_settings.show_images,
            animation_frame: app.animation_frame,
            preferences,
            theme: &theme,
        },
    );
    let (height, background_spans) =
        measure_wrapped_lines_and_backgrounds(&rendered.lines, width.max(1));
    CachedTranscriptBlock {
        transcript_index: None,
        extension_index: None,
        tool_group_key: Some(group_key),
        lines: Arc::new(rendered.lines),
        links: Arc::new(rendered.links),
        images: Arc::new(rendered.images),
        is_prompt_boundary: false,
        working: false,
        start: 0,
        height,
        background_spans: Arc::new(background_spans),
    }
}

fn render_transitioning_children_block(
    entries: &[CachedTranscriptItemRender],
    visible_permille: u16,
    deduct_lines: usize,
    width: u16,
) -> Option<CachedTranscriptBlock> {
    if visible_permille == 0 {
        return None;
    }
    let mut combined_lines: Vec<Line<'static>> = Vec::new();
    let mut combined_links: Vec<crate::markdown::RenderedLink> = Vec::new();
    let mut combined_images: Vec<crate::markdown::RenderedImage> = Vec::new();

    for entry in entries {
        let Some(block) = &entry.block else {
            continue;
        };
        if !combined_lines.is_empty() {
            combined_lines.push(Line::default());
        }
        let line_offset = combined_lines.len();
        combined_lines.extend(block.lines.iter().cloned());
        for link in block.links.iter() {
            let mut shifted = link.clone();
            shifted.line = shifted.line.saturating_add(line_offset);
            combined_links.push(shifted);
        }
        for image in block.images.iter() {
            let mut shifted = image.clone();
            shifted.line = shifted.line.saturating_add(line_offset);
            combined_images.push(shifted);
        }
    }

    let total_lines = combined_lines.len();
    let max_budget = total_lines.saturating_sub(deduct_lines);
    if max_budget == 0 {
        return None;
    }
    let keep_lines = if visible_permille >= 1000 {
        max_budget
    } else {
        (((max_budget as u64) * u64::from(visible_permille)).div_ceil(1000) as usize)
            .clamp(1, max_budget)
    };
    combined_lines.truncate(keep_lines);
    if keep_lines < total_lines
        && let Some(edge) = combined_lines.last_mut()
    {
        for span in &mut edge.spans {
            span.style = span.style.add_modifier(Modifier::DIM);
        }
    }
    combined_links.retain(|link| link.line < keep_lines);
    combined_images.retain(|image| image.line < keep_lines);

    let (height, background_spans) =
        measure_wrapped_lines_and_backgrounds(&combined_lines, width.max(1));
    Some(CachedTranscriptBlock {
        transcript_index: None,
        extension_index: None,
        tool_group_key: None,
        lines: Arc::new(combined_lines),
        links: Arc::new(combined_links),
        images: Arc::new(combined_images),
        is_prompt_boundary: false,
        working: false,
        start: 0,
        height,
        background_spans: Arc::new(background_spans),
    })
}

fn assemble_transcript_layout(
    app: &App,
    width: u16,
    appearance: TerminalAppearance,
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

    let fold_groups =
        app.ui_settings.tidy_enabled && app.ui_settings.tidy.group_tools && !app.tools_expanded;
    let mut i = 0;
    while i < items.len() {
        if fold_groups
            && items[i].block.is_some()
            && is_foldable_tidy_tool(app, i, &items[i].source)
        {
            let mut j = i + 1;
            while j < items.len()
                && items[j].block.is_some()
                && is_foldable_tidy_tool(app, j, &items[j].source)
            {
                j += 1;
            }
            if j - i >= 2 {
                let run_len = j - i;
                let group_key = match &items[i].source {
                    TranscriptItem::Tool { id, .. } => id.as_str().to_string(),
                    _ => i.to_string(),
                };
                if let Some(transition) = app.tool_group_transitions.get(&group_key).copied() {
                    match transition.kind {
                        ToolGroupTransitionKind::HoldingToFold => {
                            let settled = transition.settled_prefix.min(run_len.saturating_sub(1));
                            if settled >= 2 {
                                let settled_run: Vec<&CachedTranscriptItemRender> =
                                    items[i..i + settled].iter().collect();
                                let summary_block = render_tool_group_block(
                                    app,
                                    &settled_run,
                                    group_key,
                                    false,
                                    width,
                                    appearance,
                                );
                                push_positioned(&mut blocks, &mut next_start, &summary_block);
                            }
                            let visible_start = if settled >= 2 { i + settled } else { i };
                            for entry in &items[visible_start..j] {
                                if let Some(block) = &entry.block {
                                    push_positioned(&mut blocks, &mut next_start, block);
                                }
                            }
                        }
                        ToolGroupTransitionKind::Collapsing => {
                            let settled = transition.settled_prefix.min(run_len.saturating_sub(1));
                            let header_run: Vec<&CachedTranscriptItemRender> = if settled >= 2 {
                                items[i..i + settled].iter().collect()
                            } else {
                                items[i..j].iter().collect()
                            };
                            let header_expanded = settled < 2 && transition.visible_permille > 0;
                            let summary_block = render_tool_group_block(
                                app,
                                &header_run,
                                group_key,
                                header_expanded,
                                width,
                                appearance,
                            );
                            let header_height = summary_block.height;
                            push_positioned(&mut blocks, &mut next_start, &summary_block);
                            let anim_start = if settled >= 2 { i + settled } else { i };
                            // Deduct the newly inserted header + gap when transitioning from an
                            // unheaded hold state so frame 1 never bounces upward before shrinking.
                            let deduct_lines = if !transition.from_headed && settled < 2 {
                                header_height.saturating_add(1)
                            } else {
                                0
                            };
                            if let Some(slice_block) = render_transitioning_children_block(
                                &items[anim_start..j],
                                transition.visible_permille,
                                deduct_lines,
                                width,
                            ) {
                                push_positioned(&mut blocks, &mut next_start, &slice_block);
                            }
                        }
                        ToolGroupTransitionKind::Expanding => {
                            let run: Vec<&CachedTranscriptItemRender> =
                                items[i..j].iter().collect();
                            let summary_block = render_tool_group_block(
                                app, &run, group_key, true, width, appearance,
                            );
                            push_positioned(&mut blocks, &mut next_start, &summary_block);
                            if let Some(slice_block) = render_transitioning_children_block(
                                &items[i..j],
                                transition.visible_permille,
                                0,
                                width,
                            ) {
                                push_positioned(&mut blocks, &mut next_start, &slice_block);
                            }
                        }
                    }
                    i = j;
                    continue;
                }
                let run: Vec<&CachedTranscriptItemRender> = items[i..j].iter().collect();
                let expanded = app.expanded_tool_groups.contains(&group_key);
                let summary_block =
                    render_tool_group_block(app, &run, group_key, expanded, width, appearance);
                push_positioned(&mut blocks, &mut next_start, &summary_block);
                if expanded {
                    for entry in &items[i..j] {
                        if let Some(block) = &entry.block {
                            push_positioned(&mut blocks, &mut next_start, block);
                        }
                    }
                }
                i = j;
                continue;
            }
        }
        if let Some(block) = &items[i].block {
            push_positioned(&mut blocks, &mut next_start, block);
        }
        i += 1;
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
    let working_activity_stamp = if show_working_placeholder {
        app.activities.revision()
    } else {
        0
    };
    {
        let mut cache = app.transcript_layout_cache.borrow_mut();
        if let Some(entry) = cache.entries.iter_mut().find(|entry| entry.key == key) {
            if entry.show_startup_header == show_startup_header
                && entry.show_working_placeholder == show_working_placeholder
                && entry.working_activity_stamp == working_activity_stamp
                && entry.tool_group_transition_revision == app.tool_group_transition_revision
                && entry.layout.startup_height == startup_height
                && entry.items.len() == app.transcript.len()
                && entry
                    .items
                    .iter()
                    .enumerate()
                    .zip(&app.transcript)
                    .rev()
                    .all(|((index, cached), current)| {
                        cached.source == *current
                            && cached.dynamic_stamp == item_dynamic_stamp(app, index, current)
                    })
            {
                return Arc::clone(&entry.layout);
            }
            if entry.items.len() > app.transcript.len() {
                entry.items.truncate(app.transcript.len());
            }
            for (index, current) in app.transcript.iter().enumerate() {
                let stamp = item_dynamic_stamp(app, index, current);
                if index < entry.items.len() {
                    if entry.items[index].source != *current
                        || entry.items[index].dynamic_stamp != stamp
                    {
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
                        entry.items[index].dynamic_stamp = stamp;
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
                        dynamic_stamp: stamp,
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
            entry.working_activity_stamp = working_activity_stamp;
            entry.tool_group_transition_revision = app.tool_group_transition_revision;
            entry.layout = assemble_transcript_layout(
                app,
                width,
                appearance,
                startup_height,
                &entry.items,
                entry.working_block.as_ref(),
            );
            return Arc::clone(&entry.layout);
        }
    }

    let mut items = Vec::with_capacity(app.transcript.len());
    for (index, current) in app.transcript.iter().enumerate() {
        let stamp = item_dynamic_stamp(app, index, current);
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
            dynamic_stamp: stamp,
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
    let layout = assemble_transcript_layout(
        app,
        width,
        appearance,
        startup_height,
        &items,
        working_block.as_ref(),
    );
    let mut cache = app.transcript_layout_cache.borrow_mut();
    if cache.entries.len() >= 8 {
        cache.entries.remove(0);
    }
    cache.entries.push(TranscriptLayoutEntry {
        key,
        show_startup_header,
        show_working_placeholder,
        working_activity_stamp,
        tool_group_transition_revision: app.tool_group_transition_revision,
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
