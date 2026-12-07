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
}

// ── Side-by-side split diff renderer (port of `Andy8647/pi-tidy` `tools/split-diff.ts`) ──────────

const SPLIT_MIN_CONTENT_WIDTH: usize = 20;
const SPLIT_TAB: &str = "    ";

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
    },
}

struct RenderedSplitRow {
    lines: Vec<Line<'static>>,
    changed: bool,
}

struct SplitPalette {
    added_fg: Style,
    removed_fg: Style,
    context_fg: Style,
    added_bg: Option<Color>,
    removed_bg: Option<Color>,
    added_emphasis: Option<Color>,
    removed_emphasis: Option<Color>,
}

fn tint_rgb(
    base: (u8, u8, u8),
    color: (u8, u8, u8),
    hue: f32,
    appearance: TerminalAppearance,
) -> (u8, u8, u8) {
    let base_weight = if appearance == TerminalAppearance::Light {
        1.0 - hue
    } else {
        0.35
    };
    let mix = |b: u8, c: u8| -> u8 {
        (f32::from(c) * hue + f32::from(b) * base_weight)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (
        mix(base.0, color.0),
        mix(base.1, color.1),
        mix(base.2, color.2),
    )
}

fn build_split_palette(theme: &Theme) -> SplitPalette {
    let base = theme
        .bg_color(BgToken::ToolSuccessBg)
        .and_then(color_to_rgb)
        .or_else(|| {
            theme
                .bg_color(BgToken::ToolPendingBg)
                .and_then(color_to_rgb)
        });
    let added = theme.fg_token_rgb(FgToken::ToolDiffAdded);
    let removed = theme.fg_token_rgb(FgToken::ToolDiffRemoved);
    let make_tint = |rgb: Option<(u8, u8, u8)>, hue: f32| -> Option<Color> {
        let (b, c) = (base?, rgb?);
        let (r, g, bl) = tint_rgb(b, c, hue, theme.appearance);
        Some(theme.rgb_color(r, g, bl))
    };
    SplitPalette {
        added_fg: theme.fg(FgToken::ToolDiffAdded),
        removed_fg: theme.fg(FgToken::ToolDiffRemoved),
        context_fg: theme.fg(FgToken::ToolDiffContext),
        added_bg: make_tint(added, 0.16),
        removed_bg: make_tint(removed, 0.16),
        added_emphasis: make_tint(added, 0.32),
        removed_emphasis: make_tint(removed, 0.32),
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
        let pairs = removed.len().max(added.len());
        for k in 0..pairs {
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
            });
        }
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

fn common_char_edges(left: &str, right: &str) -> (usize, usize) {
    let l: Vec<char> = left.chars().collect();
    let r: Vec<char> = right.chars().collect();
    let max = l.len().min(r.len());
    let mut prefix = 0usize;
    while prefix < max && l[prefix] == r[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < max - prefix && l[l.len() - 1 - suffix] == r[r.len() - 1 - suffix] {
        suffix += 1;
    }
    (prefix, suffix)
}

fn highlight_split_text(
    raw: &str,
    lang: Option<crate::markdown::highlight::Lang>,
    theme: &Theme,
    base_bg: Option<Color>,
    emphasis: Option<(usize, usize, Color)>,
) -> Vec<Span<'static>> {
    use crate::markdown::highlight::{Carry, TokenClass, tokenize_line};

    // Map each char index to its fg Style from syntax highlighting.
    let chars: Vec<char> = raw.chars().collect();
    let mut fg_styles = vec![theme.fg(FgToken::Text); chars.len()];
    if let Some(lang) = lang
        && !raw.trim().is_empty()
    {
        let (tokens, _) = tokenize_line(lang, raw, Carry::None);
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
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    for (idx, &ch) in chars.iter().enumerate() {
        let mut style = fg_styles[idx];
        if let Some((start, end, emph_bg)) = emphasis
            && idx >= start
            && idx < end
        {
            style = style.bg(emph_bg);
        } else if let Some(bg) = base_bg {
            style = style.bg(bg);
        }
        if let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.content.to_mut().push(ch);
        } else {
            spans.push(Span::styled(ch.to_string(), style));
        }
    }
    spans
}

fn fit_spans_exact(
    spans: Vec<Span<'static>>,
    target_width: usize,
    fill_style: Style,
) -> Vec<Span<'static>> {
    let mut out = Vec::with_capacity(spans.len() + 1);
    let mut used = 0usize;
    for span in spans {
        if used >= target_width {
            break;
        }
        let w = UnicodeWidthStr::width(span.content.as_ref());
        if used + w <= target_width {
            used += w;
            out.push(span);
        } else {
            let mut buf = String::new();
            for ch in span.content.chars() {
                let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                if used + cw > target_width {
                    break;
                }
                used += cw;
                buf.push(ch);
            }
            if !buf.is_empty() {
                out.push(Span::styled(buf, span.style));
            }
            break;
        }
    }
    if used < target_width {
        out.push(Span::styled(" ".repeat(target_width - used), fill_style));
    }
    out
}

