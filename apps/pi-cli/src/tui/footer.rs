//! Two-line (plus optional status row) Pi footer showing `~/cwd (git-branch) • session`,
//! cumulative token/cache/cost/context-% metrics, and right-aligned `(provider) model • thinking`.
//!
//! Ported 1:1 from `legacy/pi/packages/coding-agent/src/modes/interactive/components/footer.ts`.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::Path;

use pi_core::{ModelSpec, Usage};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme::{FgToken, Theme};

/// Format token counts identically to `legacy/pi` `formatTokens`.
pub(crate) fn format_pi_tokens(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        let tenths = (count as f64 / 100.0).round() / 10.0;
        format!("{tenths:.1}k")
    } else if count < 1_000_000 {
        format!("{}k", (count as f64 / 1_000.0).round() as u64)
    } else if count < 10_000_000 {
        let tenths = (count as f64 / 100_000.0).round() / 10.0;
        format!("{tenths:.1}M")
    } else {
        format!("{}M", (count as f64 / 1_000_000.0).round() as u64)
    }
}

pub(crate) fn format_cwd_for_footer(cwd: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return cwd.to_string();
    };
    let home_trimmed = home.trim_end_matches('/');
    if cwd == home_trimmed {
        return "~".to_string();
    }
    if let Some(rest) = cwd.strip_prefix(home_trimmed)
        && rest.starts_with('/')
    {
        return format!("~{rest}");
    }
    cwd.to_string()
}

/// Fast, non-blocking `.git/HEAD` branch resolver (supports standard repos and git worktrees).
pub(crate) fn detect_git_branch(cwd: &Path) -> Option<String> {
    let mut current = Some(cwd);
    while let Some(dir) = current {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return read_head_branch(&dot_git.join("HEAD"));
        }
        if dot_git.is_file()
            && let Ok(pointer) = std::fs::read_to_string(&dot_git)
            && let Some(raw_gitdir) = pointer.trim().strip_prefix("gitdir:")
        {
            let gitdir = raw_gitdir.trim();
            let resolved = if Path::new(gitdir).is_absolute() {
                Path::new(gitdir).to_path_buf()
            } else {
                dir.join(gitdir)
            };
            return read_head_branch(&resolved.join("HEAD"));
        }
        current = dir.parent();
    }
    None
}

fn read_head_branch(head_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(head_path).ok()?;
    let trimmed = raw.trim();
    if let Some(reference) = trimmed.strip_prefix("ref:") {
        let reference = reference.trim();
        let branch = reference
            .strip_prefix("refs/heads/")
            .unwrap_or(reference)
            .trim();
        return (!branch.is_empty()).then(|| branch.to_string());
    }
    if trimmed.len() >= 7 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(trimmed[..7].to_string());
    }
    None
}

pub(crate) fn sanitize_status_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_to_width(text: &str, max_width: usize, ellipsis: &str) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    let ellipsis_w = UnicodeWidthStr::width(ellipsis);
    if max_width <= ellipsis_w {
        return ellipsis.chars().take(max_width).collect();
    }
    let budget = max_width - ellipsis_w;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

pub(crate) struct FooterData<'a> {
    pub(crate) cwd: &'a str,
    pub(crate) git_branch: Option<&'a str>,
    pub(crate) session_name: Option<&'a str>,
    pub(crate) usage: &'a Usage,
    pub(crate) latest_cache_hit_rate: Option<f64>,
    pub(crate) context_tokens: Option<u64>,
    pub(crate) context_window: Option<u64>,
    pub(crate) auto_compact_enabled: bool,
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) thinking: &'a str,
    pub(crate) model_specs: &'a [ModelSpec],
    pub(crate) status: &'a str,
    pub(crate) status_is_error: bool,
    pub(crate) queued_count: usize,
    pub(crate) extension_statuses: &'a [(String, String)],
}

pub(crate) fn footer_line_count(
    has_extension_or_transient_status: bool,
    available_height: u16,
) -> u16 {
    if available_height < 4 {
        return 0;
    }
    if available_height < 6 {
        return 1;
    }
    if has_extension_or_transient_status && available_height >= 8 {
        3
    } else {
        2
    }
}

pub(crate) fn has_transient_status(status: &str, queued_count: usize) -> bool {
    queued_count > 0
        || !matches!(
            status,
            "" | "Ready"
                | "Working..."
                | "Working…"
                | "Agent running… Esc stops"
                | "Compacting context…"
                | "Shell running… Esc cancels"
        )
}

