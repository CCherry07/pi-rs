//! Colored diff and word-level intra-line change highlighting.
//!
//! Ported 1:1 from `legacy/pi/packages/coding-agent/src/modes/interactive/components/diff.ts`.

#![allow(dead_code)]

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use similar::ChangeTag;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::terminal::TerminalAppearance;
use super::theme::{BgToken, FgToken, Theme, color_to_rgb};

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

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2FA1F
    )
}

/// Tokenize into ASCII identifier/number runs, non-CJK word runs, whitespace runs, and individual
/// punctuation/CJK characters so intra-line diffs highlight whole tokens (e.g. `577` vs `578`)
/// without lumping adjacent CJK text and digits into one blob.
fn split_diff_tokens(input: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut iter = input.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        let end = if ch.is_ascii_alphanumeric() || ch == '_' {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if next_ch.is_ascii_alphanumeric() || next_ch == '_' {
                    end = next_idx + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            end
        } else if !ch.is_ascii() && ch.is_alphanumeric() && !is_cjk_char(ch) {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if !next_ch.is_ascii() && next_ch.is_alphanumeric() && !is_cjk_char(next_ch) {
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

    #[test]
    fn split_diff_renders_two_panes_summary_bar_tints_and_anchors_budget() {
        let theme = Theme::builtin_dark();
        let diff = [
            " 1 fn main() {",
            " 2     let a = 1;",
            " 3     let b = 2;",
            "-4     let x = old_value();",
            "+4     let x = new_value();",
            " 5     println!(\"{x}\");",
            " 6 }",
        ]
        .join("\n");
        let lines = render_split_diff(SplitDiffOptions {
            diff: &diff,
            width: 84,
            theme: &theme,
            file_path: Some("src/main.rs"),
            max_lines: Some(3),
            numbered: true,
            show_expand_hint: true,
            expand_hint: "ctrl+o",
            ascii: false,
        })
        .expect("split diff should fit at width 84");

        let rendered: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert!(rendered[0].contains("↳ diff +1 -1 ["), "{}", rendered[0]);
        assert!(
            rendered
                .iter()
                .any(|l| l.contains("old_value") && l.contains("new_value") && l.contains('│')),
            "{rendered:#?}"
        );
        // Changed row carries tinted per-span background fill.
        let changed_line = lines
            .iter()
            .find(|l| l.to_string().contains("old_value"))
            .unwrap();
        assert!(changed_line.spans.iter().any(|s| s.style.bg.is_some()));
        // Budget clips above/below with expand hint.
        assert!(rendered.iter().any(|l| l.contains("more line")));
    }

    #[test]
    fn split_diff_returns_none_below_min_pane_width_and_handles_unnumbered_diffs() {
        let theme = Theme::builtin_dark();
        let narrow = render_split_diff(SplitDiffOptions {
            diff: "-1 old\n+1 new",
            width: 40,
            theme: &theme,
            file_path: None,
            max_lines: None,
            numbered: true,
            show_expand_hint: false,
            expand_hint: "ctrl+o",
            ascii: false,
        });
        assert!(narrow.is_none());

        let unnumbered = render_split_diff(SplitDiffOptions {
            diff: "diff --git a/x.ts b/x.ts\n--- a/x.ts\n+++ b/x.ts\n@@ -1,2 +1,2 @@\n-const a = 1;\n+const a = 2;",
            width: 80,
            theme: &theme,
            file_path: Some("x.ts"),
            max_lines: None,
            numbered: false,
            show_expand_hint: false,
            expand_hint: "ctrl+o",
            ascii: false,
        })
        .expect("unnumbered split diff");
        let text = unnumbered
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("↳ diff +1 -1"), "{text}");
        assert!(!text.contains("diff --git"), "{text}");
        assert!(
            text.contains("const a = 1;") && text.contains("const a = 2;"),
            "{text}"
        );
    }

    fn center_divider_col(line: &Line<'_>) -> Option<usize> {
        let mut col = 0usize;
        for span in &line.spans {
            if span.content.as_ref() == "│ " {
                return Some(col);
            }
            col += UnicodeWidthStr::width(span.content.as_ref());
        }
        None
    }

    #[test]
    fn split_diff_keeps_strict_two_columns_with_intra_pane_word_wrap_and_context_ellipsis() {
        let theme = Theme::builtin_dark();
        // Mirrors the exact Go struct literal & test-count diff shapes where wide rows previously
        // broke out of two-column mode and context lines were hard-clipped without ellipsis.
        let diff = [
            "    ...",
            " 24   {InterfaceID: \"1854386897002632\", Domain: \"onecampaign\", Action: \"a-very-long-context-action\"}",
            "+25   {InterfaceID: \"1882203340909568\", Domain: \"onecampaign\", Action: \"available-combination-get\", Title: \"获取标准项目可用投放策略组合\", Method: \"GET\", Location: \"query\"}",
            " 26   {InterfaceID: \"1853917265501184\", Domain: \"onecampaign\", Action: \"another-long-context-action\"}",
            "    ...",
            "-28   // AD 292 个、代理商 65 个、品牌 4 个、EBP 45 个、千川 171 个。",
            "+28   // AD 293 个、代理商 65 个、品牌 4 个、EBP 45 个、千川 171 个。",
            "-29   if len(Interfaces) != 577 {",
            "+29   if len(Interfaces) != 578 {",
            "-30       t.Fatalf(\"expected 577 interfaces, got %d\", len(Interfaces))",
            "+30       t.Fatalf(\"expected 578 interfaces, got %d\", len(Interfaces))",
            " 31   }",
        ]
        .join("\n");

        let width = 97; // odd width to exercise exact odd-width pane splitting too
        let lines = render_split_diff(SplitDiffOptions {
            diff: &diff,
            width,
            theme: &theme,
            file_path: Some("internal/catalog/catalog_test.go"),
            max_lines: None,
            numbered: true,
            show_expand_hint: false,
            expand_hint: "ctrl+o",
            ascii: false,
        })
        .expect("split diff should render at width 97");

        // Skip summary line (row 0); every diff body row must share exact width & divider column.
        let body = &lines[1..];
        let expected_col = center_divider_col(&body[0]).expect("divider on first row");
        for (idx, line) in body.iter().enumerate() {
            let rendered = line.to_string();
            let row_w = UnicodeWidthStr::width(rendered.as_str());
            assert_eq!(
                row_w, width,
                "row {idx} width mismatch ({row_w} != {width}): {rendered:?}"
            );
            assert_eq!(
                center_divider_col(line),
                Some(expected_col),
                "row {idx} broke center divider alignment: {rendered:?}"
            );
            assert!(
                !rendered.contains('▌'),
                "row {idx} should not render legacy ▌ bar: {rendered:?}"
            );
        }

        let body_text: Vec<String> = body.iter().map(ToString::to_string).collect();
        // Long context lines show ellipsis instead of silent hard clip.
        assert!(
            body_text
                .iter()
                .any(|l| l.contains("1854386897002632") && l.contains('…')),
            "{body_text:#?}"
        );
        // Long changed lines wrap inside their own pane with ↵ end and ↳ continuation markers.
        assert!(
            body_text
                .iter()
                .any(|l| l.contains('↵') && l.contains("1882203340909568")),
            "{body_text:#?}"
        );
        assert!(
            body_text
                .iter()
                .any(|l| l.contains("↳ ") && l.contains("Location:")),
            "expected word-aware wrap keeping `Location:` intact:\n{}",
            body_text.join("\n")
        );
        // Mid-hunk skip renders dotted rules across both panes while leading skip stays subtle.
        assert!(
            body_text[0].contains('…') && !body_text[0].contains('┈'),
            "{}",
            body_text[0]
        );
        assert!(
            body_text.iter().any(|l| l.contains('⋯') && l.contains('┈')),
            "{body_text:#?}"
        );
    }

    #[test]
    fn split_diff_highlights_whole_tokens_multi_edits_cjk_and_preserves_contrast() {
        let theme = Theme::builtin_dark();
        let diff = [
            "-28   // 共292个、代理商 65 个",
            "+28   // 共293个、代理商 65 个",
            "-29   if len(Interfaces) != 577 {",
            "+29   if len(Interfaces) != 578 {",
            "-30   call(alpha, unchanged, beta)",
            "+30   call(gamma, unchanged, delta)",
        ]
        .join("\n");

        let lines = render_split_diff(SplitDiffOptions {
            diff: &diff,
            width: 110,
            theme: &theme,
            file_path: Some("catalog_test.go"),
            max_lines: None,
            numbered: true,
            show_expand_hint: false,
            expand_hint: "ctrl+o",
            ascii: false,
        })
        .expect("split diff");

        let palette = build_split_palette(&theme);
        let added_emph = palette.added_emphasis.expect("dark added emphasis");
        let removed_emph = palette.removed_emphasis.expect("dark removed emphasis");

        let bold_emph_texts = |needle: &str| -> Vec<(String, Style)> {
            let line = lines
                .iter()
                .find(|l| l.to_string().contains(needle))
                .unwrap_or_else(|| panic!("missing line containing {needle}"));
            line.spans
                .iter()
                .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
                .map(|s| (s.content.to_string(), s.style))
                .collect()
        };

        // CJK + digits split cleanly so ONLY `292` and `293` are bold-emphasized.
        let cjk_emph = bold_emph_texts("292");
        assert_eq!(
            cjk_emph.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["292", "293"]
        );

        // Numeric tokens `577` and `578` highlight as full tokens (not just `7`/`8`) and keep
        // WCAG AA (>= 4.5:1) contrast even though Go numbers use green syntax foreground.
        let num_emph = bold_emph_texts("577");
        assert_eq!(
            num_emph.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            vec!["577", "578"]
        );
        assert_eq!(num_emph[0].1.bg, Some(removed_emph.color));
        assert_eq!(num_emph[1].1.bg, Some(added_emph.color));
        let fg_578 = num_emph[1]
            .1
            .fg
            .and_then(color_to_rgb)
            .expect("rgb fg on 578");
        assert!(
            contrast_ratio_rgb(fg_578, added_emph.rgb) >= SPLIT_EMPHASIS_MIN_CONTRAST,
            "578 contrast too low: {:.2}",
            contrast_ratio_rgb(fg_578, added_emph.rgb)
        );

        // Multiple edits on one line produce separate emphasis spans without highlighting `, unchanged, `.
        let multi_emph = bold_emph_texts("alpha");
        assert_eq!(
            multi_emph
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta", "gamma", "delta"]
        );
    }

    #[test]
    fn split_diff_aligns_hunks_by_similarity_and_leaves_pure_inserts_unpaired() {
        let theme = Theme::builtin_dark();
        let diff = [
            " 9 fn demo() {",
            "-10     let count = 1;",
            "+10     // explain count update",
            "+11     let count = 2;",
            " 11 }",
        ]
        .join("\n");

        let lines = render_split_diff(SplitDiffOptions {
            diff: &diff,
            width: 96,
            theme: &theme,
            file_path: Some("src/lib.rs"),
            max_lines: None,
            numbered: true,
            show_expand_hint: false,
            expand_hint: "ctrl+o",
            ascii: false,
        })
        .expect("split diff");

        // Line 9 is right-aligned to match 2-digit line numbers (` 9┊`).
        let row_9 = lines
            .iter()
            .find(|l| l.to_string().contains("fn demo()"))
            .unwrap()
            .to_string();
        assert!(
            row_9.starts_with(" 9┊"),
            "expected right-aligned line 9: {row_9:?}"
        );

        // Purely inserted comment stays on right pane while left pane is empty.
        let comment_row = lines
            .iter()
            .find(|l| l.to_string().contains("// explain count update"))
            .unwrap()
            .to_string();
        let (left_half, right_half) = comment_row.split_once('│').unwrap();
        assert!(
            !left_half.contains("let count"),
            "comment row should not mispair with modified line: {comment_row:?}"
        );
        assert!(right_half.contains("10┊+"));

        // `let count = 1;` and `let count = 2;` align on the same row with `1`/`2` bold-emphasized.
        let pair_row = lines
            .iter()
            .find(|l| l.to_string().contains("let count = 1;"))
            .unwrap();
        assert!(pair_row.to_string().contains("let count = 2;"));
        let emph: Vec<&str> = pair_row
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(emph, vec!["1", "2"]);
    }

    #[test]
    fn split_palette_keeps_pure_crimson_and_emerald_tints_with_legible_contrast() {
        for theme in [Theme::builtin_dark(), Theme::builtin_light()] {
            let p = build_split_palette(&theme);
            let added_bg = p.added_bg.expect("added bg");
            let removed_bg = p.removed_bg.expect("removed bg");
            let added_emph = p.added_emphasis.expect("added emph");
            let removed_emph = p.removed_emphasis.expect("removed emph");
            let text_rgb = theme.fg_token_rgb(FgToken::Text).expect("text rgb");

            // Removed tint must be genuinely reddish (never polluted by green ToolSuccessBg).
            assert!(
                removed_bg.rgb.0 > removed_bg.rgb.1 + 10,
                "removed_bg should lean crimson, got {:?}",
                removed_bg.rgb
            );
            assert!(
                added_bg.rgb.1 > added_bg.rgb.0 + 8,
                "added_bg should lean emerald, got {:?}",
                added_bg.rgb
            );
            assert_ne!(added_bg.rgb, added_emph.rgb);
            assert_ne!(removed_bg.rgb, removed_emph.rgb);

            for (label, bg) in [
                ("added_bg", added_bg),
                ("removed_bg", removed_bg),
                ("added_emph", added_emph),
                ("removed_emph", removed_emph),
            ] {
                let ratio = contrast_ratio_rgb(text_rgb, bg.rgb);
                assert!(
                    ratio >= 4.5,
                    "{:?} {label} contrast with Text too low: {ratio:.2} (fg={text_rgb:?}, bg={:?})",
                    theme.appearance,
                    bg.rgb
                );
            }
        }

        // ANSI-only themes without RGB backgrounds fall back to REVERSED | BOLD emphasis.
        let ansi_theme = Theme::system_ansi(TerminalAppearance::Dark);
        let lines = render_split_diff(SplitDiffOptions {
            diff: "-1 let x = 10;\n+1 let x = 20;",
            width: 80,
            theme: &ansi_theme,
            file_path: Some("a.rs"),
            max_lines: None,
            numbered: true,
            show_expand_hint: false,
            expand_hint: "ctrl+o",
            ascii: false,
        })
        .expect("ansi split diff");
        let changed = lines
            .iter()
            .find(|l| l.to_string().contains("let x = 10;"))
            .unwrap();
        let reversed: Vec<&str> = changed
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(reversed, vec!["10", "20"]);
    }

    #[test]
    fn unified_delta_diff_renders_narrow_tints_wrapping_and_multi_hunk_separator() {
        let theme = Theme::builtin_dark();
        let diff = [
            "diff --git a/demo.go b/demo.go",
            "--- a/demo.go",
            "+++ b/demo.go",
            "@@ -1,2 +1,2 @@",
            "-if len(items) != 577 {",
            "+if len(items) != 578 {",
            "@@ -20,2 +20,2 @@",
            "-return \"short\"",
            "+return \"a very long replacement string that must soft wrap cleanly inside narrow width\"",
        ]
        .join("\n");

        let width = 48;
        let lines = render_unified_diff(SplitDiffOptions {
            diff: &diff,
            width,
            theme: &theme,
            file_path: Some("demo.go"),
            max_lines: None,
            numbered: false,
            show_expand_hint: false,
            expand_hint: "ctrl+o",
            ascii: false,
        })
        .expect("unified delta diff");

        let rendered: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert!(rendered[0].contains("↳ diff +2 -2"), "{}", rendered[0]);
        assert!(rendered.iter().any(|l| l.contains('┈')), "{rendered:#?}");
        assert!(
            rendered.iter().any(|l| l.contains('↵')) && rendered.iter().any(|l| l.contains("↳ ")),
            "{rendered:#?}"
        );
        for (idx, line) in lines[1..].iter().enumerate() {
            let w = UnicodeWidthStr::width(line.to_string().as_str());
            assert_eq!(w, width, "unified row {idx} width {w} != {width}: {line}");
        }
        let line_577 = lines
            .iter()
            .find(|l| l.to_string().contains("577"))
            .unwrap();
        assert!(
            line_577
                .spans
                .iter()
                .any(|s| s.content.as_ref() == "577"
                    && s.style.add_modifier.contains(Modifier::BOLD))
        );
    }
}

// ── Delta-inspired side-by-side and unified diff renderer ───────────────────────────────────────

const SPLIT_MIN_CONTENT_WIDTH: usize = 20;
const SPLIT_TAB: &str = "    ";
/// Minimum character-level similarity for pairing lines across a hunk (`delta --max-line-distance = 0.6`).
const SPLIT_PAIR_MIN_SIMILARITY: f32 = 0.40;
/// Cap per-line wrapped rows while a diff card is collapsed (`max_lines.is_some()`).
/// Expanded diffs (`max_lines.is_none()`) wrap without a per-line cap.
const SPLIT_COLLAPSED_WRAP_MAX_LINES: usize = 6;
/// Bound DP alignment table size on gigantic rewrite hunks to stay sub-millisecond.
const SPLIT_MAX_DP_CELLS: usize = 2048;
/// Cap per-line characters inspected during similarity scoring.
const SPLIT_SIMILARITY_MAX_CHARS: usize = 240;
/// Minimum WCAG contrast ratio for syntax foregrounds over emphasized diff backgrounds.
const SPLIT_EMPHASIS_MIN_CONTRAST: f32 = 4.5;

pub(crate) struct SplitDiffOptions<'a> {
    pub(crate) diff: &'a str,
    pub(crate) width: usize,
    pub(crate) theme: &'a Theme,
    pub(crate) file_path: Option<&'a str>,
    pub(crate) max_lines: Option<usize>,
    pub(crate) numbered: bool,
    pub(crate) show_expand_hint: bool,
    pub(crate) expand_hint: &'a str,
    pub(crate) ascii: bool,
}

#[derive(Clone)]
struct SplitParsedLine {
    prefix: char,
    num: Option<usize>,
    text: String,
    skip: bool,
}

#[derive(Clone)]
struct SplitCell {
    num: Option<usize>,
    text: String,
    changed: bool,
}

enum SplitRow {
    Skip,
    Pair {
        left: Option<SplitCell>,
        right: Option<SplitCell>,
        /// True when `left` and `right` are homologous edits worthy of intra-line word diffing.
        homologous: bool,
    },
}

struct RenderedSplitRow {
    lines: Vec<Line<'static>>,
    changed: bool,
}

#[derive(Clone, Copy)]
struct TintedBg {
    color: Color,
    rgb: (u8, u8, u8),
}

struct SplitPalette {
    added_fg: Style,
    removed_fg: Style,
    context_fg: Style,
    dim_fg: Style,
    border_fg: Style,
    added_bg: Option<TintedBg>,
    removed_bg: Option<TintedBg>,
    added_emphasis: Option<TintedBg>,
    removed_emphasis: Option<TintedBg>,
}

fn mix_rgb(base: (u8, u8, u8), overlay: (u8, u8, u8), alpha: f32) -> (u8, u8, u8) {
    let inv = (1.0 - alpha).clamp(0.0, 1.0);
    let mix = |b: u8, c: u8| -> u8 {
        (f32::from(b) * inv + f32::from(c) * alpha)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (
        mix(base.0, overlay.0),
        mix(base.1, overlay.1),
        mix(base.2, overlay.2),
    )
}

fn relative_luminance((r, g, b): (u8, u8, u8)) -> f32 {
    let channel = |v: u8| {
        let s = f32::from(v) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

fn contrast_ratio_rgb(a: (u8, u8, u8), b: (u8, u8, u8)) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn build_split_palette(theme: &Theme) -> SplitPalette {
    // Use a neutral surface token (`ToolPendingBg`) rather than green-tinted `ToolSuccessBg` so
    // red removed tints stay crisp crimson instead of mixing toward muddy brown.
    let neutral_base = theme
        .bg_color(BgToken::ToolPendingBg)
        .and_then(color_to_rgb)
        .or_else(|| theme.bg_color(BgToken::SelectedBg).and_then(color_to_rgb))
        .or_else(|| {
            theme
                .bg_color(BgToken::UserMessageBg)
                .and_then(color_to_rgb)
        });
    let canvas = neutral_base.map(|base| {
        if theme.appearance == TerminalAppearance::Light {
            mix_rgb(base, (255, 255, 255), 0.55)
        } else {
            mix_rgb((14, 15, 19), base, 0.35)
        }
    });
    let (line_alpha, emph_alpha) = if theme.appearance == TerminalAppearance::Light {
        (0.14_f32, 0.34_f32)
    } else {
        (0.22_f32, 0.46_f32)
    };
    let added = theme.fg_token_rgb(FgToken::ToolDiffAdded);
    let removed = theme.fg_token_rgb(FgToken::ToolDiffRemoved);
    let make_tint = |rgb: Option<(u8, u8, u8)>, alpha: f32| -> Option<TintedBg> {
        let (c, hue) = (canvas?, rgb?);
        let blended = mix_rgb(c, hue, alpha);
        Some(TintedBg {
            color: theme.rgb_color(blended.0, blended.1, blended.2),
            rgb: blended,
        })
    };
    SplitPalette {
        added_fg: theme.fg(FgToken::ToolDiffAdded),
        removed_fg: theme.fg(FgToken::ToolDiffRemoved),
        context_fg: theme.fg(FgToken::ToolDiffContext),
        dim_fg: theme.fg(FgToken::Dim),
        border_fg: theme.fg(FgToken::BorderMuted),
        added_bg: make_tint(added, line_alpha),
        removed_bg: make_tint(removed, line_alpha),
        added_emphasis: make_tint(added, emph_alpha),
        removed_emphasis: make_tint(removed, emph_alpha),
    }
}

fn is_unnumbered_header(raw: &str) -> bool {
    raw.starts_with("diff --git ")
        || raw.starts_with("index ")
        || raw.starts_with("new file mode ")
        || raw.starts_with("deleted file mode ")
        || raw.starts_with("old mode ")
        || raw.starts_with("new mode ")
        || raw.starts_with("similarity index ")
        || raw.starts_with("dissimilarity index ")
        || raw.starts_with("rename from ")
        || raw.starts_with("rename to ")
        || raw.starts_with("@@")
        || raw.starts_with('\\')
}

fn parse_split_line(raw: &str, numbered: bool) -> Option<SplitParsedLine> {
    if !numbered {
        let mut chars = raw.chars();
        let prefix = chars.next()?;
        if !matches!(prefix, '+' | '-' | ' ') {
            return None;
        }
        return Some(SplitParsedLine {
            prefix,
            num: None,
            text: raw[prefix.len_utf8()..].to_string(),
            skip: false,
        });
    }
    let mut chars = raw.chars();
    let prefix = chars.next()?;
    if !matches!(prefix, '+' | '-' | ' ') {
        return None;
    }
    let rest = &raw[prefix.len_utf8()..];
    let trimmed_spaces = rest.trim_start_matches(' ');
    let digits_len = trimmed_spaces
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    let digits = &trimmed_spaces[..digits_len];
    let after_digits = &trimmed_spaces[digits_len..];
    let text = if let Some(after_sp) = after_digits.strip_prefix(' ') {
        after_sp
    } else if after_digits.is_empty() {
        ""
    } else if digits.is_empty() && trimmed_spaces.trim() == "..." {
        "..."
    } else {
        return None;
    };
    let num = if digits.is_empty() {
        None
    } else {
        digits.parse::<usize>().ok()
    };
    let skip = num.is_none() && text.trim() == "...";
    Some(SplitParsedLine {
        prefix,
        num,
        text: text.to_string(),
        skip,
    })
}

fn parse_split_diff_input(diff: &str, numbered: bool) -> Vec<SplitParsedLine> {
    let mut parsed = Vec::new();
    let mut content_count = 0usize;
    for raw in diff.split('\n') {
        if !numbered {
            if raw.starts_with("@@") {
                if content_count > 0 && !parsed.last().is_some_and(|l: &SplitParsedLine| l.skip) {
                    parsed.push(SplitParsedLine {
                        prefix: ' ',
                        num: None,
                        text: "...".to_string(),
                        skip: true,
                    });
                }
                continue;
            }
            if is_unnumbered_header(raw) {
                continue;
            }
            if content_count == 0 && (raw.starts_with("--- ") || raw.starts_with("+++ ")) {
                continue;
            }
        }
        if let Some(line) = parse_split_line(raw, numbered) {
            if !line.skip {
                content_count += 1;
            }
            parsed.push(line);
        } else if !raw.trim().is_empty() {
            parsed.push(SplitParsedLine {
                prefix: ' ',
                num: None,
                text: raw.to_string(),
                skip: false,
            });
            content_count += 1;
        }
    }
    parsed
}

fn line_similarity(old: &str, new: &str) -> f32 {
    let old_norm: String = old
        .trim()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .take(SPLIT_SIMILARITY_MAX_CHARS)
        .collect();
    let new_norm: String = new
        .trim()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .take(SPLIT_SIMILARITY_MAX_CHARS)
        .collect();
    if old_norm.is_empty() || new_norm.is_empty() {
        return 0.0;
    }
    let diff = similar::TextDiff::from_chars(&old_norm, &new_norm);
    diff.ratio()
}

fn emit_unpaired_gap(
    removed: &[&SplitParsedLine],
    added: &[&SplitParsedLine],
    rows: &mut Vec<SplitRow>,
) {
    let count = removed.len().max(added.len());
    for k in 0..count {
        rows.push(SplitRow::Pair {
            left: removed.get(k).map(|c| SplitCell {
                num: c.num,
                text: c.text.clone(),
                changed: true,
            }),
            right: added.get(k).map(|c| SplitCell {
                num: c.num,
                text: c.text.clone(),
                changed: true,
            }),
            homologous: false,
        });
    }
}

/// Align removed and added lines inside a hunk using order-preserving maximum-similarity matching
/// (mirroring `delta`'s `--max-line-distance` homologous pairing).
fn align_hunk_lines(
    removed: &[&SplitParsedLine],
    added: &[&SplitParsedLine],
    rows: &mut Vec<SplitRow>,
) {
    let m = removed.len();
    let n = added.len();
    if m == 0 || n == 0 || m.saturating_mul(n) > SPLIT_MAX_DP_CELLS {
        emit_unpaired_gap(removed, added, rows);
        return;
    }

    let mut scores = vec![vec![0.0_f32; n]; m];
    for (i, rem) in removed.iter().enumerate() {
        for (j, add) in added.iter().enumerate() {
            let sim = line_similarity(&rem.text, &add.text);
            if sim >= SPLIT_PAIR_MIN_SIMILARITY {
                let proximity = 1e-4_f32 / (1.0 + i.abs_diff(j) as f32);
                scores[i][j] = sim + proximity;
            }
        }
    }

    let mut dp = vec![vec![0.0_f32; n + 1]; m + 1];
    let mut choice = vec![vec![0_u8; n + 1]; m + 1]; // 1 = skip r, 2 = skip a, 3 = match
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            let mut best = dp[i + 1][j];
            let mut pick = 1_u8;
            if dp[i][j + 1] > best {
                best = dp[i][j + 1];
                pick = 2;
            }
            if scores[i][j] > 0.0 {
                let cand = scores[i][j] + dp[i + 1][j + 1];
                if cand > best {
                    best = cand;
                    pick = 3;
                }
            }
            dp[i][j] = best;
            choice[i][j] = pick;
        }
    }

    let mut anchors = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        match choice[i][j] {
            3 => {
                anchors.push((i, j));
                i += 1;
                j += 1;
            }
            2 => j += 1,
            _ => i += 1,
        }
    }

    let (mut r_pos, mut a_pos) = (0usize, 0usize);
    for (ri, aj) in anchors {
        emit_unpaired_gap(&removed[r_pos..ri], &added[a_pos..aj], rows);
        rows.push(SplitRow::Pair {
            left: Some(SplitCell {
                num: removed[ri].num,
                text: removed[ri].text.clone(),
                changed: true,
            }),
            right: Some(SplitCell {
                num: added[aj].num,
                text: added[aj].text.clone(),
                changed: true,
            }),
            homologous: true,
        });
        r_pos = ri + 1;
        a_pos = aj + 1;
    }
    emit_unpaired_gap(&removed[r_pos..], &added[a_pos..], rows);
}

fn build_split_rows(parsed: &[SplitParsedLine]) -> Vec<SplitRow> {
    let mut rows = Vec::new();
    let mut delta: isize = 0;
    let mut i = 0usize;
    while i < parsed.len() {
        let line = &parsed[i];
        if line.skip {
            rows.push(SplitRow::Skip);
            i += 1;
            continue;
        }
        if line.prefix == ' ' {
            let next_num = line.num.map(|n| n.saturating_add_signed(delta));
            rows.push(SplitRow::Pair {
                left: Some(SplitCell {
                    num: line.num,
                    text: line.text.clone(),
                    changed: false,
                }),
                right: Some(SplitCell {
                    num: next_num,
                    text: line.text.clone(),
                    changed: false,
                }),
                homologous: false,
            });
            i += 1;
            continue;
        }
        let mut removed = Vec::new();
        while i < parsed.len() && parsed[i].prefix == '-' {
            removed.push(&parsed[i]);
            i += 1;
        }
        let mut added = Vec::new();
        while i < parsed.len() && parsed[i].prefix == '+' {
            added.push(&parsed[i]);
            i += 1;
        }
        if removed.is_empty() && added.is_empty() {
            i += 1;
            continue;
        }
        delta += added.len() as isize - removed.len() as isize;
        align_hunk_lines(&removed, &added, &mut rows);
    }
    rows
}

fn sanitize_diff_text(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch == '\t' {
                SPLIT_TAB.to_string()
            } else if ch.is_control() {
                " ".to_string()
            } else {
                ch.to_string()
            }
        })
        .collect()
}

