//! Full-buffer transcript selection cleaner (`tidy.cleanCopy`).
//!
//! Direct Rust port of `pi-tidy`'s `src/clean-copy.ts`. Classifies the full visible screen buffer
//! before cleaning the selected row range so drags that start or end strictly inside a rounded
//! frame or rail still strip borders, insets, code-block rules, and copy chips while preserving
//! file paths on top edges and leaving tables or ordinary text byte-identical.

use std::collections::{HashMap, HashSet};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::icons::{COPIED_CHIP, COPIED_WORD, COPY_CHIP, COPY_WORD};

const USER_RAIL_GLYPH: char = '│';
const CHIP_LABELS: [&str; 4] = [COPY_CHIP, COPIED_CHIP, COPY_WORD, COPIED_WORD];

/// Cleaned content of one transcript row (`None` means the row is pure chrome and dropped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanedRow {
    pub text: String,
    /// Display columns removed from the row's left edge.
    pub left_trim: usize,
}

/// Strip ANSI CSI, OSC, and 2-byte ESC terminal sequences from a line.
pub fn strip_terminal_sequences(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ params intermediates final(0x40..=0x7E)
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL | ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    i += 1;
                }
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Display width of a plain (sequence-free) string in terminal cells.
fn visible_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Slice a string starting after `skip_cols` display columns.
fn slice_from_col(s: &str, skip_cols: usize) -> &str {
    if skip_cols == 0 {
        return s;
    }
    let mut cols = 0usize;
    for (idx, ch) in s.char_indices() {
        if cols >= skip_cols {
            return &s[idx..];
        }
        cols += UnicodeWidthChar::width(ch).unwrap_or(0);
    }
    ""
}

/// Slice a string by display columns `[start_col, start_col + max_cols)`.
fn slice_by_col(s: &str, start_col: usize, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let end_col = start_col.saturating_add(max_cols);
    let mut cols = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cols >= end_col {
            break;
        }
        if cols >= start_col {
            if cols.saturating_add(w) > end_col {
                break;
            }
            out.push(ch);
        }
        cols += w;
    }
    out
}

/// Leading hang prefix (`^[│ ]*`): returns `(byte_len, col_width)`.
fn hang_prefix(raw: &str) -> (usize, usize) {
    let mut bytes = 0usize;
    let mut cols = 0usize;
    for ch in raw.chars() {
        if ch == '│' || ch == ' ' {
            bytes += ch.len_utf8();
            cols += 1;
        } else {
            break;
        }
    }
    (bytes, cols)
}

/// Matches `^─*(?: [^─]+ ─+)*$` (when `require_label == false`) or `^─*(?: [^─]+ ─+)+$`
/// (when `require_label == true`).
fn matches_rule_segments(mut rest: &str, require_label: bool) -> bool {
    rest = rest.trim_start_matches('─');
    let mut groups = 0usize;
    while !rest.is_empty() {
        let Some(after_space) = rest.strip_prefix(' ') else {
            return false;
        };
        let Some(rule_idx) = after_space.find('─') else {
            return false;
        };
        let label_with_space = &after_space[..rule_idx];
        // Needs `[^─]+ ` — at least 1 non-'─' char followed by a space before '─'.
        if !label_with_space.ends_with(' ') || label_with_space.len() <= 1 {
            return false;
        }
        let after_label = &after_space[rule_idx..];
        let trimmed = after_label.trim_start_matches('─');
        if trimmed.len() == after_label.len() {
            return false;
        }
        rest = trimmed;
        groups += 1;
    }
    !require_label || groups > 0
}

/// Matches `/^[╭├]─*(?: [^─]+ ─+)*╮$/`.
fn is_frame_open(edge: &str) -> bool {
    let Some(rest) = edge
        .strip_prefix('╭')
        .or_else(|| edge.strip_prefix('├'))
        .and_then(|s| s.strip_suffix('╮'))
    else {
        return false;
    };
    matches_rule_segments(rest, false)
}

/// Matches `/^[╰├]─*╯$/`.
fn is_frame_close(edge: &str) -> bool {
    let Some(rest) = edge
        .strip_prefix('╰')
        .or_else(|| edge.strip_prefix('├'))
        .and_then(|s| s.strip_suffix('╯'))
    else {
        return false;
    };
    rest.chars().all(|ch| ch == '─')
}

