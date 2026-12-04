//! Colored diff and word-level intra-line change highlighting.
//!
//! Ported 1:1 from `legacy/pi/packages/coding-agent/src/modes/interactive/components/diff.ts`.

#![allow(dead_code)]

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use similar::ChangeTag;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme::{FgToken, Theme};

const MAX_PAIRED_HUNK_LINES: usize = 4;
const MIN_PAIR_SIMILARITY_PERCENT: usize = 45;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedDiffLine<'a> {
    prefix: char,
    line_num: &'a str,
    content: &'a str,
}

/// Parse diff line of form `"+123 content"`, `"-123 content"`, `" 123 content"`, or `"     ..."`.
fn parse_diff_line(line: &str) -> Option<ParsedDiffLine<'_>> {
    let mut chars = line.chars();
    let prefix = chars.next()?;
    if !matches!(prefix, '+' | '-' | ' ') {
        return None;
    }
    let rest = &line[prefix.len_utf8()..];
    let bytes = rest.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() && bytes[idx] == b' ' {
        idx += 1;
    }
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        idx += 1;
    }
    if idx >= bytes.len() || bytes[idx] != b' ' {
        return None;
    }
    Some(ParsedDiffLine {
        prefix,
        line_num: &rest[..idx],
        content: &rest[idx + 1..],
    })
}

pub(crate) fn replace_tabs(text: &str) -> String {
    text.replace('\t', "   ")
}