fn push_coalesced_range(ranges: &mut Vec<std::ops::Range<usize>>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.end == start
    {
        last.end = end;
    } else {
        ranges.push(start..end);
    }
}

/// Compute token-level multi-span intra-line emphasis ranges (in char indices) for a homologous
/// `(left, right)` line pair.
fn compute_intra_line_emphasis(
    left: &str,
    right: &str,
) -> (Vec<std::ops::Range<usize>>, Vec<std::ops::Range<usize>>) {
    let mut indent_bytes = 0usize;
    let mut indent_chars = 0usize;
    for (l_ch, r_ch) in left.chars().zip(right.chars()) {
        if l_ch == r_ch && l_ch.is_whitespace() {
            indent_bytes += l_ch.len_utf8();
            indent_chars += 1;
        } else {
            break;
        }
    }

    let left_rest = &left[indent_bytes..];
    let right_rest = &right[indent_bytes..];
    let left_tokens = split_diff_tokens(left_rest);
    let right_tokens = split_diff_tokens(right_rest);
    let diff = similar::TextDiff::from_slices(&left_tokens, &right_tokens);

    let mut left_ranges = Vec::new();
    let mut right_ranges = Vec::new();
    let mut l_pos = indent_chars;
    let mut r_pos = indent_chars;

    for change in diff.iter_all_changes() {
        let len = change.value().chars().count();
        match change.tag() {
            ChangeTag::Equal => {
                l_pos += len;
                r_pos += len;
            }
            ChangeTag::Delete => {
                push_coalesced_range(&mut left_ranges, l_pos, l_pos + len);
                l_pos += len;
            }
            ChangeTag::Insert => {
                push_coalesced_range(&mut right_ranges, r_pos, r_pos + len);
                r_pos += len;
            }
        }
    }

    // Drop emphasis on a side if nearly the entire line changed (>= 90% of non-whitespace chars),
    // since the base line tint already marks full-line replacement cleanly.
    let filter_excessive = |text: &str, ranges: Vec<std::ops::Range<usize>>| {
        let chars: Vec<char> = text.chars().collect();
        let total_non_ws = chars.iter().filter(|c| !c.is_whitespace()).count();
        if total_non_ws == 0 {
            return Vec::new();
        }
        let emph_non_ws: usize = ranges
            .iter()
            .flat_map(|r| chars[r.start.min(chars.len())..r.end.min(chars.len())].iter())
            .filter(|c| !c.is_whitespace())
            .count();
        if emph_non_ws == 0 || emph_non_ws * 10 >= total_non_ws * 9 {
            Vec::new()
        } else {
            ranges
        }
    };

    (
        filter_excessive(left, left_ranges),
        filter_excessive(right, right_ranges),
    )
}

