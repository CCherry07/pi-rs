use pi_plugin::Presentation;
use pi_plugin::channel::{
    ApprovalAction, LiveProgressTarget, OutboundActionButton, OutboundDelivery, OutboundLevel,
    RunProgressStage, RunProgressView, ThreadKey,
};
use serde_json::{Map, Value, json};

/// Safe per-card Markdown byte ceiling well below Feishu's 30KB card JSON payload limit.
pub(crate) const MAX_CARD_MARKDOWN_BYTES: usize = 28 * 1024;

/// Stable CardKit v1 element ID for the live progress status banner.
pub(crate) const PROGRESS_STATUS_ELEMENT_ID: &str = "progress_status";

/// Stable CardKit v1 element ID for the live streaming assistant preview body.
pub(crate) const ASSISTANT_BODY_ELEMENT_ID: &str = "assistant_body";

const MAX_CARD_FIELD_CHARS: usize = 2_000;
const MAX_PROGRESS_PREVIEW_BYTES: usize = 24 * 1024;
const MAX_PROGRESS_TOOL_LINES: usize = 5;

/// Uploaded outbound Feishu image ready to embed inside a Schema 2.0 card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EmbeddedCardImage {
    pub img_key: String,
    pub alt: String,
}

#[derive(Debug, Clone)]
struct OpenFence {
    marker: char,
    count: usize,
    open_line: String,
    close_line: String,
}

