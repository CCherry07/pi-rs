//! Reusable `legacy/pi` `DynamicBorder`, fuzzy search bar, and themed selector rows.
//!
//! Ported from `legacy/pi/packages/coding-agent/src/modes/interactive/components/{dynamic-border,model-selector,session-selector,settings-selector,tree-selector}.ts`.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::super::theme::{BgToken, FgToken, Theme};
use super::super::transcript::truncate_end;

/// Full-width horizontal `─` border line styled with the given theme token.
pub(in crate::tui) fn dynamic_border_line(
    width: u16,
    token: FgToken,
    theme: &Theme,
) -> Line<'static> {
    Line::from(Span::styled(
        "─".repeat(usize::from(width.max(1))),
        theme.fg(token),
    ))
}

/// Single-line `> query` fuzzy search input bar with reversed block cursor or dim placeholder.
pub(in crate::tui) fn search_input_line(
    query: &str,
    placeholder: &str,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let prefix = "> ";
    let avail = width.saturating_sub(3);
    if query.is_empty() {
        Line::from(vec![
            Span::styled(prefix, theme.fg(FgToken::Accent)),
            Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
            Span::styled(
                truncate_end(placeholder, avail.saturating_sub(1)),
                theme.fg(FgToken::Dim),
            ),
        ])
    } else {
        let shown = truncate_end(query, avail.saturating_sub(1));
        Line::from(vec![
            Span::styled(prefix, theme.fg(FgToken::Accent)),
            Span::styled(shown, theme.fg(FgToken::Text)),
            Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
        ])
    }
}

/// Arrow-style selector row (`→ ` in `Accent` + optional `✓ ` current marker),
/// used by `/model`, `/settings`, `/theme`, `/thinking`, `/scoped-models`, `/trust`, `/login`.
pub(in crate::tui) fn arrow_select_row(
    selected: bool,
    current_marker: Option<&str>,
    label: &str,
    secondary: &str,
    primary_width: usize,
    total_width: usize,
    theme: &Theme,
) -> Line<'static> {
    let accent = theme.fg(FgToken::Accent);
    let text = theme.fg(FgToken::Text);
    let muted = theme.fg(FgToken::Muted);
    let prefix = if selected { "→ " } else { "  " };
    let marker = current_marker.unwrap_or("");
    let marker_w = UnicodeWidthStr::width(marker);
    let label_budget = primary_width.saturating_sub(marker_w).max(1);
    let shown_label = truncate_end(label, label_budget);
    let pad = primary_width.saturating_sub(marker_w + UnicodeWidthStr::width(shown_label.as_str()));
    let desc_budget = total_width.saturating_sub(2 + primary_width + 2);
    let shown_secondary = truncate_end(secondary, desc_budget);

    let mut spans = vec![Span::styled(prefix, if selected { accent } else { text })];
    if !marker.is_empty() {
        spans.push(Span::styled(
            marker.to_string(),
            if selected {
                accent
            } else {
                theme.fg(FgToken::Success)
            },
        ));
    }
    spans.push(Span::styled(
        format!("{shown_label}{}", " ".repeat(pad)),
        if selected { accent } else { text },
    ));
    if !shown_secondary.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            shown_secondary,
            if selected { accent } else { muted },
        ));
    }
    Line::from(spans)
}

/// Chevron + full-row `SelectedBg` highlight row, used by `/resume` and `/tree`.
pub(in crate::tui) fn chevron_highlight_row(
    selected: bool,
    mut body: Vec<Span<'static>>,
    total_width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut spans = Vec::with_capacity(body.len() + 2);
    if selected {
        spans.push(Span::styled(
            "› ",
            theme.fg(FgToken::Accent).add_modifier(Modifier::BOLD),
        ));
        for span in &mut body {
            span.style = span.style.add_modifier(Modifier::BOLD);
        }
    } else {
        spans.push(Span::raw("  "));
    }
    spans.extend(body);

    let used: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    if used < total_width {
        spans.push(Span::raw(" ".repeat(total_width - used)));
    }
    let mut line = Line::from(spans);
    if selected && let Some(bg) = theme.bg_color(BgToken::SelectedBg) {
        line = line.style(Style::default().bg(bg));
    }
    line
}