#[derive(Clone, Copy)]
struct StyledCellChar {
    ch: char,
    width: usize,
    style: Style,
}

fn highlight_split_chars(
    raw: &str,
    lang: Option<crate::markdown::highlight::Lang>,
    carry: crate::markdown::highlight::Carry,
    theme: &Theme,
    base_bg: Option<TintedBg>,
    emph_bg: Option<TintedBg>,
    emph_ranges: &[std::ops::Range<usize>],
) -> (Vec<StyledCellChar>, crate::markdown::highlight::Carry) {
    use crate::markdown::highlight::{TokenClass, tokenize_line};

    let chars: Vec<char> = raw.chars().collect();
    let default_fg = theme.fg(FgToken::Text);
    let mut fg_styles = vec![default_fg; chars.len()];
    let next_carry = if let Some(lang) = lang {
        let (tokens, next) = tokenize_line(lang, raw, carry);
        for tok in tokens {
            let style = match tok.class {
                TokenClass::Keyword => theme.fg(FgToken::SyntaxKeyword),
                TokenClass::Literal | TokenClass::Number => theme.fg(FgToken::SyntaxNumber),
                TokenClass::String => theme.fg(FgToken::SyntaxString),
                TokenClass::Comment => theme.fg(FgToken::SyntaxComment),
                TokenClass::Type => theme.fg(FgToken::SyntaxType),
                TokenClass::Function => theme.fg(FgToken::SyntaxFunction),
                TokenClass::Meta => theme.fg(FgToken::SyntaxVariable),
                TokenClass::Added => theme.fg(FgToken::ToolDiffAdded),
                TokenClass::Removed => theme.fg(FgToken::ToolDiffRemoved),
            };
            let char_start = raw[..tok.range.start].chars().count();
            let char_end = raw[..tok.range.end].chars().count();
            for slot in fg_styles
                .iter_mut()
                .take(char_end.min(chars.len()))
                .skip(char_start)
            {
                *slot = style;
            }
        }
        next
    } else {
        carry
    };

    let mut range_idx = 0usize;
    let mut out = Vec::with_capacity(chars.len());
    for (idx, &ch) in chars.iter().enumerate() {
        while range_idx < emph_ranges.len() && emph_ranges[range_idx].end <= idx {
            range_idx += 1;
        }
        let in_emph = range_idx < emph_ranges.len()
            && idx >= emph_ranges[range_idx].start
            && idx < emph_ranges[range_idx].end;
        let mut style = fg_styles[idx];
        if in_emph {
            if let Some(emph) = emph_bg {
                // Ensure emphasized tokens (e.g. green numbers on green added emphasis or muted
                // comments on tinted emphasis) maintain legible contrast.
                if let Some(fg_rgb) = style.fg.and_then(color_to_rgb)
                    && contrast_ratio_rgb(fg_rgb, emph.rgb) < SPLIT_EMPHASIS_MIN_CONTRAST
                {
                    style.fg = default_fg.fg;
                }
                style = style.bg(emph.color).add_modifier(Modifier::BOLD);
            } else {
                // Graceful 16-color / no-bg fallback.
                style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
            }
        } else if let Some(bg) = base_bg {
            style = style.bg(bg.color);
        }
        out.push(StyledCellChar {
            ch,
            width: UnicodeWidthChar::width(ch).unwrap_or(0),
            style,
        });
    }
    (out, next_carry)
}