/// Tokenize into identifier/word runs, whitespace runs, and individual punctuation characters,
/// matching `jsdiff`'s `diffWords` boundary rules without extra feature flags.
fn split_diff_tokens(input: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut iter = input.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        let end = if ch.is_alphanumeric() || ch == '_' {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if next_ch.is_alphanumeric() || next_ch == '_' {
                    end = next_idx + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            end
        } else if ch.is_whitespace() {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if next_ch.is_whitespace() {
                    end = next_idx + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            end
        } else {
            start + ch.len_utf8()
        };
        tokens.push(&input[start..end]);
    }
    tokens
}

/// Compute word-level diff and render with `Modifier::REVERSED` (`inverse`) on changed tokens.
/// Separates common leading indentation first so an insertion cannot swallow leading whitespace.
fn render_intra_line_diff(
    old_content: &str,
    new_content: &str,
    removed_style: Style,
    added_style: Style,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let mut common_indent_bytes = 0usize;
    for (old_ch, new_ch) in old_content.chars().zip(new_content.chars()) {
        if old_ch == new_ch && old_ch.is_whitespace() {
            common_indent_bytes += old_ch.len_utf8();
        } else {
            break;
        }
    }

    let common_indent = &old_content[..common_indent_bytes];
    let old_rest = &old_content[common_indent_bytes..];
    let new_rest = &new_content[common_indent_bytes..];

    let mut removed_spans = Vec::new();
    let mut added_spans = Vec::new();
    if !common_indent.is_empty() {
        removed_spans.push(Span::styled(common_indent.to_string(), removed_style));
        added_spans.push(Span::styled(common_indent.to_string(), added_style));
    }

    let old_tokens = split_diff_tokens(old_rest);
    let new_tokens = split_diff_tokens(new_rest);
    let word_diff = similar::TextDiff::from_slices(&old_tokens, &new_tokens);
    let mut is_first_removed = true;
    let mut is_first_added = true;
    let removed_inv = removed_style.add_modifier(Modifier::REVERSED);
    let added_inv = added_style.add_modifier(Modifier::REVERSED);

    for change in word_diff.iter_all_changes() {
        let value = change.value();
        match change.tag() {
            ChangeTag::Delete => {
                let mut rest = value;
                if is_first_removed {
                    let ws_len: usize = rest
                        .chars()
                        .take_while(|ch| ch.is_whitespace())
                        .map(char::len_utf8)
                        .sum();
                    if ws_len > 0 {
                        removed_spans.push(Span::styled(rest[..ws_len].to_string(), removed_style));
                        rest = &rest[ws_len..];
                    }
                    is_first_removed = false;
                }
                if !rest.is_empty() {
                    removed_spans.push(Span::styled(rest.to_string(), removed_inv));
                }
            }
            ChangeTag::Insert => {
                let mut rest = value;
                if is_first_added {
                    let ws_len: usize = rest
                        .chars()
                        .take_while(|ch| ch.is_whitespace())
                        .map(char::len_utf8)
                        .sum();
                    if ws_len > 0 {
                        added_spans.push(Span::styled(rest[..ws_len].to_string(), added_style));
                        rest = &rest[ws_len..];
                    }
                    is_first_added = false;
                }
                if !rest.is_empty() {
                    added_spans.push(Span::styled(rest.to_string(), added_inv));
                }
            }
            ChangeTag::Equal => {
                if !value.is_empty() {
                    removed_spans.push(Span::styled(value.to_string(), removed_style));
                    added_spans.push(Span::styled(value.to_string(), added_style));
                }
            }
        }
    }

    (removed_spans, added_spans)
}

fn with_pad(pad_prefix: &str, mut spans: Vec<Span<'static>>) -> Line<'static> {
    if !pad_prefix.is_empty() {
        spans.insert(0, Span::raw(pad_prefix.to_string()));
    }
    Line::from(spans)
}

fn lines_are_similar_for_pairing(old_text: &str, new_text: &str) -> bool {
    let old_trimmed = old_text.trim();
    let new_trimmed = new_text.trim();
    if old_trimmed.is_empty() || new_trimmed.is_empty() {
        return false;
    }
    let old_non_ws: usize = old_trimmed.chars().filter(|ch| !ch.is_whitespace()).count();
    let new_non_ws: usize = new_trimmed.chars().filter(|ch| !ch.is_whitespace()).count();
    let denom = old_non_ws.max(new_non_ws);
    if denom == 0 {
        return false;
    }
    let old_tokens = split_diff_tokens(old_trimmed);
    let new_tokens = split_diff_tokens(new_trimmed);
    let diff = similar::TextDiff::from_slices(&old_tokens, &new_tokens);
    let equal_non_ws: usize = diff
        .iter_all_changes()
        .filter(|change| change.tag() == ChangeTag::Equal)
        .flat_map(|change| change.value().chars())
        .filter(|ch| !ch.is_whitespace())
        .count();
    (equal_non_ws * 100) / denom >= MIN_PAIR_SIMILARITY_PERCENT
}

fn should_pair_hunk_lines(removed_block: &[(&str, &str)], added_block: &[(&str, &str)]) -> bool {
    if removed_block.len() != added_block.len() || removed_block.is_empty() {
        return false;
    }
    if removed_block.len() == 1 {
        return true;
    }
    removed_block.len() <= MAX_PAIRED_HUNK_LINES
        && removed_block
            .iter()
            .zip(added_block.iter())
            .all(|((_, rem), (_, add))| lines_are_similar_for_pairing(rem, add))
}

fn wrap_diff_row(
    pad_prefix: &str,
    gutter_span: Span<'static>,
    content_spans: Vec<Span<'static>>,
    continuation_style: Style,
    max_width: Option<u16>,
) -> Vec<Line<'static>> {
    let Some(width) = max_width.map(usize::from) else {
        let mut spans = Vec::with_capacity(content_spans.len() + 2);
        spans.push(gutter_span);
        spans.extend(content_spans);
        return vec![with_pad(pad_prefix, spans)];
    };

    let pad_cols = UnicodeWidthStr::width(pad_prefix);
    let gutter_cols = UnicodeWidthStr::width(gutter_span.content.as_ref());
    let indent_cols = pad_cols.saturating_add(gutter_cols);
    let content_cols: usize = content_spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();

    if indent_cols.saturating_add(content_cols) <= width || width <= indent_cols.saturating_add(4) {
        let mut spans = Vec::with_capacity(content_spans.len() + 2);
        spans.push(gutter_span);
        spans.extend(content_spans);
        return vec![with_pad(pad_prefix, spans)];
    }

    let continuation_gutter = " ".repeat(gutter_cols);
    let mut rows = Vec::new();
    let mut current_spans = Vec::new();
    if !pad_prefix.is_empty() {
        current_spans.push(Span::raw(pad_prefix.to_string()));
    }
    current_spans.push(gutter_span);
    let mut col = indent_cols;

    for span in content_spans {
        let style = span.style;
        let mut run = String::new();
        for ch in span.content.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if col > indent_cols && col.saturating_add(ch_width) > width {
                if !run.is_empty() {
                    current_spans.push(Span::styled(std::mem::take(&mut run), style));
                }
                rows.push(Line::from(std::mem::take(&mut current_spans)));
                if !pad_prefix.is_empty() {
                    current_spans.push(Span::raw(pad_prefix.to_string()));
                }
                current_spans.push(Span::styled(
                    continuation_gutter.clone(),
                    continuation_style,
                ));
                col = indent_cols;
            }
            run.push(ch);
            col = col.saturating_add(ch_width);
        }
        if !run.is_empty() {
            current_spans.push(Span::styled(run, style));
        }
    }

    if !current_spans.is_empty() {
        rows.push(Line::from(current_spans));
    }
    rows
}