pub(crate) fn render_footer_lines(
    data: &FooterData<'_>,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let width_usize = usize::from(width.max(1));
    let dim_style = theme.fg(FgToken::Dim);

    // Line 1: ~/cwd (branch) • session_name
    let home = std::env::var("HOME").ok();
    let mut pwd = format_cwd_for_footer(data.cwd, home.as_deref());
    if let Some(branch) = data.git_branch.filter(|b| !b.is_empty()) {
        pwd = format!("{pwd} ({branch})");
    }
    if let Some(name) = data.session_name.filter(|n| !n.is_empty()) {
        pwd = format!("{pwd} • {name}");
    }
    let pwd_line = Line::from(Span::styled(
        truncate_to_width(&pwd, width_usize, "..."),
        dim_style,
    ));

    // Line 2: statsLeft + padding + rightSide
    let mut left_prefix_parts = Vec::new();
    if data.usage.input > 0 {
        left_prefix_parts.push(format!("↑{}", format_pi_tokens(data.usage.input)));
    }
    if data.usage.output > 0 {
        left_prefix_parts.push(format!("↓{}", format_pi_tokens(data.usage.output)));
    }
    if data.usage.cache_read > 0 {
        left_prefix_parts.push(format!("R{}", format_pi_tokens(data.usage.cache_read)));
    }
    if data.usage.cache_write > 0 {
        left_prefix_parts.push(format!("W{}", format_pi_tokens(data.usage.cache_write)));
    }
    if (data.usage.cache_read > 0 || data.usage.cache_write > 0)
        && let Some(rate) = data.latest_cache_hit_rate
    {
        left_prefix_parts.push(format!("CH{rate:.1}%"));
    }
    if data.usage.cost.total > 0.0 {
        let sub_suffix = if data.provider == "kimi-coding" {
            " (sub)"
        } else {
            ""
        };
        left_prefix_parts.push(format!("${:.3}{sub_suffix}", data.usage.cost.total));
    }

    let auto_indicator = if data.auto_compact_enabled {
        " (auto)"
    } else {
        ""
    };
    let window = data.context_window.unwrap_or(0);
    let (context_display, context_style) = match (data.context_tokens, window) {
        (Some(tokens), win) if win > 0 => {
            let pct = (tokens as f64 / win as f64) * 100.0;
            let text = format!("{pct:.1}%/{}{auto_indicator}", format_pi_tokens(win));
            let style = if pct > 90.0 {
                theme.fg(FgToken::Error)
            } else if pct > 70.0 {
                theme.fg(FgToken::Warning)
            } else {
                dim_style
            };
            (text, style)
        }
        (None, win) if win > 0 => (
            format!("?/{}{auto_indicator}", format_pi_tokens(win)),
            dim_style,
        ),
        (Some(tokens), _) => (
            format!("{}{auto_indicator}", format_pi_tokens(tokens)),
            dim_style,
        ),
        (None, _) => (format!("?{auto_indicator}"), dim_style),
    };

    let prefix_str = left_prefix_parts.join(" ");
    let full_left_plain = if prefix_str.is_empty() {
        context_display.clone()
    } else {
        format!("{prefix_str} {context_display}")
    };

    // Build right side: [(provider) ]model[ • thinking]
    let active_spec = data
        .model_specs
        .iter()
        .find(|s| s.provider.as_str() == data.provider && s.id.as_str() == data.model);
    let supports_reasoning = active_spec.is_none_or(|s| s.reasoning);
    let model_name = if data.model.is_empty() {
        "no-model"
    } else {
        data.model
    };
    let right_without_provider = if supports_reasoning {
        let level = if data.thinking.is_empty() {
            "off"
        } else {
            data.thinking
        };
        if level == "off" {
            format!("{model_name} • thinking off")
        } else {
            format!("{model_name} • {level}")
        }
    } else {
        model_name.to_string()
    };

    let distinct_providers: BTreeSet<&str> = data
        .model_specs
        .iter()
        .map(|s| s.provider.as_str())
        .collect();
    let left_width = UnicodeWidthStr::width(full_left_plain.as_str());
    let min_padding = 2usize;

    let mut right_side = right_without_provider.clone();
    if distinct_providers.len() > 1 && !data.provider.is_empty() {
        let with_provider = format!("({}) {right_without_provider}", data.provider);
        if left_width + min_padding + UnicodeWidthStr::width(with_provider.as_str()) <= width_usize
        {
            right_side = with_provider;
        }
    }

    let stats_line = if left_width >= width_usize {
        Line::from(Span::styled(
            truncate_to_width(&full_left_plain, width_usize, "..."),
            context_style,
        ))
    } else {
        let right_width = UnicodeWidthStr::width(right_side.as_str());
        let final_right = if left_width + min_padding + right_width <= width_usize {
            right_side
        } else {
            let avail = width_usize.saturating_sub(left_width + min_padding);
            if avail > 0 {
                truncate_to_width(&right_side, avail, "")
            } else {
                String::new()
            }
        };
        let final_right_w = UnicodeWidthStr::width(final_right.as_str());
        let pad_spaces = width_usize.saturating_sub(left_width + final_right_w);
        let mut spans = Vec::new();
        if !prefix_str.is_empty() {
            spans.push(Span::styled(format!("{prefix_str} "), dim_style));
        }
        spans.push(Span::styled(context_display, context_style));
        if pad_spaces > 0 {
            spans.push(Span::styled(" ".repeat(pad_spaces), dim_style));
        }
        if !final_right.is_empty() {
            spans.push(Span::styled(final_right, dim_style));
        }
        Line::from(spans)
    };

    let mut lines = vec![pwd_line, stats_line];

    // Optional Line 3: extension statuses + transient status/queue notice
    let mut status_parts = Vec::new();
    let mut sorted_ext = data.extension_statuses.to_vec();
    sorted_ext.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, text) in sorted_ext {
        let clean = sanitize_status_text(&text);
        if !clean.is_empty() {
            status_parts.push((clean, dim_style));
        }
    }
    if data.queued_count > 0 {
        status_parts.push((
            format!("{} queued", data.queued_count),
            theme.fg(FgToken::Accent),
        ));
    }
    if has_transient_status(data.status, 0) {
        let clean = sanitize_status_text(data.status);
        if !clean.is_empty() {
            let st = if data.status_is_error {
                theme.fg(FgToken::Error)
            } else {
                dim_style
            };
            status_parts.push((clean, st));
        }
    }
    if !status_parts.is_empty() {
        let joined = status_parts
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        let style = if data.status_is_error {
            theme.fg(FgToken::Error)
        } else {
            dim_style
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(&joined, width_usize, "..."),
            style,
        )));
    }

    lines
}