fn coalesce_styled_chars(chars: &[StyledCellChar]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for item in chars {
        if let Some(last) = spans.last_mut()
            && last.style == item.style
        {
            last.content.to_mut().push(item.ch);
        } else {
            spans.push(Span::styled(item.ch.to_string(), item.style));
        }
    }
    spans
}

fn fit_styled_chars_with_ellipsis(
    chars: &[StyledCellChar],
    target_width: usize,
    fill_style: Style,
    ell: &str,
    ell_style: Style,
) -> Vec<Span<'static>> {
    let total_w: usize = chars.iter().map(|c| c.width).sum();
    if total_w <= target_width {
        let mut spans = coalesce_styled_chars(chars);
        if total_w < target_width {
            spans.push(Span::styled(" ".repeat(target_width - total_w), fill_style));
        }
        return spans;
    }

    let ell_w = UnicodeWidthStr::width(ell);
    let text_budget = target_width.saturating_sub(ell_w);
    let mut used = 0usize;
    let mut take = 0usize;
    for item in chars {
        if used + item.width > text_budget {
            break;
        }
        used += item.width;
        take += 1;
    }
    let mut spans = coalesce_styled_chars(&chars[..take]);
    if used < text_budget {
        spans.push(Span::styled(" ".repeat(text_budget - used), fill_style));
    }
    if ell_w <= target_width {
        spans.push(Span::styled(ell.to_string(), ell_style));
    }
    spans
}