/// Render a Pi diff string into styled Ratatui lines (`pad_prefix` prepended to every line).
pub(crate) fn render_diff_lines(
    diff_text: &str,
    theme: &Theme,
    pad_prefix: &str,
) -> Vec<Line<'static>> {
    render_diff_lines_with_width(diff_text, theme, pad_prefix, None)
}

/// Render a Pi diff string into styled Ratatui lines, optionally soft-wrapping long lines with
/// hanging gutter indentation so `+`/`-` prefixes and line numbers stay aligned.
pub(crate) fn render_diff_lines_with_width(
    diff_text: &str,
    theme: &Theme,
    pad_prefix: &str,
    max_width: Option<u16>,
) -> Vec<Line<'static>> {
    let raw_lines = diff_text.split('\n').collect::<Vec<_>>();
    let mut out = Vec::new();
    let context_style = theme.fg(FgToken::ToolDiffContext);
    let removed_style = theme.fg(FgToken::ToolDiffRemoved);
    let added_style = theme.fg(FgToken::ToolDiffAdded);

    let mut i = 0usize;
    while i < raw_lines.len() {
        let line = raw_lines[i];
        let Some(parsed) = parse_diff_line(line) else {
            out.push(with_pad(
                pad_prefix,
                vec![Span::styled(replace_tabs(line), context_style)],
            ));
            i += 1;
            continue;
        };

        if parsed.prefix == '-' {
            let mut removed_block = Vec::new();
            while i < raw_lines.len() {
                let Some(p) = parse_diff_line(raw_lines[i]) else {
                    break;
                };
                if p.prefix != '-' {
                    break;
                }
                removed_block.push((p.line_num, p.content));
                i += 1;
            }
            let mut added_block = Vec::new();
            while i < raw_lines.len() {
                let Some(p) = parse_diff_line(raw_lines[i]) else {
                    break;
                };
                if p.prefix != '+' {
                    break;
                }
                added_block.push((p.line_num, p.content));
                i += 1;
            }

            if should_pair_hunk_lines(&removed_block, &added_block) {
                let mut paired_added = Vec::with_capacity(added_block.len());
                for ((rem_num, rem_text), (add_num, add_text)) in
                    removed_block.into_iter().zip(added_block)
                {
                    let (rem_content_spans, add_content_spans) = render_intra_line_diff(
                        &replace_tabs(rem_text),
                        &replace_tabs(add_text),
                        removed_style,
                        added_style,
                    );
                    out.extend(wrap_diff_row(
                        pad_prefix,
                        Span::styled(format!("-{rem_num} "), removed_style),
                        rem_content_spans,
                        removed_style,
                        max_width,
                    ));
                    paired_added.push((add_num, add_content_spans));
                }
                for (add_num, add_content_spans) in paired_added {
                    out.extend(wrap_diff_row(
                        pad_prefix,
                        Span::styled(format!("+{add_num} "), added_style),
                        add_content_spans,
                        added_style,
                        max_width,
                    ));
                }
            } else {
                for (rem_num, rem_text) in removed_block {
                    out.extend(wrap_diff_row(
                        pad_prefix,
                        Span::styled(format!("-{rem_num} "), removed_style),
                        vec![Span::styled(replace_tabs(rem_text), removed_style)],
                        removed_style,
                        max_width,
                    ));
                }
                for (add_num, add_text) in added_block {
                    out.extend(wrap_diff_row(
                        pad_prefix,
                        Span::styled(format!("+{add_num} "), added_style),
                        vec![Span::styled(replace_tabs(add_text), added_style)],
                        added_style,
                        max_width,
                    ));
                }
            }
        } else if parsed.prefix == '+' {
            out.extend(wrap_diff_row(
                pad_prefix,
                Span::styled(format!("+{} ", parsed.line_num), added_style),
                vec![Span::styled(replace_tabs(parsed.content), added_style)],
                added_style,
                max_width,
            ));
            i += 1;
        } else {
            out.extend(wrap_diff_row(
                pad_prefix,
                Span::styled(format!(" {} ", parsed.line_num), context_style),
                vec![Span::styled(replace_tabs(parsed.content), context_style)],
                context_style,
                max_width,
            ));
            i += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_modification_highlights_changed_word_with_inverse_and_keeps_indent() {
        let theme = Theme::builtin_dark();
        let diff = " 1 fn demo() {\n-2     let count = 1;\n+2     let count = 2;\n 3 }";
        let lines = render_diff_lines(diff, &theme, " ");
        assert_eq!(lines.len(), 4);

        // Removed line (-2) and added line (+2) preserve plain common indent "    "
        // and apply REVERSED only to "1" and "2".
        let removed_reversed = lines[1]
            .spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>();
        let added_reversed = lines[2]
            .spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(removed_reversed, vec!["1"]);
        assert_eq!(added_reversed, vec!["2"]);
    }

    #[test]
    fn multi_line_hunk_renders_without_intra_line_pairing() {
        let theme = Theme::builtin_dark();
        let diff = "-1 alpha\n-2 beta\n+1 gamma";
        let lines = render_diff_lines(diff, &theme, "");
        assert_eq!(lines.len(), 3);
        for line in &lines {
            assert!(
                !line
                    .spans
                    .iter()
                    .any(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            );
        }
        assert_eq!(
            lines[0].spans[0].style.fg,
            theme.fg_color(FgToken::ToolDiffRemoved)
        );
        assert_eq!(
            lines[2].spans[0].style.fg,
            theme.fg_color(FgToken::ToolDiffAdded)
        );
    }

    #[test]
    fn balanced_similar_multi_line_hunk_pairs_word_diffs_while_dissimilar_lines_stay_plain() {
        let theme = Theme::builtin_dark();
        let similar_diff = concat!(
            "-10     let width = rect.width;\n",
            "-11     let height = rect.height;\n",
            "+10     let width = area.width;\n",
            "+11     let height = area.height;"
        );
        let lines = render_diff_lines(similar_diff, &theme, " ");
        assert_eq!(lines.len(), 4);
        let reversed_per_line = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
                    .map(|span| span.content.as_ref())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reversed_per_line,
            vec![vec!["rect"], vec!["rect"], vec!["area"], vec!["area"]]
        );

        let unrelated_diff =
            "-1 alpha_one()\n-2 beta_two()\n+1 completely_different\n+2 rewrite_all";
        let unrelated_lines = render_diff_lines(unrelated_diff, &theme, " ");
        assert_eq!(unrelated_lines.len(), 4);
        for line in &unrelated_lines {
            assert!(
                !line
                    .spans
                    .iter()
                    .any(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            );
        }
    }

    #[test]
    fn hanging_indent_wrapping_aligns_continuation_rows_under_code_column() {
        let theme = Theme::builtin_dark();
        let diff = "+12 let greeting = \"hello world from hanging indent diff\";";
        let lines = render_diff_lines_with_width(diff, &theme, " ", Some(28));
        assert!(lines.len() >= 2);
        let first_text = lines[0].to_string();
        let second_text = lines[1].to_string();
        assert!(first_text.starts_with(" +12 "), "{first_text:?}");
        // Continuation row keeps 1-col card pad + 4-col gutter ("+12 ") = 5 leading spaces.
        assert!(second_text.starts_with("     "), "{second_text:?}");
        assert!(!second_text[5..].starts_with(' '), "{second_text:?}");
        for line in &lines {
            assert!(UnicodeWidthStr::width(line.to_string().as_str()) <= 28);
        }
    }
}