pub(crate) fn draw_pi_footer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    data: &FooterData<'_>,
    theme: &Theme,
) {
    if area.is_empty() {
        return;
    }
    let mut lines = render_footer_lines(data, area.width, theme);
    if area.height == 1 && lines.len() >= 2 {
        // Ultra-short terminal fallback: show stats + model row
        lines = vec![lines.remove(1)];
    } else {
        lines.truncate(usize::from(area.height));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::UsageCost;

    #[test]
    fn pi_footer_formats_pwd_branch_usage_cost_context_threshold_and_model() {
        let theme = Theme::builtin_dark();
        let usage = Usage {
            input: 12_400,
            output: 3_150,
            cache_read: 45_000,
            cache_write: 8_000,
            cache_write_1h: None,
            reasoning: None,
            total_tokens: 68_550,
            cost: UsageCost {
                total_from_provider: None,
                input: 0.01,
                output: 0.02,
                cache_read: 0.005,
                cache_write: 0.007,
                total: 0.042,
            },
        };
        let data = FooterData {
            cwd: "/workspace/pi-rs",
            git_branch: Some("main"),
            session_name: Some("tui-parity"),
            usage: &usage,
            latest_cache_hit_rate: Some(84.9),
            context_tokens: Some(185_000),
            context_window: Some(200_000),
            auto_compact_enabled: true,
            provider: "anthropic",
            model: "claude-sonnet-4-5",
            thinking: "high",
            model_specs: &[],
            status: "Ready",
            status_is_error: false,
            queued_count: 0,
            extension_statuses: &[],
        };

        let lines = render_footer_lines(&data, 120, &theme);
        assert_eq!(lines.len(), 2);
        let row0 = lines[0].to_string();
        let row1 = lines[1].to_string();
        assert!(row0.contains("/workspace/pi-rs (main) • tui-parity"));
        assert!(row1.contains("↑12k"));
        assert!(row1.contains("↓3.2k"));
        assert!(row1.contains("R45k"));
        assert!(row1.contains("W8.0k"));
        assert!(row1.contains("CH84.9%"));
        assert!(row1.contains("$0.042"));
        assert!(row1.contains("92.5%/200k (auto)"));
        assert!(row1.contains("claude-sonnet-4-5 • high"));
        // 92.5% > 90% => error color
        assert!(
            lines[1].spans.iter().any(
                |s| s.content.contains("92.5%") && s.style.fg == theme.fg_color(FgToken::Error)
            )
        );
    }
}