fn is_preferred_wrap_after(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ',' | ';' | ':' | '/' | '(' | '[' | '{' | '、' | '，' | '。' | '；' | '：'
        )
}

struct WrapChunkConfig<'a> {
    content_w: usize,
    max_chunks: Option<usize>,
    fill_style: Style,
    wrap_sym: &'a str,
    ell: &'a str,
    marker_style: Style,
}

/// Soft-wrap styled code characters strictly within `content_w`, preferring whitespace/punctuation
/// and CJK boundaries, marking non-final wrapped rows with `wrap_sym` (`↵`) at the right edge.
fn wrap_styled_chars_smart(
    chars: &[StyledCellChar],
    cfg: &WrapChunkConfig<'_>,
) -> Vec<Vec<Span<'static>>> {
    let content_w = cfg.content_w.max(1);
    let total_w: usize = chars.iter().map(|c| c.width).sum();
    if total_w <= content_w {
        let mut spans = coalesce_styled_chars(chars);
        if total_w < content_w {
            spans.push(Span::styled(
                " ".repeat(content_w - total_w),
                cfg.fill_style,
            ));
        }
        return vec![spans];
    }

    let wrap_sym_w = UnicodeWidthStr::width(cfg.wrap_sym);
    let line_budget = content_w.saturating_sub(wrap_sym_w).max(1);
    let min_soft_break_w = (line_budget * 2) / 5;

    let mut rows = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let rem_w: usize = chars[start..].iter().map(|c| c.width).sum();
        if rem_w <= content_w {
            let mut spans = coalesce_styled_chars(&chars[start..]);
            if rem_w < content_w {
                spans.push(Span::styled(" ".repeat(content_w - rem_w), cfg.fill_style));
            }
            rows.push(spans);
            break;
        }

        if let Some(limit) = cfg.max_chunks
            && rows.len() + 1 >= limit
        {
            rows.push(fit_styled_chars_with_ellipsis(
                &chars[start..],
                content_w,
                cfg.fill_style,
                cfg.ell,
                cfg.marker_style,
            ));
            break;
        }

        // Advance `hard_end` up to `line_budget` columns (always making progress).
        let mut hard_end = start;
        let mut hard_w = 0usize;
        while hard_end < chars.len() {
            let w = chars[hard_end].width;
            if hard_end > start && hard_w + w > line_budget {
                break;
            }
            hard_w += w;
            hard_end += 1;
        }

        // Prefer a clean break point (whitespace, punctuation, or CJK boundary) within the
        // rightmost 60% of the pane so identifiers and words stay intact.
        let mut break_idx = hard_end;
        let mut break_w = hard_w;
        if hard_end < chars.len() {
            let mut acc_w = 0usize;
            let mut best_soft = None;
            let mut best_cjk = None;
            for k in (start + 1)..=hard_end {
                acc_w += chars[k - 1].width;
                if acc_w < min_soft_break_w {
                    continue;
                }
                if is_preferred_wrap_after(chars[k - 1].ch) {
                    best_soft = Some((k, acc_w));
                } else if k < chars.len() && (is_cjk_char(chars[k].ch) || chars[k].width >= 2) {
                    best_cjk = Some((k, acc_w));
                }
            }
            if let Some((k, w)) = best_soft.or(best_cjk) {
                break_idx = k;
                break_w = w;
            }
        }

        let mut spans = coalesce_styled_chars(&chars[start..break_idx]);
        if break_w < line_budget {
            spans.push(Span::styled(
                " ".repeat(line_budget - break_w),
                cfg.fill_style,
            ));
        }
        if wrap_sym_w > 0 && line_budget + wrap_sym_w <= content_w {
            spans.push(Span::styled(cfg.wrap_sym.to_string(), cfg.marker_style));
        }
        rows.push(spans);
        start = break_idx;
    }

    if rows.is_empty() {
        rows.push(vec![Span::styled(" ".repeat(content_w), cfg.fill_style)]);
    }
    rows
}