/// Renders `  ({selected}/{total})` scroll counter when total exceeds viewport.
pub(in crate::tui) fn scroll_counter_line(
    selected: usize,
    total: usize,
    theme: &Theme,
) -> Line<'static> {
    Line::from(Span::styled(
        format!("  ({}/{})", selected.saturating_add(1).min(total), total),
        theme.fg(FgToken::Muted),
    ))
}

/// Renders component-specific keybinding hints (`Dim` key + `Muted` label, ` · ` separator).
pub(in crate::tui) fn key_hints_line(hints: &[(&str, &str)], theme: &Theme) -> Line<'static> {
    let dim = theme.fg(FgToken::Dim);
    let muted = theme.fg(FgToken::Muted);
    let mut spans = vec![Span::raw(" ")];
    for (idx, (key, desc)) in hints.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", muted));
        }
        spans.push(Span::styled((*key).to_string(), dim));
        spans.push(Span::styled(format!(" {desc}"), muted));
    }
    Line::from(spans)
}

/// Computes centered scroll window `(start, end)` for `total` items in `max_visible` rows.
pub(in crate::tui) fn centered_window(
    selected: usize,
    total: usize,
    max_visible: usize,
) -> (usize, usize) {
    if total == 0 || max_visible == 0 {
        return (0, 0);
    }
    let visible = max_visible.min(total);
    let start = selected
        .saturating_sub(visible / 2)
        .min(total.saturating_sub(visible));
    (start, (start + visible).min(total))
}

/// Fuzzy + exact `"phrase"` + `re:<regex>` matcher matching `legacy/pi` selectors.
pub(in crate::tui) fn selector_query_matches(haystack: &str, raw_query: &str) -> bool {
    let query = raw_query.trim();
    if query.is_empty() {
        return true;
    }
    if let Some(pattern) = query.strip_prefix("re:") {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return true;
        }
        // Lightweight regex-like case-insensitive substring/wildcard check without adding a crate:
        // supports `^`, `$`, `.*`, `.+`, and `|` alternations cleanly.
        return simple_regex_match(haystack, pattern);
    }
    let hay_lower = haystack.to_ascii_lowercase();
    let mut rest = query;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        if let Some(after_quote) = rest.strip_prefix('"') {
            if let Some(end_quote) = after_quote.find('"') {
                let phrase = &after_quote[..end_quote];
                if !hay_lower.contains(&phrase.to_ascii_lowercase()) {
                    return false;
                }
                rest = &after_quote[end_quote + 1..];
                continue;
            }
            return hay_lower.contains(&after_quote.to_ascii_lowercase());
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        rest = &rest[end..];
        let tok_lower = token.to_ascii_lowercase();
        if !hay_lower.contains(&tok_lower) && !subsequence_match(&hay_lower, &tok_lower) {
            return false;
        }
    }
    true
}

fn subsequence_match(haystack: &str, needle: &str) -> bool {
    let mut chars = needle.chars().peekable();
    for ch in haystack.chars() {
        if chars.peek() == Some(&ch) {
            chars.next();
            if chars.peek().is_none() {
                return true;
            }
        }
    }
    chars.peek().is_none()
}

fn simple_regex_match(haystack: &str, pattern: &str) -> bool {
    let hay = haystack.to_ascii_lowercase();
    pattern.split('|').any(|alt| {
        let anchored_start = alt.starts_with('^');
        let anchored_end = alt.ends_with('$');
        let core = alt.trim_start_matches('^').trim_end_matches('$');
        let parts: Vec<String> = core
            .split(".*")
            .flat_map(|s| s.split(".+"))
            .map(|p| p.to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return true;
        }
        if anchored_start && !hay.starts_with(&parts[0]) {
            return false;
        }
        if anchored_end && !hay.ends_with(parts.last().map(String::as_str).unwrap_or("")) {
            return false;
        }
        let mut cursor = 0usize;
        for part in &parts {
            let Some(pos) = hay[cursor..].find(part.as_str()) else {
                return false;
            };
            cursor += pos + part.len();
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_query_supports_fuzzy_quoted_phrases_and_regex() {
        assert!(selector_query_matches("anthropic/claude-sonnet-4", "cson4"));
        assert!(selector_query_matches(
            "Fix login dialog bug",
            "\"login dialog\""
        ));
        assert!(!selector_query_matches(
            "Fix login bug dialog",
            "\"login dialog\""
        ));
        assert!(selector_query_matches("gpt-5.6-sol", "re:^gpt.*sol$"));
        assert!(!selector_query_matches("claude-4", "re:^gpt.*sol$"));
    }
}
