//! Pi-compatible line-numbered context diff formatting (`+12 ...`, `-12 ...`, ` 11 ...`, `    ...`).

use similar::ChangeTag;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextDiff {
    pub diff: String,
    pub first_changed_line: Option<usize>,
}

/// A 0-based half-open line span `[old_start..old_end)` in the original file replaced by `new_len` lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineEditSpan {
    pub old_start: usize,
    pub old_end: usize,
    pub new_len: usize,
}

const LINE_DIFF_WINDOW_MARGIN: usize = 64;

fn count_lines(text: &str) -> usize {
    text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1
}

fn join_lines_with_trailing_lf(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let total_bytes: usize = lines.iter().map(|line| line.len() + 1).sum();
    let mut out = String::with_capacity(total_bytes);
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn reconstruct_full_text(lines: &[String], trailing_newline: bool) -> String {
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    out
}

/// Generate a Pi-compatible line-numbered diff by diffing only windows around known line edits.
pub fn generate_windowed_line_diff(
    old_lines: &[String],
    new_lines: &[String],
    trailing_newline: bool,
    edits: &[LineEditSpan],
    context: usize,
) -> ContextDiff {
    generate_windowed_line_diff_with_margin(
        old_lines,
        new_lines,
        trailing_newline,
        edits,
        context,
        context.saturating_add(LINE_DIFF_WINDOW_MARGIN),
    )
}

fn generate_windowed_line_diff_with_margin(
    old_lines: &[String],
    new_lines: &[String],
    trailing_newline: bool,
    edits: &[LineEditSpan],
    context: usize,
    margin: usize,
) -> ContextDiff {
    if edits.is_empty() || old_lines.is_empty() || new_lines.is_empty() {
        let old = reconstruct_full_text(old_lines, trailing_newline);
        let new = reconstruct_full_text(new_lines, trailing_newline);
        return generate_context_diff(&old, &new, context);
    }

    let margin = margin.max(context.saturating_add(1));
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|span| (span.old_start, span.old_end));

    #[derive(Clone, Copy, Debug)]
    struct MergedWindow {
        old_start: usize,
        old_end: usize,
        new_start: usize,
        new_end: usize,
    }

    let mut windows: Vec<MergedWindow> = Vec::new();
    let mut line_delta: isize = 0;

    for span in sorted {
        if span.old_end < span.old_start || span.old_end > old_lines.len() {
            let old = reconstruct_full_text(old_lines, trailing_newline);
            let new = reconstruct_full_text(new_lines, trailing_newline);
            return generate_context_diff(&old, &new, context);
        }
        let win_old_start = span.old_start.saturating_sub(margin);
        let win_old_end = span.old_end.saturating_add(margin).min(old_lines.len());
        let span_delta = span.new_len as isize - (span.old_end - span.old_start) as isize;
        let after_delta = line_delta + span_delta;

        let Some(win_new_end) = win_old_end
            .checked_add_signed(after_delta)
            .filter(|&end| end <= new_lines.len())
        else {
            let old = reconstruct_full_text(old_lines, trailing_newline);
            let new = reconstruct_full_text(new_lines, trailing_newline);
            return generate_context_diff(&old, &new, context);
        };

        if let Some(prev) = windows
            .last_mut()
            .filter(|prev| win_old_start <= prev.old_end)
        {
            prev.old_end = prev.old_end.max(win_old_end);
            let Some(merged_new_end) = prev
                .old_end
                .checked_add_signed(after_delta)
                .filter(|&end| end <= new_lines.len())
            else {
                let old = reconstruct_full_text(old_lines, trailing_newline);
                let new = reconstruct_full_text(new_lines, trailing_newline);
                return generate_context_diff(&old, &new, context);
            };
            prev.new_end = merged_new_end;
        } else {
            let Some(win_new_start) = win_old_start
                .checked_add_signed(line_delta)
                .filter(|&start| start <= win_new_end)
            else {
                let old = reconstruct_full_text(old_lines, trailing_newline);
                let new = reconstruct_full_text(new_lines, trailing_newline);
                return generate_context_diff(&old, &new, context);
            };
            windows.push(MergedWindow {
                old_start: win_old_start,
                old_end: win_old_end,
                new_start: win_new_start,
                new_end: win_new_end,
            });
        }

        line_delta = after_delta;
    }

    let old_count_for_width = old_lines.len() + usize::from(trailing_newline);
    let new_count_for_width = new_lines.len() + usize::from(trailing_newline);
    let width = old_count_for_width
        .max(new_count_for_width)
        .max(1)
        .to_string()
        .len();
    let skip_marker = format!(" {}...", " ".repeat(width));

    let mut output = Vec::new();
    let mut first_changed_line = None;
    for win in windows {
        let old_sub = join_lines_with_trailing_lf(&old_lines[win.old_start..win.old_end]);
        let new_sub = join_lines_with_trailing_lf(&new_lines[win.new_start..win.new_end]);
        let (mut shown, first) = generate_diff_with_offsets(
            &old_sub,
            &new_sub,
            win.old_start + 1,
            win.new_start + 1,
            width,
            context,
        );
        first_changed_line = first_changed_line.or(first);
        if output.last() == Some(&skip_marker) && shown.first() == Some(&skip_marker) {
            shown.remove(0);
        }
        output.extend(shown);
    }

    ContextDiff {
        diff: output.join("\n"),
        first_changed_line,
    }
}