fn resolve_diff_lang(file_path: Option<&str>) -> Option<crate::markdown::highlight::Lang> {
    file_path.and_then(|path| {
        let p = std::path::Path::new(path);
        p.extension()
            .and_then(|e| e.to_str())
            .and_then(crate::markdown::highlight::lang_for_tag)
            .or_else(|| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(crate::markdown::highlight::lang_for_tag)
            })
    })
}

fn render_split_summary(
    add: usize,
    remove: usize,
    width: usize,
    palette: &SplitPalette,
    ascii: bool,
) -> Line<'static> {
    let arrow = if ascii { "->" } else { "↳" };
    let mut spans = vec![
        Span::styled(format!("{arrow} diff "), palette.context_fg),
        Span::styled(format!("+{add} "), palette.added_fg),
        Span::styled(format!("-{remove}"), palette.removed_fg),
    ];
    let prefix_w = UnicodeWidthStr::width(format!("{arrow} diff +{add} -{remove} []").as_str());
    let total = add + remove;
    if total > 0 && width > prefix_w + 2 {
        let room = width - prefix_w;
        let bar = room.min(32).min(total.max(8));
        let mut added = ((bar * add) as f64 / total as f64).round() as usize;
        if add > 0 && remove > 0 {
            added = added.clamp(1, bar.saturating_sub(1));
        } else if add == 0 {
            added = 0;
        } else {
            added = bar;
        }
        let removed = bar.saturating_sub(added);
        spans.push(Span::styled(" [", palette.context_fg));
        if added > 0 {
            spans.push(Span::styled("+".repeat(added), palette.added_fg));
        }
        if removed > 0 {
            spans.push(Span::styled("-".repeat(removed), palette.removed_fg));
        }
        spans.push(Span::styled("]", palette.context_fg));
    }
    Line::from(spans)
}

fn clip_split_rows(
    rows: &[RenderedSplitRow],
    max_lines: Option<usize>,
) -> (&[RenderedSplitRow], usize, usize) {
    let total: usize = rows.iter().map(|r| r.lines.len()).sum();
    let budget = max_lines.unwrap_or(total);
    if budget >= total {
        return (rows, 0, 0);
    }
    if budget == 0 {
        return (&rows[0..0], 0, rows.len());
    }
    let mut seen = 0usize;
    for row in rows {
        if row.changed {
            break;
        }
        seen += row.lines.len();
    }
    let lead = (budget / 3).min(budget);
    let start = seen.saturating_sub(lead).min(total.saturating_sub(budget));

    let mut first = 0usize;
    let mut acc = 0usize;
    for (idx, row) in rows.iter().enumerate() {
        if acc + row.lines.len() > start {
            first = idx;
            break;
        }
        acc += row.lines.len();
    }
    let mut last = first;
    let mut used = 0usize;
    while last < rows.len() && used < budget {
        used += rows[last].lines.len();
        last += 1;
    }
    (&rows[first..last], first, rows.len() - last)
}

fn assemble_clipped_diff_lines(
    rendered_rows: &[RenderedSplitRow],
    total_logical_rows: usize,
    added_count: usize,
    removed_count: usize,
    opts: &SplitDiffOptions<'_>,
    palette: &SplitPalette,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    out.push(render_split_summary(
        added_count,
        removed_count,
        opts.width,
        palette,
        opts.ascii,
    ));

    let (slice, above, below) = clip_split_rows(rendered_rows, opts.max_lines);
    let ell = if opts.ascii { "..." } else { "…" };
    if above > 0 {
        out.push(Line::from(Span::styled(
            format!(
                "{ell} {above} line{} above",
                if above == 1 { "" } else { "s" }
            ),
            palette.context_fg,
        )));
    }
    for row in slice {
        out.extend(row.lines.iter().cloned());
    }
    if below > 0 {
        let more = format!("{below} more line{}", if below == 1 { "" } else { "s" });
        if opts.show_expand_hint {
            out.push(Line::from(vec![
                Span::styled(
                    format!("{ell} ({more}, {total_logical_rows} total, "),
                    palette.context_fg,
                ),
                Span::styled(opts.expand_hint.to_string(), palette.dim_fg),
                Span::styled(" to expand)", palette.context_fg),
            ]));
        } else {
            out.push(Line::from(Span::styled(
                format!("{ell} ({more}, {total_logical_rows} total)"),
                palette.context_fg,
            )));
        }
    }
    out
}

struct SplitPaneCtx<'a> {
    numbered: bool,
    num_width: usize,
    ascii: bool,
    lang: Option<crate::markdown::highlight::Lang>,
    theme: &'a Theme,
    palette: &'a SplitPalette,
    wrap_max_lines: Option<usize>,
}

fn blank_split_pane(
    numbered: bool,
    num_width: usize,
    content_w: usize,
    ascii: bool,
    border_fg: Style,
) -> Vec<Span<'static>> {
    let gutter_sep = if ascii { ":" } else { "┊" };
    if numbered {
        vec![
            Span::raw(" ".repeat(num_width)),
            Span::styled(gutter_sep.to_string(), border_fg),
            Span::raw(" ".repeat(2 + content_w)),
        ]
    } else {
        vec![Span::raw(" ".repeat(2 + content_w))]
    }
}

fn render_split_skip_pane(
    numbered: bool,
    num_width: usize,
    content_w: usize,
    mid_hunk: bool,
    ascii: bool,
    palette: &SplitPalette,
) -> Vec<Span<'static>> {
    let gutter_sep = if ascii { ":" } else { "┊" };
    let rule_ch = if ascii { "-" } else { "┈" };
    let mut spans = Vec::new();
    if numbered {
        let glyph = if ascii {
            "."
        } else if mid_hunk {
            "⋯"
        } else {
            "…"
        };
        spans.push(Span::styled(format!("{glyph:>num_width$}"), palette.dim_fg));
        spans.push(Span::styled(gutter_sep.to_string(), palette.border_fg));
        if mid_hunk {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(rule_ch.repeat(content_w), palette.border_fg));
        } else {
            spans.push(Span::raw(" ".repeat(2 + content_w)));
        }
    } else if mid_hunk {
        let lead = if ascii { ".." } else { "⋯ " };
        spans.push(Span::styled(lead.to_string(), palette.dim_fg));
        spans.push(Span::styled(rule_ch.repeat(content_w), palette.border_fg));
    } else {
        let lead = if ascii { ".." } else { "… " };
        spans.push(Span::styled(lead.to_string(), palette.dim_fg));
        spans.push(Span::raw(" ".repeat(content_w)));
    }
    spans
}