/// Splits Markdown text into UTF-8 and fenced-code-block safe chunks, each `<= max_bytes`.
pub(crate) fn split_markdown_chunks(body: &str, max_bytes: usize) -> Vec<String> {
    let max_bytes = max_bytes.max(1);
    if body.len() <= max_bytes {
        return vec![body.to_owned()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut open_fence: Option<OpenFence> = None;
    let mut current_has_fence_body = false;
    // Byte offset in `current` where `\n<open_line>` was appended after preceding prose.
    let mut fence_open_offset: Option<usize> = None;

    for raw_line in body.split('\n') {
        let line = raw_line.trim_end_matches('\r');

        // 1. Opening a fenced code block while outside any fence.
        if open_fence.is_none()
            && let Some(mut new_fence) = parse_opening_fence(line)
        {
            let close_len = new_fence.close_line.len();
            // Reserve space for `\n` + max UTF-8 scalar (4 bytes) + `\n` + closing fence so the
            // first code line can always place at least one multi-byte character without overflow.
            let min_body_and_close = 1 + 4 + 1 + close_len;

            if let Some(max_open_len) = max_bytes.checked_sub(min_body_and_close)
                && max_open_len >= close_len
            {
                if new_fence.open_line.len() > max_open_len {
                    let trimmed_open = new_fence.open_line.trim_start();
                    new_fence.open_line =
                        truncate_utf8_prefix_exact(trimmed_open, max_open_len).to_owned();
                }

                let min_fence_block_bytes = new_fence.open_line.len() + min_body_and_close;
                if !current.is_empty() && current.len() + 1 + min_fence_block_bytes > max_bytes {
                    chunks.push(std::mem::take(&mut current));
                }

                if !current.is_empty() {
                    fence_open_offset = Some(current.len());
                    current.push('\n');
                } else {
                    fence_open_offset = None;
                }
                current.push_str(&new_fence.open_line);
                open_fence = Some(new_fence);
                current_has_fence_body = false;
                continue;
            }
            // Pathological tiny `max_bytes` smaller than minimal balanced fence overhead:
            // fall through to plain UTF-8 splitting without entering an unclosable fence state.
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
        }

        // 2. Closing a currently open fenced code block.
        if let Some(ref fence) = open_fence
            && is_closing_fence(line, fence)
        {
            let sep = usize::from(!current.is_empty());
            if current.len() + sep + line.len() <= max_bytes {
                if !current.is_empty() {
                    current.push('\n');
                }
                current.push_str(line);
            } else {
                // Closing fence line was longer than minimal `close_line` (e.g. extra backticks/spaces);
                // close cleanly using the reserved minimal `close_line` so chunk stays <= max_bytes.
                if !current.is_empty() && current.len() + 1 + fence.close_line.len() <= max_bytes {
                    current.push('\n');
                    current.push_str(&fence.close_line);
                }
                chunks.push(std::mem::take(&mut current));
            }
            open_fence = None;
            current_has_fence_body = false;
            fence_open_offset = None;
            continue;
        }

        // 3. Regular line (inside or outside a fenced code block).
        let close_reserve = open_fence
            .as_ref()
            .map_or(0, |fence| 1 + fence.close_line.len());
        let sep = usize::from(!current.is_empty());

        if current.len() + sep + line.len() + close_reserve <= max_bytes {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(line);
            if open_fence.is_some() {
                current_has_fence_body = true;
            }
            continue;
        }

        // If we opened a fence after preceding prose and haven't emitted any fence body line yet,
        // flush the preceding prose first so this code line can start cleanly in the next chunk.
        if let Some(ref fence) = open_fence
            && !current_has_fence_body
            && let Some(prose_len) = fence_open_offset.take()
        {
            chunks.push(current[..prose_len].to_owned());
            current = fence.open_line.clone();
            if current.len() + 1 + line.len() + close_reserve <= max_bytes {
                current.push('\n');
                current.push_str(line);
                current_has_fence_body = true;
                continue;
            }
        } else if !current.is_empty() && (open_fence.is_none() || current_has_fence_body) {
            // Flush accumulated chunk first if it has real content.
            flush_chunk(
                &mut chunks,
                &mut current,
                &open_fence,
                &mut current_has_fence_body,
            );
            fence_open_offset = None;
            let sep_after = usize::from(!current.is_empty());
            if current.len() + sep_after + line.len() + close_reserve <= max_bytes {
                if !current.is_empty() {
                    current.push('\n');
                }
                current.push_str(line);
                if open_fence.is_some() {
                    current_has_fence_body = true;
                }
                continue;
            }
        }

        // 4. Single line exceeds chunk budget: split along UTF-8 boundaries (preferring whitespace).
        let mut offset = 0usize;
        while offset < line.len() {
            let rem = &line[offset..];
            let first_char_len = rem.chars().next().map_or(0, char::len_utf8);
            let sep_now = usize::from(!current.is_empty());
            let active_close_reserve = open_fence
                .as_ref()
                .map_or(0, |fence| 1 + fence.close_line.len());
            let overhead = current.len() + sep_now + active_close_reserve;

            if overhead + first_char_len > max_bytes {
                if let Some(ref fence) = open_fence
                    && !current_has_fence_body
                    && let Some(prose_len) = fence_open_offset.take()
                {
                    chunks.push(current[..prose_len].to_owned());
                    current = fence.open_line.clone();
                    continue;
                }
                if !current.is_empty() && (open_fence.is_none() || current_has_fence_body) {
                    flush_chunk(
                        &mut chunks,
                        &mut current,
                        &open_fence,
                        &mut current_has_fence_body,
                    );
                    fence_open_offset = None;
                    continue;
                }
                if !current.is_empty() || open_fence.is_some() {
                    // Unrecoverable tiny `max_bytes`: discard unclosable opener instead of emitting
                    // an unbalanced fence or overflowing `max_bytes`.
                    current.clear();
                    open_fence = None;
                    current_has_fence_body = false;
                    fence_open_offset = None;
                    continue;
                }
            }

            let avail = max_bytes.saturating_sub(overhead);
            let piece = split_utf8_prefix_prefer_whitespace(rem, avail);
            if piece.is_empty() {
                break;
            }

            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(piece);
            if open_fence.is_some() {
                current_has_fence_body = true;
            }
            offset += piece.len();

            if offset < line.len() {
                if open_fence.is_some() {
                    flush_chunk(
                        &mut chunks,
                        &mut current,
                        &open_fence,
                        &mut current_has_fence_body,
                    );
                    fence_open_offset = None;
                } else {
                    chunks.push(std::mem::take(&mut current));
                }
            }
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    } else if chunks.is_empty() {
        chunks.push(String::new());
    }

    chunks
}

fn flush_chunk(
    chunks: &mut Vec<String>,
    current: &mut String,
    open_fence: &Option<OpenFence>,
    current_has_fence_body: &mut bool,
) {
    if current.is_empty() {
        return;
    }
    if let Some(fence) = open_fence {
        if !*current_has_fence_body {
            return;
        }
        current.push('\n');
        current.push_str(&fence.close_line);
        chunks.push(std::mem::take(current));
        current.push_str(&fence.open_line);
        *current_has_fence_body = false;
    } else {
        chunks.push(std::mem::take(current));
    }
}

fn parse_opening_fence(line: &str) -> Option<OpenFence> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &line[leading_spaces..];
    let marker = rest.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let count = rest.chars().take_while(|&c| c == marker).count();
    if count < 3 {
        return None;
    }
    let info = &rest[count..];
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some(OpenFence {
        marker,
        count,
        open_line: line.to_owned(),
        close_line: marker.to_string().repeat(count),
    })
}

fn is_closing_fence(line: &str, open: &OpenFence) -> bool {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &line[leading_spaces..];
    let count = rest.chars().take_while(|&c| c == open.marker).count();
    count >= open.count && rest[count..].chars().all(|c| c == ' ' || c == '\t')
}

fn truncate_utf8_prefix_exact(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn split_utf8_prefix_prefer_whitespace(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut hard_end = max_bytes.min(s.len());
    while hard_end > 0 && !s.is_char_boundary(hard_end) {
        hard_end -= 1;
    }
    if hard_end == 0 {
        let first_len = s.chars().next().map_or(0, char::len_utf8);
        return &s[..first_len];
    }
    let candidate = &s[..hard_end];
    if let Some((idx, ch)) = candidate
        .char_indices()
        .rev()
        .find(|(idx, ch)| *idx >= hard_end / 2 && ch.is_whitespace())
    {
        let end = idx + ch.len_utf8();
        if end > 0 && end <= hard_end {
            return &s[..end];
        }
    }
    candidate
}

/// Builds a Schema 2.0 streaming (or terminal) live progress card for CardKit v1 / PATCH updates.
pub(crate) fn build_streaming_progress_card_json(
    target: &LiveProgressTarget,
    view: &RunProgressView,
    streaming_mode: bool,
) -> Value {
    let terminal = is_terminal_progress_stage(view.stage);
    let effective_streaming = streaming_mode && !terminal;
    let (template, stage_header_title) = progress_stage_header(view.stage);
    let header_title = if effective_streaming {
        "🤖 Pi 处理中…"
    } else {
        stage_header_title
    };

    let mut config = Map::new();
    config.insert("wide_screen_mode".to_owned(), json!(true));
    config.insert("update_multi".to_owned(), json!(true));
    config.insert("streaming_mode".to_owned(), json!(effective_streaming));
    if effective_streaming {
        config.insert(
            "streaming_config".to_owned(),
            json!({
                "print_frequency_ms": { "default": 50 },
                "print_step": { "default": 4 },
                "print_strategy": "fast"
            }),
        );
    }

    let mut elements = vec![
        json!({
            "tag": "markdown",
            "element_id": PROGRESS_STATUS_ELEMENT_ID,
            "content": format_progress_status_markdown(view),
        }),
        json!({
            "tag": "markdown",
            "element_id": ASSISTANT_BODY_ELEMENT_ID,
            "content": format_progress_body_markdown(view),
        }),
    ];

    if !terminal {
        elements.push(json!({ "tag": "hr" }));
        elements.push(json!({
            "tag": "button",
            "name": "interrupt_btn",
            "type": "danger",
            "size": "small",
            "text": {
                "tag": "plain_text",
                "content": "⏹ 中断"
            },
            "behaviors": [
                {
                    "type": "callback",
                    "value": build_interrupt_callback_value(&target.thread)
                }
            ]
        }));
    }

    json!({
        "schema": "2.0",
        "config": Value::Object(config),
        "header": {
            "template": template,
            "title": {
                "tag": "plain_text",
                "content": header_title
            }
        },
        "body": {
            "elements": elements
        }
    })
}

/// Formats the status Markdown for [`PROGRESS_STATUS_ELEMENT_ID`].
pub(crate) fn format_progress_status_markdown(view: &RunProgressView) -> String {
    let (_, stage_label) = progress_stage_header(view.stage);
    let mut lines = Vec::new();

    if let Some(headline) = view
        .headline
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "**{stage_label}** · {}",
            truncate_chars(headline, 240)
        ));
    } else {
        lines.push(format!("**{stage_label}**"));
    }

    let mut meta = Vec::new();
    if view.elapsed_ms > 0 {
        let secs = view.elapsed_ms as f64 / 1_000.0;
        meta.push(format!("耗时 {secs:.1}s"));
    }
    if view.total_tokens > 0 {
        meta.push(format!("Tokens {}", view.total_tokens));
    }
    if !meta.is_empty() {
        lines.push(meta.join(" · "));
    }

    let recent_tools: Vec<String> = view
        .recent_tool_cards
        .iter()
        .rev()
        .take(MAX_PROGRESS_TOOL_LINES)
        .rev()
        .filter_map(format_tool_card_summary)
        .collect();
    if !recent_tools.is_empty() {
        for tool_line in recent_tools {
            lines.push(format!("- {tool_line}"));
        }
    }

    lines.join("\n")
}