/// Matches `/^[─├]─*(?: [^─]+ ─+)+$/`.
fn is_labeled_rule(edge: &str) -> bool {
    let Some(rest) = edge.strip_prefix('─').or_else(|| edge.strip_prefix('├')) else {
        return false;
    };
    matches_rule_segments(rest, true)
}

/// Matches `/^╰?─+$/`.
fn is_rail_close(edge: &str) -> bool {
    let rest = edge.strip_prefix('╰').unwrap_or(edge);
    !rest.is_empty() && rest.chars().all(|ch| ch == '─')
}

/// Strip outer frame corners/rails from a code-block rule candidate (`code-blocks.ts:ruleCells`).
fn rule_cells(line: &str) -> &str {
    let mut s = line;
    if let Some(rest) = s
        .strip_prefix('╭')
        .or_else(|| s.strip_prefix('├'))
        .or_else(|| s.strip_prefix('╰'))
        .or_else(|| s.strip_prefix('│'))
    {
        s = rest
            .chars()
            .next()
            .filter(|ch| ch.is_whitespace())
            .map_or(rest, |ch| &rest[ch.len_utf8()..]);
    }
    if let Some(rest) = s.strip_suffix('┤').or_else(|| s.strip_suffix('│')) {
        s = rest
            .chars()
            .next_back()
            .filter(|ch| ch.is_whitespace())
            .map_or(rest, |ch| &rest[..rest.len() - ch.len_utf8()]);
    }
    s.trim()
}

/// Matches `/^─+ [^\s─]+ (?:󰆒||copy|copied) ─*$/` on `rule_cells(line)`.
fn is_open_rule(line: &str) -> bool {
    let cells = rule_cells(line);
    let after_lead = cells.trim_start_matches('─');
    if after_lead.len() == cells.len() {
        return false;
    }
    let Some(after_sp) = after_lead.strip_prefix(' ') else {
        return false;
    };
    let Some((lang, after_lang)) = after_sp.split_once(' ') else {
        return false;
    };
    if lang.is_empty() || lang.contains('─') || lang.chars().any(char::is_whitespace) {
        return false;
    }
    for chip in CHIP_LABELS {
        if let Some(rest) = after_lang.strip_prefix(chip)
            && let Some(tail) = rest.strip_prefix(' ')
            && tail.chars().all(|ch| ch == '─')
        {
            return true;
        }
    }
    false
}

/// Matches `/^─+$/` on `rule_cells(line)`.
fn is_rule_only(line: &str) -> bool {
    let cells = rule_cells(line);
    !cells.is_empty() && cells.chars().all(|ch| ch == '─')
}

/// Matches minimal left-bracket code-block headers emitted by tidy:
/// - `╭─ <lang> <chip>` or `╭─ <chip>` (Unicode -> bar `'│'`, close `"╰─"`)
/// - `+- <lang> <chip>` or `+- <chip>` (ASCII -> bar `'|'`, close `"+-"`)
fn bracket_code_open(trimmed: &str) -> Option<(char, &'static str)> {
    let (rest, bar_ch, close_cap) = if let Some(rest) = trimmed.strip_prefix("╭─ ") {
        (rest, '│', "╰─")
    } else {
        let rest = trimmed.strip_prefix("+- ")?;
        (rest, '|', "+-")
    };
    if CHIP_LABELS.contains(&rest) {
        return Some((bar_ch, close_cap));
    }
    let (lang, chip) = rest.split_once(' ')?;
    if lang.is_empty()
        || lang.contains('─')
        || lang.chars().any(char::is_whitespace)
        || !CHIP_LABELS.contains(&chip)
    {
        return None;
    }
    Some((bar_ch, close_cap))
}