fn render_split_pane_cell(
    cell: &SplitCell,
    is_add: bool,
    content_w: usize,
    emph_ranges: &[std::ops::Range<usize>],
    carry: &mut crate::markdown::highlight::Carry,
    ctx: &SplitPaneCtx<'_>,
) -> Vec<Vec<Span<'static>>> {
    let clean = sanitize_diff_text(&cell.text);
    let fg = if !cell.changed {
        ctx.palette.dim_fg
    } else if is_add {
        ctx.palette.added_fg
    } else {
        ctx.palette.removed_fg
    };
    let bg = if !cell.changed {
        None
    } else if is_add {
        ctx.palette.added_bg
    } else {
        ctx.palette.removed_bg
    };
    let emph_bg = if is_add {
        ctx.palette.added_emphasis
    } else {
        ctx.palette.removed_emphasis
    };
    let fill_style = bg.map_or(Style::default(), |b| Style::default().bg(b.color));
    let sign_style = bg.map_or(fg, |b| fg.bg(b.color));
    let cont_style = bg.map_or(ctx.palette.dim_fg, |b| ctx.palette.dim_fg.bg(b.color));
    let marker_style = bg.map_or(ctx.palette.dim_fg, |b| ctx.palette.dim_fg.bg(b.color));
    let gutter_sep = if ctx.ascii { ":" } else { "┊" };
    let gutter_sep_style = if cell.changed {
        fg
    } else {
        ctx.palette.border_fg
    };
    let sign_str = if !cell.changed {
        "  "
    } else if is_add {
        "+ "
    } else {
        "- "
    };
    let cont_str = if ctx.ascii { "> " } else { "↳ " };
    let wrap_sym = if ctx.ascii { "\\" } else { "↵" };
    let ell = if ctx.ascii { "..." } else { "…" };

    let (styled_chars, next_carry) = highlight_split_chars(
        &clean,
        ctx.lang,
        *carry,
        ctx.theme,
        bg,
        emph_bg,
        if cell.changed { emph_ranges } else { &[] },
    );
    *carry = next_carry;

    let body_rows = if cell.changed {
        wrap_styled_chars_smart(
            &styled_chars,
            &WrapChunkConfig {
                content_w,
                max_chunks: ctx.wrap_max_lines,
                fill_style,
                wrap_sym,
                ell,
                marker_style,
            },
        )
    } else {
        vec![fit_styled_chars_with_ellipsis(
            &styled_chars,
            content_w,
            fill_style,
            ell,
            ctx.palette.dim_fg,
        )]
    };

    let num_str = cell.num.map_or(String::new(), |n| n.to_string());
    let num_width = ctx.num_width;
    body_rows
        .into_iter()
        .enumerate()
        .map(|(row_idx, body_spans)| {
            let mut spans = Vec::with_capacity(body_spans.len() + 3);
            if ctx.numbered {
                if row_idx == 0 {
                    spans.push(Span::styled(format!("{num_str:>num_width$}"), fg));
                } else {
                    spans.push(Span::raw(" ".repeat(num_width)));
                }
                spans.push(Span::styled(gutter_sep.to_string(), gutter_sep_style));
            }
            if row_idx == 0 {
                spans.push(Span::styled(sign_str.to_string(), sign_style));
            } else {
                spans.push(Span::styled(cont_str.to_string(), cont_style));
            }
            spans.extend(body_spans);
            spans
        })
        .collect()
}