fn wrap_styled_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Vec<Span<'static>>> {
    let budget = max_width.max(1);
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    for span in spans {
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cw > budget && used > 0 {
                rows.push(Vec::new());
                used = 0;
            }
            let row = rows.last_mut().unwrap();
            if let Some(last) = row.last_mut()
                && last.style == span.style
            {
                last.content.to_mut().push(ch);
            } else {
                row.push(Span::styled(ch.to_string(), span.style));
            }
            used += cw;
        }
    }
    rows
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

/// Renders a diff side-by-side (`old │ new`) with tinted backgrounds, word-level emphasis,
/// proportional summary bar, wide-row breakout, and anchored `max_lines` windowing.
///
/// Returns `None` when the width cannot hold readable 20-column panes so the caller falls back
/// to unified diff rendering.
pub(crate) fn render_split_diff(opts: SplitDiffOptions<'_>) -> Option<Vec<Line<'static>>> {
    let mut parsed = Vec::new();
    let mut content_count = 0usize;
    for raw in opts.diff.split('\n') {
        if !opts.numbered {
            if is_unnumbered_header(raw) {
                continue;
            }
            if content_count == 0 && (raw.starts_with("--- ") || raw.starts_with("+++ ")) {
                continue;
            }
        }
        if let Some(line) = parse_split_line(raw, opts.numbered) {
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
    if parsed.is_empty() {
        return None;
    }

    let rows = build_split_rows(&parsed);
    let max_num = rows
        .iter()
        .filter_map(|r| match r {
            SplitRow::Pair { left, right } => {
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
    let gutter_w = if opts.numbered { num_width + 2 } else { 2 };
    let sep_str = if opts.ascii { " | " } else { " │ " };
    let available = opts.width.saturating_sub(sep_str.chars().count());
    if available < (gutter_w + SPLIT_MIN_CONTENT_WIDTH) * 2 {
        return None;
    }
    let pane_w = available / 2;
    let content_w = pane_w.saturating_sub(gutter_w);
    if content_w < SPLIT_MIN_CONTENT_WIDTH {
        return None;
    }

    let palette = build_split_palette(opts.theme);
    let lang = opts.file_path.and_then(|path| {
        let p = std::path::Path::new(path);
        p.extension()
            .and_then(|e| e.to_str())
            .and_then(crate::markdown::highlight::lang_for_tag)
            .or_else(|| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(crate::markdown::highlight::lang_for_tag)
            })
    });

    let mut added_count = 0usize;
    let mut removed_count = 0usize;
    for row in &rows {
        if let SplitRow::Pair { left, right } = row {
            if left.as_ref().is_some_and(|c| c.changed) {
                removed_count += 1;
            }
            if right.as_ref().is_some_and(|c| c.changed) {
                added_count += 1;
            }
        }
    }

    let bar_glyph = if opts.ascii { "|" } else { "▌" };
    let mut rendered_rows: Vec<RenderedSplitRow> = Vec::with_capacity(rows.len());

    for row in &rows {
        match row {
            SplitRow::Skip => {
                let ell = if opts.ascii { "..." } else { "…" };
                rendered_rows.push(RenderedSplitRow {
                    lines: vec![Line::from(Span::styled(
                        ell.to_string(),
                        palette.context_fg,
                    ))],
                    changed: false,
                });
            }
            SplitRow::Pair { left, right } => {
                let overflows = [left.as_ref(), right.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|c| {
                        c.changed
                            && UnicodeWidthStr::width(sanitize_diff_text(&c.text).as_str())
                                > content_w
                    });
                let edges = match (left, right) {
                    (Some(l), Some(r)) if l.changed && r.changed => {
                        let l_clean = sanitize_diff_text(&l.text);
                        let r_clean = sanitize_diff_text(&r.text);
                        Some(common_char_edges(&l_clean, &r_clean))
                    }
                    _ => None,
                };

                if overflows {
                    let wide_content_w = opts.width.saturating_sub(gutter_w).max(1);
                    let mut out_lines = Vec::new();
                    for (cell_opt, is_add) in [(left.as_ref(), false), (right.as_ref(), true)] {
                        let Some(cell) = cell_opt else {
                            continue;
                        };
                        let clean = sanitize_diff_text(&cell.text);
                        let char_len = clean.chars().count();
                        let fg = if is_add {
                            palette.added_fg
                        } else {
                            palette.removed_fg
                        };
                        let bg = if is_add {
                            palette.added_bg
                        } else {
                            palette.removed_bg
                        };
                        let emph_bg = if is_add {
                            palette.added_emphasis
                        } else {
                            palette.removed_emphasis
                        };
                        let emphasis = edges.and_then(|(pre, suf)| {
                            let end = char_len.saturating_sub(suf);
                            if end > pre {
                                emph_bg.map(|c| (pre, end, c))
                            } else {
                                None
                            }
                        });
                        let highlighted =
                            highlight_split_text(&clean, lang, opts.theme, bg, emphasis);
                        let wrapped = wrap_styled_spans(highlighted, wide_content_w);
                        let fill_style = bg.map_or(Style::default(), |c| Style::default().bg(c));
                        let gutter_style = bg.map_or(fg, |c| fg.bg(c));
                        let num_label = if opts.numbered {
                            let s = cell.num.map_or(String::new(), |n| n.to_string());
                            format!("{s:<num_width$} ")
                        } else {
                            " ".to_string()
                        };
                        for (idx, chunk) in wrapped.into_iter().enumerate() {
                            let mut spans = Vec::new();
                            if idx == 0 {
                                spans.push(Span::styled(bar_glyph.to_string(), gutter_style));
                                spans.push(Span::styled(num_label.clone(), gutter_style));
                            } else {
                                spans.push(Span::styled(" ".repeat(gutter_w), fill_style));
                            }
                            spans.extend(fit_spans_exact(chunk, wide_content_w, fill_style));
                            out_lines.push(Line::from(spans));
                        }
                    }
                    rendered_rows.push(RenderedSplitRow {
                        lines: out_lines,
                        changed: true,
                    });
                } else {
                    let render_cell = |cell_opt: Option<&SplitCell>,
                                       is_add: bool|
                     -> Vec<Span<'static>> {
                        let Some(cell) = cell_opt else {
                            return vec![Span::raw(" ".repeat(pane_w))];
                        };
                        let clean = sanitize_diff_text(&cell.text);
                        let char_len = clean.chars().count();
                        let fg = if !cell.changed {
                            palette.context_fg
                        } else if is_add {
                            palette.added_fg
                        } else {
                            palette.removed_fg
                        };
                        let bg = if !cell.changed {
                            None
                        } else if is_add {
                            palette.added_bg
                        } else {
                            palette.removed_bg
                        };
                        let emph_bg = if is_add {
                            palette.added_emphasis
                        } else {
                            palette.removed_emphasis
                        };
                        let emphasis = if cell.changed {
                            edges.and_then(|(pre, suf)| {
                                let end = char_len.saturating_sub(suf);
                                if end > pre {
                                    emph_bg.map(|c| (pre, end, c))
                                } else {
                                    None
                                }
                            })
                        } else {
                            None
                        };
                        let fill_style = bg.map_or(Style::default(), |c| Style::default().bg(c));
                        let gutter_style = bg.map_or(fg, |c| fg.bg(c));
                        let mut spans = Vec::new();
                        spans.push(Span::styled(
                            if cell.changed { bar_glyph } else { " " }.to_string(),
                            gutter_style,
                        ));
                        if opts.numbered {
                            let s = cell.num.map_or(String::new(), |n| n.to_string());
                            spans.push(Span::styled(format!("{s:<num_width$} "), gutter_style));
                        } else {
                            spans.push(Span::styled(" ".to_string(), gutter_style));
                        }
                        let body = highlight_split_text(&clean, lang, opts.theme, bg, emphasis);
                        spans.extend(fit_spans_exact(body, content_w, fill_style));
                        spans
                    };

                    let mut line_spans = render_cell(left.as_ref(), false);
                    line_spans.push(Span::styled(sep_str.to_string(), palette.context_fg));
                    line_spans.extend(render_cell(right.as_ref(), true));
                    let changed = left.as_ref().is_some_and(|c| c.changed)
                        || right.as_ref().is_some_and(|c| c.changed);
                    rendered_rows.push(RenderedSplitRow {
                        lines: vec![Line::from(line_spans)],
                        changed,
                    });
                }
            }
        }
    }

    let mut out = Vec::new();
    out.push(render_split_summary(
        added_count,
        removed_count,
        opts.width,
        &palette,
        opts.ascii,
    ));

    let (slice, above, below) = clip_split_rows(&rendered_rows, opts.max_lines);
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
        let total = rows.len();
        let more = format!("{below} more line{}", if below == 1 { "" } else { "s" });
        if opts.show_expand_hint {
            out.push(Line::from(vec![
                Span::styled(
                    format!("{ell} ({more}, {total} total, "),
                    palette.context_fg,
                ),
                Span::styled(opts.expand_hint.to_string(), opts.theme.fg(FgToken::Dim)),
                Span::styled(" to expand)", palette.context_fg),
            ]));
        } else {
            out.push(Line::from(Span::styled(
                format!("{ell} ({more}, {total} total)"),
                palette.context_fg,
            )));
        }
    }
    Some(out)
}