/// Formats the assistant preview Markdown for [`ASSISTANT_BODY_ELEMENT_ID`].
pub(crate) fn format_progress_body_markdown(view: &RunProgressView) -> String {
    match view
        .assistant_preview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(preview) => truncate_utf8_bytes(preview, MAX_PROGRESS_PREVIEW_BYTES),
        None => match view.stage {
            RunProgressStage::AwaitingApproval => "_等待审批确认后继续执行…_".to_owned(),
            RunProgressStage::Completed => "_已完成。_".to_owned(),
            RunProgressStage::Failed => "_运行出现错误。_".to_owned(),
            RunProgressStage::Interrupted => "_任务已中断。_".to_owned(),
            _ => "_正在处理中…_".to_owned(),
        },
    }
}

/// Builds a Schema 2.0 final reply / alert / digest card with optional embedded `img` elements.
pub(crate) fn build_final_reply_card_json(
    delivery: &OutboundDelivery,
    body_chunk: &str,
    images: &[EmbeddedCardImage],
) -> Value {
    let mut elements = Vec::with_capacity(1 + images.len() + 1);
    let content = if body_chunk.is_empty() && !images.is_empty() {
        " "
    } else {
        body_chunk
    };
    elements.push(json!({
        "tag": "markdown",
        "content": content
    }));

    for image in images {
        elements.push(json!({
            "tag": "img",
            "img_key": image.img_key,
            "alt": {
                "tag": "plain_text",
                "content": truncate_chars(image.alt.trim(), 120)
            },
            "scale_type": "fit_horizontal"
        }));
    }

    if let Some(workspace) = delivery
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("`workspace: {}`", truncate_chars(workspace, 160))
        }));
    }

    let mut card = Map::new();
    card.insert("schema".to_owned(), json!("2.0"));
    card.insert(
        "config".to_owned(),
        json!({
            "wide_screen_mode": true,
            "update_multi": true
        }),
    );

    if let Some((template, header_title)) =
        outbound_level_header(delivery.level, delivery.title.as_deref())
    {
        card.insert(
            "header".to_owned(),
            json!({
                "template": template,
                "title": {
                    "tag": "plain_text",
                    "content": header_title
                }
            }),
        );
    }

    card.insert("body".to_owned(), json!({ "elements": elements }));
    Value::Object(card)
}

/// Builds a Schema 2.0 continuation card for overflow chunks (`part_index >= 2`).
pub(crate) fn build_continuation_card_json(
    level: OutboundLevel,
    title: Option<&str>,
    body_chunk: &str,
    part_index: usize,
    total_parts: usize,
) -> Value {
    let template = outbound_level_template(level);
    let header_title = match title.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => format!("{} ({part_index}/{total_parts})", truncate_chars(t, 120)),
        None => format!("续上文 ({part_index}/{total_parts})"),
    };

    json!({
        "schema": "2.0",
        "config": {
            "wide_screen_mode": true,
            "update_multi": true
        },
        "header": {
            "template": template,
            "title": {
                "tag": "plain_text",
                "content": header_title
            }
        },
        "body": {
            "elements": [
                {
                    "tag": "markdown",
                    "content": body_chunk
                }
            ]
        }
    })
}