/// Renders a diff side-by-side (`old │ new`) in a `dandavison/delta`-inspired layout:
/// strict two-column alignment with continuous center divider, similarity-based hunk pairing,
/// token-level multi-span emphasis, syntax highlighting over neutral-blended tints, intra-pane
/// word-aware wrapping for changed lines, ellipsis truncation for context lines, and anchored
/// `max_lines` windowing.
///
/// Returns `None` when the width cannot hold readable 20-column panes so the caller falls back
/// to unified diff rendering.
pub(crate) fn render_split_diff(opts: SplitDiffOptions<'_>) -> Option<Vec<Line<'static>>> {
    let parsed = parse_split_diff_input(opts.diff, opts.numbered);
    if parsed.is_empty() {
        return None;
    }

    let rows = build_split_rows(&parsed);
    let max_num = rows
        .iter()
        .filter_map(|r| match r {
            SplitRow::Pair { left, right, .. } => {
                let l = left.as_ref().and_then(|c| c.num).unwrap_or(0);
                let rt = right.as_ref().and_then(|c| c.num).unwrap_or(0);
                Some(l.max(rt))
            }
            SplitRow::Skip => None,
        })
        .max()
        .unwrap_or(0);
    let num_width = if opts.numbered {
        max_num.to_string().len().max(1)
    } else {
        0
    };
    let gutter_w = if opts.numbered { num_width + 3 } else { 2 };
    let sep_str = if opts.ascii { "| " } else { "│ " };
    let sep_w = sep_str.chars().count();
    let available = opts.width.saturating_sub(sep_w);
    let left_pane_w = available / 2;
    let right_pane_w = available.saturating_sub(left_pane_w);
    let left_content_w = left_pane_w.saturating_sub(gutter_w);
    let right_content_w = right_pane_w.saturating_sub(gutter_w);
    if left_content_w < SPLIT_MIN_CONTENT_WIDTH || right_content_w < SPLIT_MIN_CONTENT_WIDTH {
        return None;
    }

    let palette = build_split_palette(opts.theme);
    let lang = resolve_diff_lang(opts.file_path);

    let mut added_count = 0usize;
    let mut removed_count = 0usize;
    for row in &rows {
        if let SplitRow::Pair { left, right, .. } = row {
            if left.as_ref().is_some_and(|c| c.changed) {
                removed_count += 1;
            }
            if right.as_ref().is_some_and(|c| c.changed) {
                added_count += 1;
            }
        }
    }

    let ctx = SplitPaneCtx {
        numbered: opts.numbered,
        num_width,
        ascii: opts.ascii,
        lang,
        theme: opts.theme,
        palette: &palette,
        wrap_max_lines: opts.max_lines.map(|_| SPLIT_COLLAPSED_WRAP_MAX_LINES),
    };

    let mut left_carry = crate::markdown::highlight::Carry::None;
    let mut right_carry = crate::markdown::highlight::Carry::None;
    let mut prev_left_num: Option<usize> = None;
    let mut prev_right_num: Option<usize> = None;
    let mut rendered_rows: Vec<RenderedSplitRow> = Vec::with_capacity(rows.len());

    for (row_idx, row) in rows.iter().enumerate() {
        match row {
            SplitRow::Skip => {
                left_carry = crate::markdown::highlight::Carry::None;
                right_carry = crate::markdown::highlight::Carry::None;
                prev_left_num = None;
                prev_right_num = None;
                let mid_hunk = row_idx > 0 && row_idx + 1 < rows.len();
                let mut line_spans = render_split_skip_pane(
                    opts.numbered,
                    num_width,
                    left_content_w,
                    mid_hunk,
                    opts.ascii,
                    &palette,
                );
                line_spans.push(Span::styled(sep_str.to_string(), palette.border_fg));
                line_spans.extend(render_split_skip_pane(
                    opts.numbered,
                    num_width,
                    right_content_w,
                    mid_hunk,
                    opts.ascii,
                    &palette,
                ));
                rendered_rows.push(RenderedSplitRow {
                    lines: vec![Line::from(line_spans)],
                    changed: false,
                });
            }
            SplitRow::Pair {
                left,
                right,
                homologous,
            } => {
                if let Some(cell) = left.as_ref() {
                    if let (Some(prev), Some(curr)) = (prev_left_num, cell.num)
                        && curr != prev + 1
                    {
                        left_carry = crate::markdown::highlight::Carry::None;
                    }
                    prev_left_num = cell.num;
                }
                if let Some(cell) = right.as_ref() {
                    if let (Some(prev), Some(curr)) = (prev_right_num, cell.num)
                        && curr != prev + 1
                    {
                        right_carry = crate::markdown::highlight::Carry::None;
                    }
                    prev_right_num = cell.num;
                }

                let (left_emph, right_emph) = match (left, right) {
                    (Some(l), Some(r)) if *homologous && l.changed && r.changed => {
                        let l_clean = sanitize_diff_text(&l.text);
                        let r_clean = sanitize_diff_text(&r.text);
                        compute_intra_line_emphasis(&l_clean, &r_clean)
                    }
                    _ => (Vec::new(), Vec::new()),
                };

                let left_visual = left
                    .as_ref()
                    .map(|c| {
                        render_split_pane_cell(
                            c,
                            false,
                            left_content_w,
                            &left_emph,
                            &mut left_carry,
                            &ctx,
                        )
                    })
                    .unwrap_or_default();
                let right_visual = right
                    .as_ref()
                    .map(|c| {
                        render_split_pane_cell(
                            c,
                            true,
                            right_content_w,
                            &right_emph,
                            &mut right_carry,
                            &ctx,
                        )
                    })
                    .unwrap_or_default();

                let height = left_visual.len().max(right_visual.len()).max(1);
                let mut out_lines = Vec::with_capacity(height);
                for r in 0..height {
                    let mut spans = left_visual.get(r).cloned().unwrap_or_else(|| {
                        blank_split_pane(
                            opts.numbered,
                            num_width,
                            left_content_w,
                            opts.ascii,
                            palette.border_fg,
                        )
                    });
                    spans.push(Span::styled(sep_str.to_string(), palette.border_fg));
                    spans.extend(right_visual.get(r).cloned().unwrap_or_else(|| {
                        blank_split_pane(
                            opts.numbered,
                            num_width,
                            right_content_w,
                            opts.ascii,
                            palette.border_fg,
                        )
                    }));
                    out_lines.push(Line::from(spans));
                }

                let changed = left.as_ref().is_some_and(|c| c.changed)
                    || right.as_ref().is_some_and(|c| c.changed);
                rendered_rows.push(RenderedSplitRow {
                    lines: out_lines,
                    changed,
                });
            }
        }
    }

    Some(assemble_clipped_diff_lines(
        &rendered_rows,
        rows.len(),
        added_count,
        removed_count,
        &opts,
        &palette,
    ))
}

/// Renders a single-column unified diff using the same `delta`-inspired syntax highlighting,
/// tinted backgrounds, similarity-based token emphasis, word-aware wrapping, and anchored
/// `max_lines` windowing as [`render_split_diff`].
pub(crate) fn render_unified_diff(opts: SplitDiffOptions<'_>) -> Option<Vec<Line<'static>>> {
    let parsed = parse_split_diff_input(opts.diff, opts.numbered);
    if parsed.is_empty() {
        return None;
    }

    let rows = build_split_rows(&parsed);
    let max_num = rows
        .iter()
        .filter_map(|r| match r {
            SplitRow::Pair { left, right, .. } => {
                let l = left.as_ref().and_then(|c| c.num).unwrap_or(0);
                let rt = right.as_ref().and_then(|c| c.num).unwrap_or(0);
                Some(l.max(rt))
            }
            SplitRow::Skip => None,
        })
        .max()
        .unwrap_or(0);
    let num_width = if opts.numbered {
        max_num.to_string().len().max(1)
    } else {
        0
    };
    let gutter_w = if opts.numbered { num_width + 3 } else { 2 };
    if opts.width <= gutter_w + 4 {
        return None;
    }
    let content_w = opts.width - gutter_w;

    let palette = build_split_palette(opts.theme);
    let lang = resolve_diff_lang(opts.file_path);

    let mut added_count = 0usize;
    let mut removed_count = 0usize;
    for row in &rows {
        if let SplitRow::Pair { left, right, .. } = row {
            if left.as_ref().is_some_and(|c| c.changed) {
                removed_count += 1;
            }
            if right.as_ref().is_some_and(|c| c.changed) {
                added_count += 1;
            }
        }
    }

    let ctx = SplitPaneCtx {
        numbered: opts.numbered,
        num_width,
        ascii: opts.ascii,
        lang,
        theme: opts.theme,
        palette: &palette,
        wrap_max_lines: opts.max_lines.map(|_| SPLIT_COLLAPSED_WRAP_MAX_LINES),
    };

    let mut left_carry = crate::markdown::highlight::Carry::None;
    let mut right_carry = crate::markdown::highlight::Carry::None;
    let mut rendered_rows: Vec<RenderedSplitRow> = Vec::with_capacity(rows.len());

    let mut i = 0usize;
    while i < rows.len() {
        match &rows[i] {
            SplitRow::Skip => {
                left_carry = crate::markdown::highlight::Carry::None;
                right_carry = crate::markdown::highlight::Carry::None;
                let mid_hunk = i > 0 && i + 1 < rows.len();
                let spans = render_split_skip_pane(
                    opts.numbered,
                    num_width,
                    content_w,
                    mid_hunk,
                    opts.ascii,
                    &palette,
                );
                rendered_rows.push(RenderedSplitRow {
                    lines: vec![Line::from(spans)],
                    changed: false,
                });
                i += 1;
            }
            SplitRow::Pair {
                left: Some(ctx_cell),
                ..
            } if !ctx_cell.changed => {
                let mut carry = right_carry;
                let visual =
                    render_split_pane_cell(ctx_cell, false, content_w, &[], &mut carry, &ctx);
                left_carry = carry;
                right_carry = carry;
                rendered_rows.push(RenderedSplitRow {
                    lines: visual.into_iter().map(Line::from).collect(),
                    changed: false,
                });
                i += 1;
            }
            SplitRow::Pair { .. } => {
                // Collect a contiguous changed hunk and emit removed lines before added lines,
                // preserving homologous intra-line word emphasis for matched pairs.
                let mut removed_visuals = Vec::new();
                let mut added_visuals = Vec::new();
                while i < rows.len() {
                    let SplitRow::Pair {
                        left,
                        right,
                        homologous,
                    } = &rows[i]
                    else {
                        break;
                    };
                    let row_changed = left.as_ref().is_some_and(|c| c.changed)
                        || right.as_ref().is_some_and(|c| c.changed);
                    if !row_changed {
                        break;
                    }
                    let (left_emph, right_emph) = match (left, right) {
                        (Some(l), Some(r)) if *homologous => {
                            let l_clean = sanitize_diff_text(&l.text);
                            let r_clean = sanitize_diff_text(&r.text);
                            compute_intra_line_emphasis(&l_clean, &r_clean)
                        }
                        _ => (Vec::new(), Vec::new()),
                    };
                    if let Some(l) = left.as_ref() {
                        let lines = render_split_pane_cell(
                            l,
                            false,
                            content_w,
                            &left_emph,
                            &mut left_carry,
                            &ctx,
                        )
                        .into_iter()
                        .map(Line::from)
                        .collect();
                        removed_visuals.push(RenderedSplitRow {
                            lines,
                            changed: true,
                        });
                    }
                    if let Some(r) = right.as_ref() {
                        let lines = render_split_pane_cell(
                            r,
                            true,
                            content_w,
                            &right_emph,
                            &mut right_carry,
                            &ctx,
                        )
                        .into_iter()
                        .map(Line::from)
                        .collect();
                        added_visuals.push(RenderedSplitRow {
                            lines,
                            changed: true,
                        });
                    }
                    i += 1;
                }
                rendered_rows.extend(removed_visuals);
                rendered_rows.extend(added_visuals);
            }
        }
    }

    let logical_total = rendered_rows.len();
    Some(assemble_clipped_diff_lines(
        &rendered_rows,
        logical_total,
        added_count,
        removed_count,
        &opts,
        &palette,
    ))
}