/// Returns `(trimmed_content, screen_col)` of the first non-hang token inside a row, unwrapping an
/// enclosing closed rounded frame when present.
fn row_bracket_candidate(raw: &str, frame: Option<(usize, usize)>) -> (&str, usize) {
    if let Some((left, inset)) = frame {
        let framed = slice_from_col(raw, left).trim_end();
        if let Some(inner) = framed
            .strip_prefix(USER_RAIL_GLYPH)
            .and_then(|s| s.strip_suffix(USER_RAIL_GLYPH))
        {
            let body = if inset == 1 {
                inner.strip_prefix(' ').unwrap_or(inner)
            } else {
                inner
            };
            let (hang_bytes, hang_cols) = hang_prefix(body);
            return (body[hang_bytes..].trim_end(), left + 1 + inset + hang_cols);
        }
    }
    let (hang_bytes, hang_cols) = hang_prefix(raw);
    (raw[hang_bytes..].trim_end(), hang_cols)
}

/// Strips the vertical bar (`│ ` or `│`, or ASCII `| ` / `|`) from a body row of a left-bracket
/// code block, updating `left_trim` when the bar sits at the row's leading edge.
fn strip_code_bracket_bar(mut entry: CleanedRow, bar_col: usize, bar_ch: char) -> CleanedRow {
    if bar_col < entry.left_trim {
        return entry;
    }
    let rel_col = bar_col - entry.left_trim;
    let bar_w = UnicodeWidthChar::width(bar_ch).unwrap_or(1);
    let prefix = slice_by_col(&entry.text, 0, rel_col);
    let rest = slice_from_col(&entry.text, rel_col);
    let Some(after_bar) = rest.strip_prefix(bar_ch) else {
        return entry;
    };
    let (stripped, bar_cols) = if let Some(after_space) = after_bar.strip_prefix(' ') {
        (after_space, bar_w + 1)
    } else if after_bar.trim_end().is_empty() {
        ("", bar_w)
    } else {
        (after_bar, bar_w)
    };
    if prefix.chars().all(|c| c == ' ') {
        entry.text = stripped.to_string();
        entry.left_trim = bar_col + bar_cols;
    } else {
        let mut combined = String::with_capacity(prefix.len() + stripped.len());
        combined.push_str(&prefix);
        combined.push_str(stripped);
        entry.text = combined;
    }
    entry
}

fn is_pua_icon(ch: char) -> bool {
    matches!(ch as u32, 0xE000..=0xF8FF | 0xF0000..=0xFFFFF)
}

/// Matches `/(^|\s)(~[^\s]*|[^\s]*\/[^\s]*)$/`.
fn names_path(label: &str) -> bool {
    let Some(last) = label.split_whitespace().next_back() else {
        return false;
    };
    last.starts_with('~') || last.contains('/')
}

/// Extracts a path-bearing top-edge label and its display-column offset from the edge's start.
fn edge_label(edge: &str) -> Option<(String, usize)> {
    let mut lead_bytes = 0usize;
    let mut chars = edge.chars();
    let first = chars.next()?;
    if !matches!(first, '╭' | '├' | '─') {
        return None;
    }
    lead_bytes += first.len_utf8();
    for ch in chars {
        if ch == '─' || ch == ' ' {
            lead_bytes += ch.len_utf8();
        } else {
            break;
        }
    }
    let lead = &edge[..lead_bytes];
    let rest = &edge[lead_bytes..];

    // Strip leading Nerd Font PUA icon groups (`^(?:[\uE000-\uF8FF\u{F0000}-\u{FFFFF}]+\s*)+`).
    let mut icon_bytes = 0usize;
    let mut pos = 0usize;
    while pos < rest.len() {
        let mut pua_end = pos;
        for ch in rest[pos..].chars() {
            if is_pua_icon(ch) {
                pua_end += ch.len_utf8();
            } else {
                break;
            }
        }
        if pua_end == pos {
            break;
        }
        let mut ws_end = pua_end;
        for ch in rest[pua_end..].chars() {
            if ch.is_whitespace() {
                ws_end += ch.len_utf8();
            } else {
                break;
            }
        }
        icon_bytes = ws_end;
        pos = ws_end;
    }
    let icons = &rest[..icon_bytes];
    let mut text = &rest[icon_bytes..];
    // Strip trailing `[─ ]*╮?$`.
    text = text.strip_suffix('╮').unwrap_or(text);
    text = text.trim_end_matches(['─', ' ']);

    for chip in CHIP_LABELS {
        if let Some(stripped) = text
            .strip_suffix(chip)
            .and_then(|before| before.strip_suffix(' '))
        {
            text = stripped;
            break;
        }
    }

    if !names_path(text) {
        return None;
    }
    Some((text.to_string(), visible_width(lead) + visible_width(icons)))
}