/// Builds a Schema 2.0 interactive approval card with Approve, Reject, and an embedded revise form.
pub(crate) fn build_approval_card_json(delivery: &OutboundDelivery, body_chunk: &str) -> Value {
    let approval_id = delivery
        .approval_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            delivery.actions.iter().find_map(|btn| {
                btn.approval_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        })
        .unwrap_or(delivery.delivery_id.as_str());

    let title = delivery
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("⚠️ 需要审批");

    let approve_label =
        find_action_label(&delivery.actions, |a| matches!(a, ApprovalAction::Approve))
            .unwrap_or("✅ 批准执行");
    let approve_session_label: Option<String> = find_action_label(&delivery.actions, |a| {
        matches!(a, ApprovalAction::ApproveForSession)
    })
    .map(|raw| {
        if let Some(rule) = raw.strip_prefix("Always Allow:") {
            let trimmed = rule.trim();
            if trimmed.is_empty() {
                "📌 记住规则".to_owned()
            } else {
                format!("📌 记住: {}", truncate_chars(trimmed, 24))
            }
        } else if raw.eq_ignore_ascii_case("Allow Tool (Session)") {
            "📌 记住规则".to_owned()
        } else {
            raw.to_owned()
        }
    });
    let reject_label = find_action_label(&delivery.actions, |a| {
        matches!(a, ApprovalAction::Reject { .. })
    })
    .unwrap_or("❌ 拒绝");

    let summary = delivery
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let approve_value =
        build_approval_callback_value(approval_id, "approve", &delivery.target, summary);
    let approve_session_value = approve_session_label.as_ref().map(|_| {
        build_approval_callback_value(approval_id, "approve_session", &delivery.target, summary)
    });
    let reject_value =
        build_approval_callback_value(approval_id, "reject", &delivery.target, summary);
    let revise_value =
        build_approval_callback_value(approval_id, "revise", &delivery.target, summary);

    let mut action_columns = vec![json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "elements": [
            {
                "tag": "button",
                "name": "approve_btn",
                "type": "primary",
                "width": "fill",
                "text": {
                    "tag": "plain_text",
                    "content": approve_label
                },
                "behaviors": [
                    {
                        "type": "callback",
                        "value": approve_value
                    }
                ]
            }
        ]
    })];
    if let (Some(label), Some(value)) = (approve_session_label, approve_session_value) {
        action_columns.push(json!({
            "tag": "column",
            "width": "weighted",
            "weight": 1,
            "elements": [
                {
                    "tag": "button",
                    "name": "approve_session_btn",
                    "type": "default",
                    "width": "fill",
                    "text": {
                        "tag": "plain_text",
                        "content": label
                    },
                    "behaviors": [
                        {
                            "type": "callback",
                            "value": value
                        }
                    ]
                }
            ]
        }));
    }
    action_columns.push(json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "elements": [
            {
                "tag": "button",
                "name": "reject_btn",
                "type": "danger",
                "width": "fill",
                "text": {
                    "tag": "plain_text",
                    "content": reject_label
                },
                "behaviors": [
                    {
                        "type": "callback",
                        "value": reject_value
                    }
                ]
            }
        ]
    }));

    json!({
        "schema": "2.0",
        "config": {
            "wide_screen_mode": true,
            "update_multi": true
        },
        "header": {
            "template": "orange",
            "title": {
                "tag": "plain_text",
                "content": truncate_chars(title, 160)
            }
        },
        "body": {
            "elements": [
                {
                    "tag": "markdown",
                    "content": body_chunk
                },
                {
                    "tag": "hr"
                },
                {
                    "tag": "column_set",
                    "flex_mode": "none",
                    "horizontal_spacing": "small",
                    "columns": action_columns
                },
                {
                    "tag": "form",
                    "name": "revise_form",
                    "direction": "vertical",
                    "elements": [
                        {
                            "tag": "input",
                            "name": "revise_instruction",
                            "width": "fill",
                            "required": true,
                            "placeholder": {
                                "tag": "plain_text",
                                "content": "输入修改意见（如：先跑 dry-run）…"
                            }
                        },
                        {
                            "tag": "button",
                            "name": "submit_revise",
                            "type": "default",
                            "form_action_type": "submit",
                            "text": {
                                "tag": "plain_text",
                                "content": "✏️ 提交修改意见"
                            },
                            "behaviors": [
                                {
                                    "type": "callback",
                                    "value": revise_value
                                }
                            ]
                        }
                    ]
                }
            ]
        }
    })
}

/// Builds a terminal Schema 2.0 Feishu approval card with zero interactive buttons/forms so
/// synchronous `card.action.trigger` callbacks immediately lock resolved approval cards.
pub(crate) fn build_locked_approval_card_json(
    approval_id: &str,
    action: &ApprovalAction,
    actor_id: &str,
    summary: Option<&str>,
) -> Value {
    let (template, header_title, status_line, extra_detail) = match action {
        ApprovalAction::Approve => ("green", "✅ 审批已批准", "已批准执行", None),
        ApprovalAction::ApproveForSession => (
            "green",
            "✅ 审批已批准（已记住规则）",
            "已批准执行，规则已保存至 settings.json",
            None,
        ),
        ApprovalAction::Reject { reason } => (
            "red",
            "❌ 审批已拒绝",
            "已拒绝执行",
            reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|r| format!("**拒绝原因：** {}", truncate_chars(r, MAX_CARD_FIELD_CHARS))),
        ),
        ApprovalAction::Revise { instruction } => (
            "blue",
            "✏️ 已提交修改意见",
            "已要求按修改意见重新规划",
            Some(format!(
                "**修改意见：** {}",
                truncate_chars(instruction.trim(), MAX_CARD_FIELD_CHARS)
            )),
        ),
    };

    let mut lines = Vec::new();
    lines.push(format!("**状态：** {status_line}"));
    lines.push(format!("**审批单号：** `{approval_id}`"));
    lines.push(format!("**操作人：** `{actor_id}`"));
    if let Some(summary) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!(
            "**摘要：** {}",
            truncate_chars(summary, MAX_CARD_FIELD_CHARS)
        ));
    }
    if let Some(detail) = extra_detail {
        lines.push(detail);
    }

    json!({
        "schema": "2.0",
        "config": {
            "wide_screen_mode": true,
            "update_multi": true
        },
        "header": {
            "template": template,
            "title": {
                "tag": "plain_text",
                "content": header_title
            }
        },
        "body": {
            "elements": [
                {
                    "tag": "markdown",
                    "content": lines.join("\n")
                }
            ]
        }
    })
}

pub(crate) fn is_terminal_progress_stage(stage: RunProgressStage) -> bool {
    matches!(
        stage,
        RunProgressStage::AwaitingApproval
            | RunProgressStage::Completed
            | RunProgressStage::Failed
            | RunProgressStage::Interrupted
    )
}

fn progress_stage_header(stage: RunProgressStage) -> (&'static str, &'static str) {
    match stage {
        RunProgressStage::Starting => ("blue", "🚀 启动中…"),
        RunProgressStage::Thinking => ("blue", "🤔 思考中…"),
        RunProgressStage::StreamingResponse => ("blue", "✍️ 生成回复中…"),
        RunProgressStage::ExecutingTools => ("wathet", "🛠️ 执行工具中…"),
        RunProgressStage::AwaitingApproval => ("orange", "⏸ 等待审批"),
        RunProgressStage::Completed => ("green", "✅ 处理完成"),
        RunProgressStage::Failed => ("red", "❌ 运行失败"),
        RunProgressStage::Interrupted => ("grey", "⏹ 已中断"),
    }
}

fn outbound_level_template(level: OutboundLevel) -> &'static str {
    match level {
        OutboundLevel::DirectReply | OutboundLevel::Progress => "blue",
        OutboundLevel::Urgent => "red",
        OutboundLevel::ApprovalRequest => "orange",
        OutboundLevel::Digest => "turquoise",
    }
}