/// Generate a Pi-compatible line-numbered diff with `context` surrounding unchanged lines.
pub fn generate_context_diff(old: &str, new: &str, context: usize) -> ContextDiff {
    let width = count_lines(old).max(count_lines(new)).to_string().len();
    let (lines, first_changed_line) = generate_diff_with_offsets(old, new, 1, 1, width, context);
    ContextDiff {
        diff: lines.join("\n"),
        first_changed_line,
    }
}

pub fn generate_diff_with_offsets(
    old: &str,
    new: &str,
    old_start_line: usize,
    new_start_line: usize,
    width: usize,
    context: usize,
) -> (Vec<String>, Option<usize>) {
    let old_lines = count_lines(old);
    let new_lines = count_lines(new);
    let diff = if old_lines.max(new_lines) > 10_000 {
        let algorithm = if old_lines.min(new_lines) <= 256 {
            similar::Algorithm::Lcs
        } else {
            similar::Algorithm::Patience
        };
        similar::TextDiff::configure()
            .algorithm(algorithm)
            .diff_lines(old, new)
    } else {
        similar::TextDiff::from_lines(old, new)
    };
    let changes = diff
        .iter_all_changes()
        .map(|change| {
            (
                change.tag(),
                change.value().trim_end_matches('\n').to_string(),
            )
        })
        .collect::<Vec<_>>();
    let mut old_line = old_start_line;
    let mut new_line = new_start_line;
    let mut first = None;
    let mut out = Vec::new();
    let mut equal = Vec::new();
    let flush = |equal: &mut Vec<(usize, usize, String)>,
                 before: bool,
                 after: bool,
                 out: &mut Vec<String>| {
        if equal.is_empty() {
            return;
        }
        let len = equal.len();
        let marker = |out: &mut Vec<String>| out.push(format!(" {}...", " ".repeat(width)));
        let lines = |range: std::ops::Range<usize>, out: &mut Vec<String>| {
            for index in range {
                let (line, _, text) = &equal[index];
                out.push(format!(" {line:>width$} {text}"));
            }
        };
        if before && after {
            if len <= context * 2 {
                lines(0..len, out);
            } else {
                lines(0..context, out);
                marker(out);
                lines(len - context..len, out);
            }
        } else if before {
            lines(0..len.min(context), out);
            if len > context {
                marker(out);
            }
        } else if after {
            if len > context {
                marker(out);
            }
            lines(len.saturating_sub(context)..len, out);
        }
        equal.clear();
    };
    let mut last_change = false;
    for (tag, text) in &changes {
        if *tag == ChangeTag::Equal {
            equal.push((old_line, new_line, text.clone()));
            old_line += 1;
            new_line += 1;
            continue;
        }
        flush(&mut equal, last_change, true, &mut out);
        first.get_or_insert(new_line);
        match tag {
            ChangeTag::Delete => {
                out.push(format!("-{old_line:>width$} {text}"));
                old_line += 1;
            }
            ChangeTag::Insert => {
                out.push(format!("+{new_line:>width$} {text}"));
                new_line += 1;
            }
            ChangeTag::Equal => {}
        }
        last_change = true;
    }
    flush(&mut equal, last_change, false, &mut out);
    (out, first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_diff_formats_line_numbers_and_ellipsis_markers() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nb\nC\nd\ne\nf\ng\nH\n";
        let result = generate_context_diff(old, new, 1);
        assert_eq!(result.first_changed_line, Some(3));
        assert!(result.diff.contains("-3 c"));
        assert!(result.diff.contains("+3 C"));
        assert!(result.diff.contains("  ..."));
        assert!(result.diff.contains("-8 h"));
        assert!(result.diff.contains("+8 H"));
    }

    #[test]
    fn windowed_line_diff_matches_full_context_diff_across_separated_and_merged_hunks() {
        let old_lines = (1..=500)
            .map(|idx| format!("fn item_{idx}() -> usize {{ {idx} }}"))
            .collect::<Vec<_>>();
        let mut new_lines = old_lines.clone();
        // 1. Replace line 10 (index 9) with 2 lines (+1 delta)
        new_lines.splice(
            9..10,
            vec![
                "fn item_10_updated() -> usize {".to_string(),
                "    100".to_string(),
                "}".to_string(),
            ],
        );
        // 2. Replace line 14 (was index 13, now index 15 after +2 delta) with 1 line (merged window)
        new_lines[15] = "fn item_14() -> usize { 1400 }".to_string();
        // 3. Append after line 420 (was index 419 -> old_start 420, now 422) (distant separate window)
        new_lines.splice(422..422, vec!["// appended note".to_string()]);

        let edits = vec![
            LineEditSpan {
                old_start: 9,
                old_end: 10,
                new_len: 3,
            },
            LineEditSpan {
                old_start: 13,
                old_end: 14,
                new_len: 1,
            },
            LineEditSpan {
                old_start: 420,
                old_end: 420,
                new_len: 1,
            },
        ];

        let old_full = reconstruct_full_text(&old_lines, true);
        let new_full = reconstruct_full_text(&new_lines, true);
        let expected = generate_context_diff(&old_full, &new_full, 4);
        let actual = generate_windowed_line_diff(&old_lines, &new_lines, true, &edits, 4);
        assert_eq!(actual, expected);
    }
}