/// Strip a blockquote copy chip either in front of `│` (`^(?:󰆒|) ?│`, rail/unframed)
/// or trailing at the end of a blockquote row (`^│.* (?:󰆒|)$`, closed frame).
fn without_quote_chip(mut entry: CleanedRow) -> CleanedRow {
    for chip in [COPY_CHIP, COPIED_CHIP] {
        if let Some(after_chip) = entry.text.strip_prefix(chip) {
            if after_chip.starts_with('│') {
                return CleanedRow {
                    text: after_chip.to_string(),
                    left_trim: entry.left_trim + visible_width(chip),
                };
            }
            if let Some(after_space) = after_chip.strip_prefix(' ')
                && after_space.starts_with('│')
            {
                return CleanedRow {
                    text: after_space.to_string(),
                    left_trim: entry.left_trim + visible_width(chip) + 1,
                };
            }
        }
    }
    if entry.text.starts_with('│') {
        let trimmed = entry.text.trim_end();
        for chip in [COPY_CHIP, COPIED_CHIP] {
            if let Some(before_chip) = trimmed.strip_suffix(chip)
                && let Some(before_space) = before_chip.strip_suffix(' ')
            {
                entry.text = before_space.to_string();
                return entry;
            }
        }
    }
    entry
}

/// Classify the entire screen buffer, then clean rows in `[start_row, end_row]` (inclusive).
///
/// Returns `(rows, changed)` where `changed == false` indicates no selected row carried tidy
/// chrome and the caller should keep the verbatim selection.
pub fn clean_transcript_rows(
    lines: &[&str],
    start_row: usize,
    end_row: usize,
) -> (Vec<Option<CleanedRow>>, bool) {
    if lines.is_empty() || start_row > end_row || start_row >= lines.len() {
        return (Vec::new(), false);
    }
    let end_row = end_row.min(lines.len() - 1);
    let plain: Vec<String> = lines
        .iter()
        .map(|line| strip_terminal_sequences(line))
        .collect();

    let mut dropped = HashSet::<usize>::new();
    let mut frame_rows = HashMap::<usize, (usize, usize)>::new();
    let mut label_rows = HashMap::<usize, CleanedRow>::new();
    let mut rail_rows = HashMap::<usize, usize>::new();

    // Pass 1: Rounded frames. Edges pair by display width and hang column; inner frames pair first.
    let mut open: Vec<(usize, usize, usize)> = Vec::new();
    for (row, raw) in plain.iter().enumerate() {
        let (hang_bytes, left) = hang_prefix(raw);
        let edge = raw[hang_bytes..].trim_end();
        if is_frame_open(edge) {
            open.push((row, visible_width(edge), left));
        } else if is_frame_close(edge) {
            let width = visible_width(edge);
            let Some(&(top_row, top_width, top_left)) = open.last() else {
                continue;
            };
            if top_width != width || top_left != left {
                continue;
            }
            open.pop();
            dropped.insert(row);
            let top_edge = slice_from_col(&plain[top_row], top_left).trim_end();
            if let Some((label_text, offset)) = edge_label(top_edge) {
                label_rows.insert(
                    top_row,
                    CleanedRow {
                        text: label_text,
                        left_trim: top_left + offset,
                    },
                );
            } else {
                dropped.insert(top_row);
            }
            let inset = usize::from(
                ((top_row + 1)..row)
                    .all(|inner| slice_from_col(&plain[inner], left).starts_with("│ ")),
            );
            for inner in (top_row + 1)..row {
                frame_rows.insert(inner, (left, inset));
            }
        }
    }

    // Pass 2: Code-block headers, footers, and left-bracket bars.
    let mut code_bracket_bars = HashMap::<usize, (usize, char)>::new();
    for row in 0..plain.len() {
        if dropped.contains(&row) {
            continue;
        }
        let frame_ctx = frame_rows.get(&row).copied();
        let (candidate, bar_col) = row_bracket_candidate(&plain[row], frame_ctx);
        if let Some((bar_ch, close_cap)) = bracket_code_open(candidate) {
            let mut matched_close = None;
            for (below, below_raw) in plain.iter().enumerate().skip(row + 1) {
                if frame_rows.get(&below).copied() != frame_ctx {
                    break;
                }
                let (below_candidate, below_col) = row_bracket_candidate(below_raw, frame_ctx);
                if below_col == bar_col && below_candidate == close_cap {
                    matched_close = Some(below);
                    break;
                }
                if !slice_from_col(below_raw, bar_col).starts_with(bar_ch) {
                    break;
                }
            }
            if let Some(close_row) = matched_close {
                dropped.insert(row);
                dropped.insert(close_row);
                for mid in (row + 1)..close_row {
                    code_bracket_bars.insert(mid, (bar_col, bar_ch));
                }
                continue;
            }
        }
        if !is_open_rule(&plain[row]) {
            continue;
        }
        dropped.insert(row);
        for (below, candidate) in plain.iter().enumerate().skip(row + 1) {
            if is_rule_only(candidate) {
                dropped.insert(below);
                break;
            }
        }
    }

    // Pass 3: Rails (`tidy.style == "rail"`).
    let mut tops: Vec<(usize, usize, usize)> = Vec::new();
    for (row, raw) in plain.iter().enumerate() {
        if dropped.contains(&row) || frame_rows.contains_key(&row) || label_rows.contains_key(&row)
        {
            continue;
        }
        let (hang_bytes, left) = hang_prefix(raw);
        let edge = raw[hang_bytes..].trim_end();
        if is_labeled_rule(edge) {
            tops.push((row, visible_width(edge), left));
            continue;
        }
        if !is_rail_close(edge) {
            continue;
        }
        let width = visible_width(edge);
        let Some(pos) = tops
            .iter()
            .rposition(|&(_, top_width, top_left)| top_width == width && top_left == left)
        else {
            continue;
        };
        let (top_row, _, top_left) = tops[pos];
        tops.truncate(pos);
        dropped.insert(row);
        let top_edge = slice_from_col(&plain[top_row], top_left).trim_end();
        if let Some((label_text, offset)) = edge_label(top_edge) {
            label_rows.insert(
                top_row,
                CleanedRow {
                    text: label_text,
                    left_trim: top_left + offset,
                },
            );
        } else {
            dropped.insert(top_row);
        }
        let body: Vec<usize> = ((top_row + 1)..row)
            .filter(|inner| !dropped.contains(inner))
            .collect();
        let inset = usize::from(body.iter().all(|&inner| {
            let after_side = slice_from_col(&plain[inner], left + 1).trim_end();
            after_side.is_empty() || after_side.starts_with(' ')
        }));
        for inner in body {
            rail_rows.insert(inner, left + 1 + inset);
        }
    }

    let mut rows = Vec::with_capacity(end_row - start_row + 1);
    let mut changed = false;
    for (row, text) in plain.iter().enumerate().take(end_row + 1).skip(start_row) {
        if dropped.contains(&row) {
            rows.push(None);
            changed = true;
            continue;
        }
        if let Some(label) = label_rows.get(&row) {
            rows.push(Some(label.clone()));
            changed = true;
            continue;
        }
        if let Some(&(left, inset)) = frame_rows.get(&row) {
            let framed = slice_from_col(text, left).trim_end();
            if let Some(inner) = framed
                .strip_prefix(USER_RAIL_GLYPH)
                .and_then(|s| s.strip_suffix(USER_RAIL_GLYPH))
            {
                let body = if inset == 1 {
                    inner.strip_prefix(' ').unwrap_or(inner)
                } else {
                    inner
                };
                let entry = CleanedRow {
                    text: body.to_string(),
                    left_trim: left + 1 + inset,
                };
                let entry = if let Some(&(bar_col, bar_ch)) = code_bracket_bars.get(&row) {
                    strip_code_bracket_bar(entry, bar_col, bar_ch)
                } else {
                    without_quote_chip(entry)
                };
                rows.push(Some(entry));
                changed = true;
                continue;
            }
        }
        if let Some(&cut) = rail_rows.get(&row) {
            let body = slice_from_col(text, cut).to_string();
            let entry = CleanedRow {
                text: body,
                left_trim: cut,
            };
            let entry = if let Some(&(bar_col, bar_ch)) = code_bracket_bars.get(&row) {
                strip_code_bracket_bar(entry, bar_col, bar_ch)
            } else {
                without_quote_chip(entry)
            };
            rows.push(Some(entry));
            changed = true;
            continue;
        }
        let base_row = CleanedRow {
            text: text.clone(),
            left_trim: 0,
        };
        let plain_row = if let Some(&(bar_col, bar_ch)) = code_bracket_bars.get(&row) {
            strip_code_bracket_bar(base_row, bar_col, bar_ch)
        } else {
            without_quote_chip(base_row)
        };
        if plain_row.text != *text || plain_row.left_trim != 0 {
            changed = true;
        }
        rows.push(Some(plain_row));
    }

    (rows, changed)
}