fn outbound_level_header(
    level: OutboundLevel,
    title: Option<&str>,
) -> Option<(&'static str, String)> {
    let trimmed = title.map(str::trim).filter(|s| !s.is_empty());
    let template = outbound_level_template(level);
    match (level, trimmed) {
        (_, Some(t)) => Some((template, truncate_chars(t, 160))),
        (OutboundLevel::DirectReply, None) => None,
        (OutboundLevel::Urgent, None) => Some((template, "🚨 重要告警".to_owned())),
        (OutboundLevel::ApprovalRequest, None) => Some((template, "⚠️ 需要审批".to_owned())),
        (OutboundLevel::Digest, None) => Some((template, "📋 摘要汇总".to_owned())),
        (OutboundLevel::Progress, None) => Some((template, "⏳ 执行进度".to_owned())),
    }
}

fn build_approval_callback_value(
    approval_id: &str,
    decision: &str,
    thread: &ThreadKey,
    summary: Option<&str>,
) -> Value {
    let mut map = Map::new();
    map.insert("kind".to_owned(), json!("approval"));
    map.insert("approval_id".to_owned(), json!(approval_id));
    map.insert("decision".to_owned(), json!(decision));
    insert_thread_fields(&mut map, thread);
    if let Some(summary) = summary {
        map.insert("summary".to_owned(), json!(truncate_chars(summary, 200)));
    }
    Value::Object(map)
}

fn build_interrupt_callback_value(thread: &ThreadKey) -> Value {
    let mut map = Map::new();
    map.insert("kind".to_owned(), json!("interrupt"));
    insert_thread_fields(&mut map, thread);
    Value::Object(map)
}

fn insert_thread_fields(map: &mut Map<String, Value>, thread: &ThreadKey) {
    map.insert("channel_id".to_owned(), json!(thread.channel_id));
    map.insert("conversation_id".to_owned(), json!(thread.conversation_id));
    if let Some(ref thread_id) = thread.thread_id
        && !thread_id.trim().is_empty()
    {
        map.insert("thread_id".to_owned(), json!(thread_id));
    }
}

fn find_action_label(
    actions: &[OutboundActionButton],
    pred: impl Fn(&ApprovalAction) -> bool,
) -> Option<&str> {
    actions.iter().find_map(|btn| {
        let action = btn.action.as_ref()?;
        pred(action)
            .then(|| btn.label.trim())
            .filter(|label| !label.is_empty())
    })
}

fn format_tool_card_summary(card: &Presentation) -> Option<String> {
    let mut text = String::new();
    for span in &card.header.spans {
        text.push_str(&span.text);
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| truncate_chars(trimmed, 160))
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let ellipsis = "…";
    let budget = max_bytes.saturating_sub(ellipsis.len());
    let mut end = budget.min(raw.len());
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ellipsis}", &raw[..end])
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use pi_plugin::channel::{
        ApprovalAction, ChannelRuntimeContext, InboundEnvelope, InboundKind, InboxAdmitError,
        InboxReceipt, InboxSink, LiveProgressTarget, OutboundActionButton, OutboundButtonStyle,
        OutboundDelivery, OutboundLevel, RunProgressStage, RunProgressView, ThreadKey,
    };
    use serde_json::{Value, json};
    use tokio::sync::Mutex;

    use super::*;
    use crate::FeishuOptions;
    use crate::attachments::FeishuAttachmentStore;
    use crate::auth::FeishuAuthClient;
    use crate::inbound::FeishuInboundRouter;
    use crate::ws_proto::MESSAGE_TYPE_CARD;

    #[derive(Default)]
    struct CaptureInbox {
        items: Mutex<Vec<InboundEnvelope>>,
    }

    impl InboxSink for CaptureInbox {
        fn admit<'life0, 'async_trait>(
            &'life0 self,
            envelope: InboundEnvelope,
        ) -> Pin<
            Box<dyn Future<Output = Result<InboxReceipt, InboxAdmitError>> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.items.lock().await.push(envelope);
                Ok(InboxReceipt::accepted("rcpt-card-roundtrip"))
            })
        }
    }

    fn collect_elements_by_tag<'a>(node: &'a Value, tag: &str, out: &mut Vec<&'a Value>) {
        match node {
            Value::Object(map) => {
                if map.get("tag").and_then(Value::as_str) == Some(tag) {
                    out.push(node);
                }
                for value in map.values() {
                    collect_elements_by_tag(value, tag, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_elements_by_tag(item, tag, out);
                }
            }
            _ => {}
        }
    }

    fn button_callback_value(button: &Value) -> Option<&Value> {
        button
            .get("behaviors")
            .and_then(Value::as_array)
            .and_then(|behaviors| {
                behaviors.iter().find_map(|b| {
                    (b.get("type").and_then(Value::as_str) == Some("callback"))
                        .then(|| b.get("value"))
                        .flatten()
                })
            })
            .or_else(|| button.get("value"))
    }

    fn assert_balanced_fences(chunk: &str) {
        let mut open: Option<(char, usize)> = None;
        for raw_line in chunk.lines() {
            let trimmed = raw_line.trim_start_matches(' ');
            if let Some((ch, count)) = open {
                let run = trimmed.chars().take_while(|&c| c == ch).count();
                if run >= count && trimmed[run..].trim().is_empty() {
                    open = None;
                }
            } else if let Some(first) = trimmed.chars().next()
                && (first == '`' || first == '~')
            {
                let run = trimmed.chars().take_while(|&c| c == first).count();
                if run >= 3 && (first == '~' || !trimmed[run..].contains('`')) {
                    open = Some((first, run));
                }
            }
        }
        assert!(
            open.is_none(),
            "chunk ended with unclosed code fence {open:?}:\n{chunk}"
        );
    }

    #[test]
    fn split_markdown_chunks_respects_28kb_utf8_and_fenced_code_blocks() {
        // 1. Multi-byte CJK prose + fenced Rust code block exceeding 28KB.
        let mut doc = String::new();
        for i in 0..120 {
            doc.push_str(&format!(
                "第 {i} 段：这是一段包含中文字符与表情 🚀 的系统诊断说明，用来验证 UTF-8 多字节边界切分不会被截断。\n\n"
            ));
        }
        doc.push_str("```rust\n");
        for i in 0..700 {
            doc.push_str(&format!(
                "fn check_step_{i:04}() -> &'static str {{ \"步骤 {i}：验证围栏代码块跨分片平衡 ✅\" }}\n"
            ));
        }
        doc.push_str("```\n\n");
        for i in 0..40 {
            doc.push_str(&format!("收尾总结段落 {i}：所有检查均已记录。\n"));
        }

        assert!(
            doc.len() > MAX_CARD_MARKDOWN_BYTES * 2,
            "test fixture should exceed 2x 28KB, got {} bytes",
            doc.len()
        );

        let chunks = split_markdown_chunks(&doc, MAX_CARD_MARKDOWN_BYTES);
        assert!(
            chunks.len() >= 3,
            "expected at least 3 chunks, got {}",
            chunks.len()
        );

        let mut rust_fence_openings = 0usize;
        for (idx, chunk) in chunks.iter().enumerate() {
            assert!(!chunk.is_empty(), "chunk {idx} must not be empty");
            assert!(
                chunk.len() <= MAX_CARD_MARKDOWN_BYTES,
                "chunk {idx} exceeded 28KB limit: {} > {}",
                chunk.len(),
                MAX_CARD_MARKDOWN_BYTES
            );
            assert_balanced_fences(chunk);
            if chunk.contains("```rust") {
                rust_fence_openings += 1;
            }
        }
        assert!(
            rust_fence_openings >= 2,
            "fenced rust code block crossing chunk boundary must reopen with ```rust in next chunk"
        );
        assert!(chunks.first().unwrap().contains("第 0 段"));
        assert!(chunks.last().unwrap().contains("收尾总结段落 39"));

        // 2. Pathological single line without whitespace containing multi-byte CJK + emoji > 28KB.
        let giant_cjk_line = "汉🚀".repeat(6_000); // 7 bytes * 6000 = 42,000 bytes, zero spaces/newlines
        let cjk_chunks = split_markdown_chunks(&giant_cjk_line, MAX_CARD_MARKDOWN_BYTES);
        assert!(cjk_chunks.len() >= 2);
        for chunk in &cjk_chunks {
            assert!(chunk.len() <= MAX_CARD_MARKDOWN_BYTES);
        }
        assert_eq!(cjk_chunks.concat(), giant_cjk_line);

        // 3. Pathological single huge line inside a tilde code fence (~~~python).
        let fenced_huge_line = format!("~~~python\n{}\n~~~", "变量值_".repeat(5_000));
        let tilde_chunks = split_markdown_chunks(&fenced_huge_line, MAX_CARD_MARKDOWN_BYTES);
        assert!(tilde_chunks.len() >= 2);
        for chunk in &tilde_chunks {
            assert!(chunk.len() <= MAX_CARD_MARKDOWN_BYTES);
            assert_balanced_fences(chunk);
            assert!(chunk.starts_with("~~~python\n"));
        }
    }

    #[test]
    fn split_markdown_chunks_never_overflows_or_leaves_unclosed_fences_at_exact_boundaries() {
        // 1. Prose + fence right at 28KB boundary with 4-byte emoji first char.
        let cases = vec![
            (
                "emoji-at-28658",
                format!("{}\n```rust\n🚀hello\n```", "a".repeat(28_658)),
                MAX_CARD_MARKDOWN_BYTES,
            ),
            (
                "emoji-and-more-at-28658",
                format!("{}\n```rust\n🚀\n```\nmore", "a".repeat(28_658)),
                MAX_CARD_MARKDOWN_BYTES,
            ),
            (
                "cjk-at-28657",
                format!("{}\n```rust\n中文\n```", "a".repeat(28_657)),
                MAX_CARD_MARKDOWN_BYTES,
            ),
            (
                "cjk-at-28658",
                format!("{}\n```rust\n中文\n```", "a".repeat(28_658)),
                MAX_CARD_MARKDOWN_BYTES,
            ),
            (
                "prose-then-80-byte-code-line-near-boundary",
                format!(
                    "{}\n```rust\n{}\n```",
                    "a".repeat(28_650),
                    "let value = compute_something_meaningful_without_splitting(); // 80 bytes approx!!"
                ),
                MAX_CARD_MARKDOWN_BYTES,
            ),
            (
                "long-info-string-small-budget",
                format!("```{}\nhello 🚀 world\n```", "lang".repeat(25)),
                40,
            ),
            (
                "tiny-budget-multibyte-fence",
                format!("```rust\n{}\n```", "🚀中文abc".repeat(8)),
                24,
            ),
        ];

        for (label, doc, limit) in cases {
            let chunks = split_markdown_chunks(&doc, limit);
            assert!(!chunks.is_empty(), "[{label}] must produce chunks");
            for (idx, chunk) in chunks.iter().enumerate() {
                assert!(
                    chunk.len() <= limit,
                    "[{label}] chunk {idx} exceeded limit: {} > {limit}\nchunk: {chunk:?}",
                    chunk.len()
                );
                assert_balanced_fences(chunk);
            }
        }

        // Specifically verify prose + 80-byte code line flushes prose first so the 80-byte code line stays intact!
        let code_line =
            "let value = compute_something_meaningful_without_splitting(); // 80 bytes approx!!";
        let doc = format!("{}\n```rust\n{code_line}\n```", "a".repeat(28_650));
        let chunks = split_markdown_chunks(&doc, MAX_CARD_MARKDOWN_BYTES);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "a".repeat(28_650));
        assert!(
            chunks[1].contains(code_line),
            "80-byte code line should stay intact in chunk 2, got: {:?}",
            chunks[1]
        );
    }

    #[tokio::test]
    async fn approval_card_includes_approve_reject_and_revise_form_with_structured_callback_values()
    {
        let thread = ThreadKey::thread("feishu", "oc_grp_42", "om_root_99");
        let delivery = OutboundDelivery::new(
            "del-appr-1",
            thread.clone(),
            OutboundLevel::ApprovalRequest,
            "**Approval Required** (`appr-77`)\n\n- **Tool**: `bash`\n- **Reason**: Run migration",
        )
        .with_title("Approval required: bash")
        .with_approval_id("appr-77")
        .with_actions(vec![
            OutboundActionButton {
                id: "approve:appr-77".to_owned(),
                label: "Approve".to_owned(),
                style: OutboundButtonStyle::Primary,
                approval_id: Some("appr-77".to_owned()),
                action: Some(ApprovalAction::Approve),
            },
            OutboundActionButton {
                id: "reject:appr-77".to_owned(),
                label: "Reject".to_owned(),
                style: OutboundButtonStyle::Danger,
                approval_id: Some("appr-77".to_owned()),
                action: Some(ApprovalAction::Reject { reason: None }),
            },
        ]);

        let card = build_approval_card_json(&delivery, &delivery.body);
        assert_eq!(card["schema"], "2.0");
        assert_eq!(card["config"]["update_multi"], true);

        let mut buttons = Vec::new();
        collect_elements_by_tag(&card, "button", &mut buttons);
        let mut forms = Vec::new();
        collect_elements_by_tag(&card, "form", &mut forms);
        assert_eq!(
            forms.len(),
            1,
            "approval card must embed a revise form: {card}"
        );

        let mut inputs = Vec::new();
        collect_elements_by_tag(forms[0], "input", &mut inputs);
        assert!(
            inputs
                .iter()
                .any(|inp| inp.get("name").and_then(Value::as_str) == Some("revise_instruction")),
            "revise form must include input named `revise_instruction`: {card}"
        );

        let mut form_buttons = Vec::new();
        collect_elements_by_tag(forms[0], "button", &mut form_buttons);
        let submit_btn = form_buttons
            .iter()
            .find(|btn| btn.get("form_action_type").and_then(Value::as_str) == Some("submit"))
            .expect("revise form must contain a button with form_action_type=submit");

        let approve_val = buttons
            .iter()
            .filter_map(|btn| button_callback_value(btn))
            .find(|val| val["decision"] == "approve")
            .expect("approval card must have Approve button callback value");
        let reject_val = buttons
            .iter()
            .filter_map(|btn| button_callback_value(btn))
            .find(|val| val["decision"] == "reject")
            .expect("approval card must have Reject button callback value");
        let revise_val = button_callback_value(submit_btn)
            .expect("revise form submit button must carry callback value");

        for (expected_decision, val) in [
            ("approve", approve_val),
            ("reject", reject_val),
            ("revise", revise_val),
        ] {
            assert_eq!(val["kind"], "approval");
            assert_eq!(val["approval_id"], "appr-77");
            assert_eq!(val["decision"], expected_decision);
            assert_eq!(val["channel_id"], "feishu");
            assert_eq!(val["conversation_id"], "oc_grp_42");
            assert_eq!(val["thread_id"], "om_root_99");
        }

        // Round-trip every generated button value through FeishuInboundRouter::handle_ws_data_frame!
        let options = FeishuOptions {
            domain: "http://127.0.0.1:9".to_owned(),
            app_id: "cli_roundtrip".to_owned(),
            app_secret: Some("sec_roundtrip".to_owned()),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        let store = FeishuAttachmentStore::from_options(&options);
        let router = FeishuInboundRouter::new(options, auth, store);
        let inbox = Arc::new(CaptureInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        let cases = vec![
            ("ev_rt_approve", approve_val.clone(), Value::Null),
            ("ev_rt_reject", reject_val.clone(), Value::Null),
            (
                "ev_rt_revise",
                revise_val.clone(),
                json!({ "revise_instruction": "Run dry-run first" }),
            ),
        ];

        for (event_id, value, form_value) in cases {
            let mut action = json!({ "tag": "button", "value": value });
            if !form_value.is_null() {
                action["form_value"] = form_value;
            }
            let raw = serde_json::to_vec(&json!({
                "schema": "2.0",
                "header": { "event_id": event_id, "event_type": "card.action.trigger" },
                "event": {
                    "operator": { "open_id": "ou_owner_1" },
                    "action": action,
                    "context": { "open_message_id": "om_card_1", "open_chat_id": "oc_grp_42" }
                }
            }))
            .unwrap();

            let outcome = router
                .handle_ws_data_frame(MESSAGE_TYPE_CARD, &raw, &runtime)
                .await;
            let data = outcome.data_json.expect("sync card response");
            assert_eq!(
                data["toast"]["type"], "success",
                "card callback for {event_id} must round-trip cleanly: {data}"
            );
            assert_eq!(data["card"]["data"]["schema"], "2.0");
        }

        let admitted = inbox.items.lock().await;
        assert_eq!(admitted.len(), 3);
        assert_eq!(admitted[0].thread, thread);
        assert_eq!(
            admitted[0].kind,
            InboundKind::ApprovalDecision {
                approval_id: "appr-77".to_owned(),
                decision: ApprovalAction::Approve,
                actor_id: "ou_owner_1".to_owned(),
            }
        );
        assert_eq!(
            admitted[1].kind,
            InboundKind::ApprovalDecision {
                approval_id: "appr-77".to_owned(),
                decision: ApprovalAction::Reject { reason: None },
                actor_id: "ou_owner_1".to_owned(),
            }
        );
        assert_eq!(
            admitted[2].kind,
            InboundKind::ApprovalDecision {
                approval_id: "appr-77".to_owned(),
                decision: ApprovalAction::Revise {
                    instruction: "Run dry-run first".to_owned()
                },
                actor_id: "ou_owner_1".to_owned(),
            }
        );

        // Verify a 2-button delivery (e.g. `bash`) does NOT render `approve_session`.
        assert!(
            buttons
                .iter()
                .filter_map(|btn| button_callback_value(btn))
                .all(|val| val["decision"] != "approve_session"),
            "2-button approval delivery must not emit approve_session button"
        );
    }

    #[tokio::test]
    async fn approval_card_renders_session_wide_button_when_offered_and_roundtrips_callback() {
        let thread = ThreadKey::new("feishu", "oc_dm_session_btn");
        let delivery = OutboundDelivery::new(
            "del-appr-sess",
            thread.clone(),
            OutboundLevel::ApprovalRequest,
            "**Approval Required** (`appr-88`)\n\n- **Tool**: `spawn_agent`",
        )
        .with_title("Approval required: spawn_agent")
        .with_approval_id("appr-88")
        .with_actions(vec![
            OutboundActionButton {
                id: "approve:appr-88".to_owned(),
                label: "Approve".to_owned(),
                style: OutboundButtonStyle::Primary,
                approval_id: Some("appr-88".to_owned()),
                action: Some(ApprovalAction::Approve),
            },
            OutboundActionButton {
                id: "approve-session:appr-88".to_owned(),
                label: "Always Allow: SpawnAgent(scout)".to_owned(),
                style: OutboundButtonStyle::Secondary,
                approval_id: Some("appr-88".to_owned()),
                action: Some(ApprovalAction::ApproveForSession),
            },
            OutboundActionButton {
                id: "reject:appr-88".to_owned(),
                label: "Reject".to_owned(),
                style: OutboundButtonStyle::Danger,
                approval_id: Some("appr-88".to_owned()),
                action: Some(ApprovalAction::Reject { reason: None }),
            },
        ]);

        let card = build_approval_card_json(&delivery, &delivery.body);
        let mut buttons = Vec::new();
        collect_elements_by_tag(&card, "button", &mut buttons);
        let session_btn = buttons
            .iter()
            .find(|btn| {
                button_callback_value(btn).and_then(|v| v.get("decision").and_then(Value::as_str))
                    == Some("approve_session")
            })
            .expect("3-button approval card must render approve_session button");
        assert_eq!(session_btn["text"]["content"], "📌 记住: SpawnAgent(scout)");

        let session_val = button_callback_value(session_btn).unwrap().clone();
        let options = FeishuOptions {
            domain: "http://127.0.0.1:9".to_owned(),
            app_id: "cli_roundtrip".to_owned(),
            app_secret: Some("sec_roundtrip".to_owned()),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).unwrap();
        let store = FeishuAttachmentStore::from_options(&options);
        let router = FeishuInboundRouter::new(options, auth, store);
        let inbox = Arc::new(CaptureInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        let raw = serde_json::to_vec(&json!({
            "schema": "2.0",
            "header": { "event_id": "ev_rt_sess_88", "event_type": "card.action.trigger" },
            "event": {
                "operator": { "open_id": "ou_owner_1" },
                "action": { "tag": "button", "value": session_val },
                "context": { "open_message_id": "om_card_88", "open_chat_id": "oc_dm_session_btn" }
            }
        }))
        .unwrap();

        let outcome = router
            .handle_ws_data_frame(MESSAGE_TYPE_CARD, &raw, &runtime)
            .await;
        let data = outcome.data_json.expect("sync card response");
        assert_eq!(data["toast"]["type"], "success");
        assert!(
            data["card"]["data"]["header"]["title"]["content"]
                .as_str()
                .unwrap_or_default()
                .contains("已记住规则")
        );

        let admitted = inbox.items.lock().await;
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted[0].kind,
            InboundKind::ApprovalDecision {
                approval_id: "appr-88".to_owned(),
                decision: ApprovalAction::ApproveForSession,
                actor_id: "ou_owner_1".to_owned(),
            }
        );
    }

    #[test]
    fn streaming_progress_card_and_final_reply_card_embed_images_and_toggle_stop_button() {
        let target = LiveProgressTarget {
            thread: ThreadKey::thread("feishu", "oc_chat_1", "om_root_1"),
            external_message_id: Some("om_user_1".to_owned()),
            run_id: "run-1".to_owned(),
        };
        let running_view = RunProgressView {
            stage: RunProgressStage::StreamingResponse,
            headline: Some("Drafting reply".to_owned()),
            assistant_preview: Some("Hello world".to_owned()),
            elapsed_ms: 1_200,
            total_tokens: 345,
            interrupt_action_id: Some("run-1".to_owned()),
            ..RunProgressView::default()
        };

        let live_card = build_streaming_progress_card_json(&target, &running_view, true);
        assert_eq!(live_card["schema"], "2.0");
        assert_eq!(live_card["config"]["streaming_mode"], true);
        assert_eq!(live_card["config"]["update_multi"], true);

        let mut live_buttons = Vec::new();
        collect_elements_by_tag(&live_card, "button", &mut live_buttons);
        assert_eq!(
            live_buttons.len(),
            1,
            "running progress card must include Stop button"
        );
        let interrupt_val =
            button_callback_value(live_buttons[0]).expect("interrupt callback value");
        assert_eq!(interrupt_val["kind"], "interrupt");
        assert_eq!(interrupt_val["channel_id"], "feishu");
        assert_eq!(interrupt_val["conversation_id"], "oc_chat_1");
        assert_eq!(interrupt_val["thread_id"], "om_root_1");

        let mut terminal_view = running_view;
        terminal_view.stage = RunProgressStage::Completed;
        let done_card = build_streaming_progress_card_json(&target, &terminal_view, false);
        assert_eq!(done_card["config"]["streaming_mode"], false);
        let mut done_buttons = Vec::new();
        collect_elements_by_tag(&done_card, "button", &mut done_buttons);
        assert!(
            done_buttons.is_empty(),
            "terminal progress card must omit Stop button"
        );

        let delivery = OutboundDelivery::new(
            "del-final-1",
            target.thread,
            OutboundLevel::DirectReply,
            "All tests pass.",
        );
        let images = vec![EmbeddedCardImage {
            img_key: "img_v3_chart_1".to_owned(),
            alt: "chart.png".to_owned(),
        }];
        let final_card = build_final_reply_card_json(&delivery, &delivery.body, &images);
        assert_eq!(final_card["schema"], "2.0");
        assert_eq!(final_card["config"]["update_multi"], true);
        let mut imgs = Vec::new();
        collect_elements_by_tag(&final_card, "img", &mut imgs);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0]["img_key"], "img_v3_chart_1");
    }
}