/// Clean a screen selection over the full visible buffer `lines`.
///
/// `start_row`/`end_row` are 0-based inclusive row indices into `lines`.
/// `start_col` is the 0-based inclusive display column on `start_row`, and `end_col_excl` is the
/// 0-based exclusive display column on `end_row`.
///
/// Returns `None` when no selected row carried tidy chrome (caller should keep verbatim text).
/// Returns `Some(String::new())` when the selection covered only chrome.
pub fn clean_selected_rows(
    lines: &[&str],
    start_row: usize,
    start_col: usize,
    end_row: usize,
    end_col_excl: usize,
) -> Option<String> {
    let (rows, changed) = clean_transcript_rows(lines, start_row, end_row);
    if !changed {
        return None;
    }

    let mut out = Vec::new();
    for (idx, entry) in rows.into_iter().enumerate() {
        let Some(entry) = entry else {
            continue;
        };
        let row = start_row + idx;
        let row_width = visible_width(&entry.text);
        let col_start = if row == start_row {
            start_col.saturating_sub(entry.left_trim)
        } else {
            0
        };
        let col_end = if row == end_row {
            end_col_excl.saturating_sub(entry.left_trim).min(row_width)
        } else {
            row_width
        };
        let sliced = slice_by_col(&entry.text, col_start, col_end.saturating_sub(col_start));
        out.push(sliced.trim_end().to_string());
    }
    Some(out.join("\n"))
}

/// Standalone helper that strips tidy chrome from a multi-line string without external screen
/// context. Selections without tidy chrome are returned untouched.
pub fn clean_copy_text(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.is_empty() {
        return text.to_string();
    }
    let (rows, changed) = clean_transcript_rows(&lines, 0, lines.len() - 1);
    if !changed {
        return text.to_string();
    }
    rows.into_iter()
        .flatten()
        .map(|row| row.text.trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_rounded_frame_and_preserves_top_edge_file_path() {
        let lines = vec![
            "╭─ 󰈙 read ~/src/main.rs 󰆒 ──╮",
            "│ fn main() {}               │",
            "│ // done                    │",
            "╰────────────────────────────╯",
        ];
        // Width of line 0 vs line 3: align them properly for the box test.
        let top = "╭─ \u{f0219} read ~/src/main.rs \u{f0192} ──╮";
        let top_w = visible_width(top);
        let bot = format!("╰{}╯", "─".repeat(top_w - 2));
        let pad_line = |body: &str| {
            let pad = top_w - 2 - 1 - visible_width(body);
            format!("│ {body}{}│", " ".repeat(pad))
        };
        let buf = [
            top.to_string(),
            pad_line("fn main() {}"),
            pad_line("// done"),
            bot,
        ];
        let refs: Vec<&str> = buf.iter().map(String::as_str).collect();
        let _ = lines;

        // Selecting all rows keeps the path label and strips corners, icons, chip, and sides.
        let all = clean_selected_rows(&refs, 0, 0, 3, top_w).unwrap();
        assert_eq!(all, "read ~/src/main.rs\nfn main() {}\n// done");

        // Partial drag strictly inside the frame (rows 1..=2) still strips the right/left borders!
        let inner = clean_selected_rows(&refs, 1, 5, 2, 9).unwrap();
        assert_eq!(inner, "main() {}\n// done");
    }

    #[test]
    fn strips_rail_style_frame_and_hanging_open_turn_rail() {
        let top = "├─ \u{f06a9} assistant ───── 12:34 ─";
        let top_w = visible_width(top);
        let bot = format!("╰{}", "─".repeat(top_w - 1));
        let buf = [
            top.to_string(),
            "│ hello world".to_string(),
            "│ second line".to_string(),
            bot,
        ];
        let refs: Vec<&str> = buf.iter().map(String::as_str).collect();

        // Assistant header has no path -> dropped; rail gutter & inset stripped.
        let cleaned = clean_selected_rows(&refs, 0, 0, 3, top_w).unwrap();
        assert_eq!(cleaned, "hello world\nsecond line");

        // Drag strictly inside rail body still strips left rail + inset!
        let partial = clean_selected_rows(&refs, 1, 8, 2, 8).unwrap();
        assert_eq!(partial, "world\nsecond");
    }

    #[test]
    fn strips_code_block_rules_and_quote_copy_chip() {
        let buf = [
            "─ rust \u{f0192} ──────────",
            "  let x = 1;",
            "───────────────────",
            "\u{f0192}│ quoted text",
        ];
        let cleaned = clean_selected_rows(&buf, 0, 0, 3, 20).unwrap();
        assert_eq!(cleaned, "  let x = 1;\n│ quoted text");
    }

    #[test]
    fn strips_left_bracket_code_block_and_trailing_quote_chip_in_closed_frame() {
        let top = "╭─ \u{f06a9} claude-sonnet-4 14:02 \u{f0192} ────────╮";
        let top_w = visible_width(top);
        let bot = format!("╰{}╯", "─".repeat(top_w - 2));
        let row = |body: &str| {
            let fill = top_w - 4 - visible_width(body);
            format!("│ {body}{} │", " ".repeat(fill))
        };
        let buf = [
            top.to_string(),
            row("intro"),
            row(&format!("╭─ rust {}", COPY_CHIP)),
            row("│ let x = 1;"),
            row("│"),
            row("│ let y = 2;"),
            row("╰─"),
            row(&format!("│ quoted text {}", COPY_CHIP)),
            bot,
        ];
        let refs: Vec<&str> = buf.iter().map(String::as_str).collect();

        let all = clean_selected_rows(&refs, 0, 0, 8, top_w).unwrap();
        assert_eq!(all, "intro\nlet x = 1;\n\nlet y = 2;\n│ quoted text");

        // Partial drag strictly inside the code block still strips outer frame + inner `│ `.
        // Row 3: `│ │ let x = 1;` -> `x = 1;` starts at col 8 (`│ `=2, `│ `=2, `let `=4).
        let partial = clean_selected_rows(&refs, 3, 8, 5, 16).unwrap();
        assert_eq!(partial, "x = 1;\n\nlet y = 2;");
    }

    #[test]
    fn strips_standalone_left_bracket_code_block() {
        let buf = [
            format!("  ╭─ json {}", COPY_CHIP),
            "  │ \"ok\": true".to_string(),
            "  ╰─".to_string(),
        ];
        let refs: Vec<&str> = buf.iter().map(String::as_str).collect();
        let all = clean_selected_rows(&refs, 0, 0, 2, 20).unwrap();
        assert_eq!(all, "\"ok\": true");
    }

    #[test]
    fn leaves_markdown_tables_and_plain_text_untouched() {
        let buf = [
            "┌───┬───┐",
            "│ a │ b │",
            "├───┼───┤",
            "│ 1 │ 2 │",
            "└───┴───┘",
        ];
        assert_eq!(clean_selected_rows(&buf, 0, 0, 4, 9), None);
    }

    #[test]
    fn pure_chrome_selection_returns_empty_string_not_none() {
        let buf = [
            "╭─ bash ───────────────╮",
            "│ echo hi              │",
            "╰──────────────────────╯",
        ];
        assert_eq!(clean_selected_rows(&buf, 2, 0, 2, 24), Some(String::new()));
    }
}
