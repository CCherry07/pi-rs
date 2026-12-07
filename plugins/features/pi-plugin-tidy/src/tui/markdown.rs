//! Display-only Markdown middleware matching `Andy8647/pi-tidy`:
//! - `hexSwatches` (`messages/hex-swatches.ts`): colored `●` dot before `#hex`, `rgb()`, `hsl()`.
//! - `renderLatex` (`messages/latex-environments.ts`): wraps standalone `\begin{ENV}...\end{ENV}`
//!   display-math environments in `$$...$$` and dedents 4+-space indented `\[...\]`/`$$...$$`.
//! - `codeBlocks` (`turns/code-blocks.ts`): muted left-bracket code blocks (`╭─ lang ❐` / `│ ...` / `╰─`),
//!   clickable copy chips, split diffs, and blockquote copy-chip anchors.

use std::sync::Arc;
use std::time::Instant;

use pi_plugin::ratatui::style::{Modifier, Style};
use pi_plugin::ratatui::text::{Line, Span};
use pi_plugin::ratatui::{
    DiffRenderRequest, MarkdownContext, MarkdownMiddleware, RenderedView, ThemeBgToken, ThemeToken,
    TuiHost, TuiHoverBand, TuiTheme,
};
use unicode_width::UnicodeWidthStr;

use crate::icons::{COPY_CHIP, chip_labels};

use super::chrome::{
    ACTION_QUOTE_CHIP, encode_copy_chip_payload, hovered_copy_chip_id, make_copy_chip_spot,
    make_spot,
};
use super::state::TidyUiState;

/// Swatch dot glyph (1 cell wide across monospace fonts).
pub(crate) const SWATCH_GLYPH: &str = "●";

const DISPLAY_MATH_ENVIRONMENTS: &[&str] = &[
    "equation",
    "equation*",
    "align",
    "align*",
    "aligned",
    "gather",
    "gather*",
    "multline",
    "multline*",
    "flalign",
    "flalign*",
    "alignat",
    "alignat*",
    "eqnarray",
    "eqnarray*",
    "split",
    "cases",
    "dcases",
    "rcases",
    "pmatrix",
    "bmatrix",
    "Bmatrix",
    "vmatrix",
    "Vmatrix",
    "matrix",
    "smallmatrix",
    "array",
];

/// Composable [`MarkdownMiddleware`] powering tidy's LaTeX, color swatch, code-block rule,
/// split-diff, and blockquote copy-chip transforms.
pub(crate) struct TidyMarkdownMiddleware {
    ui_state: Arc<TidyUiState>,
}

impl TidyMarkdownMiddleware {
    pub(crate) fn new(ui_state: Arc<TidyUiState>) -> Self {
        Self { ui_state }
    }
}

impl MarkdownMiddleware for TidyMarkdownMiddleware {
    fn revision(&self) -> u64 {
        self.ui_state.revision()
    }

    fn preprocess(&self, source: &str, _ctx: &MarkdownContext<'_>) -> Option<String> {
        let cfg = self.ui_state.config();
        if !cfg.enabled || !cfg.render_latex {
            return None;
        }
        let rewritten = transform_latex_environments(source);
        (rewritten != source).then_some(rewritten)
    }

    fn transform_inline(
        &self,
        spans: Vec<Span<'static>>,
        ctx: &MarkdownContext<'_>,
    ) -> Vec<Span<'static>> {
        let cfg = self.ui_state.config();
        if !cfg.enabled || !cfg.hex_swatches {
            return spans;
        }
        let mut out = Vec::with_capacity(spans.len());
        for span in spans {
            out.extend(expand_hex_swatches(
                span.content.as_ref(),
                span.style,
                ctx.theme,
            ));
        }
        out
    }

    fn render_code_block(
        &self,
        lang: &str,
        code: &str,
        ctx: &MarkdownContext<'_>,
        host: &dyn TuiHost,
    ) -> Option<RenderedView> {
        let cfg = self.ui_state.config();
        if !cfg.enabled || !cfg.code_blocks {
            return None;
        }
        if ctx.width.is_some_and(|w| w < 4) {
            return None;
        }
        let theme = host.theme();
        let ascii = theme.ascii_only();
        let icons = cfg.icons && !ascii;
        let rule_w = ctx.width.unwrap_or(60).max(4);
        let lang_word = lang.split_whitespace().next().unwrap_or("");
        let display_lang = if lang_word.is_empty() {
            "code"
        } else {
            lang_word
        };
        let border_style = theme.fg(ThemeToken::BorderMuted);
        let chip_id = format!("{}:code:{}", ctx.chip_prefix, ctx.block_index);
        let copied_id = self
            .ui_state
            .active_copied_chip(Instant::now())
            .map(|(id, _)| id);
        let is_copied = copied_id.as_deref() == Some(chip_id.as_str());
        let is_hovered =
            hovered_copy_chip_id(ctx.hovered_spot).as_deref() == Some(chip_id.as_str());

        let (copy_lbl, copied_lbl) = chip_labels(icons);
        let chip_text = if is_copied { copied_lbl } else { copy_lbl };
        let chip_style = if is_copied {
            theme.fg(ThemeToken::Success)
        } else if is_hovered {
            let mut st = theme.fg(ThemeToken::Accent).add_modifier(Modifier::BOLD);
            if let Some(bg) = theme.bg(ThemeBgToken::SelectedBg) {
                st = st.bg(bg);
            }
            st
        } else {
            theme.fg(ThemeToken::Muted)
        };

        let mut lines = Vec::new();
        let mut spots = Vec::new();

        let (top_cap, bar_ch, bot_cap) = if ascii {
            ("+-", "|", "+-")
        } else {
            ("╭─", "│", "╰─")
        };
        let cap_w = UnicodeWidthStr::width(top_cap);
        let head = format!(" {display_lang} ");
        let head_w = UnicodeWidthStr::width(head.as_str());
        let chip_w = UnicodeWidthStr::width(chip_text);
        if cap_w + head_w + chip_w <= rule_w {
            let col_start = cap_w + head_w;
            lines.push(Line::from(vec![
                Span::styled(top_cap.to_string(), border_style),
                Span::styled(head, theme.fg(ThemeToken::Muted)),
                Span::styled(chip_text.to_string(), chip_style),
            ]));
            spots.push(make_copy_chip_spot(
                0,
                col_start,
                col_start + chip_w,
                &chip_id,
                code,
            ));
        } else if cap_w + 1 + chip_w <= rule_w {
            let col_start = cap_w + 1;
            lines.push(Line::from(vec![
                Span::styled(top_cap.to_string(), border_style),
                Span::raw(" "),
                Span::styled(chip_text.to_string(), chip_style),
            ]));
            spots.push(make_copy_chip_spot(
                0,
                col_start,
                col_start + chip_w,
                &chip_id,
                code,
            ));
        } else {
            lines.push(Line::from(Span::styled(top_cap.to_string(), border_style)));
        }

        let bar_w = UnicodeWidthStr::width(bar_ch) + 1;
        let rendered_split = if display_lang.eq_ignore_ascii_case("diff")
            && cfg.split_diff
            && rule_w >= cfg.split_diff_min_width
        {
            host.render_diff(DiffRenderRequest {
                diff: code,
                file_path: None,
                width: rule_w.saturating_sub(bar_w).max(1),
                split: true,
                split_min_width: cfg.split_diff_min_width,
                max_lines: None,
                context_lines: None,
                show_expand_hint: false,
            })
        } else {
            None
        };

        let body_source = rendered_split.unwrap_or_else(|| host.highlight_code(lang_word, code));
        for mut code_line in body_source {
            if code_line.spans.iter().any(|s| !s.content.is_empty()) {
                code_line.spans.insert(0, Span::raw(" "));
            }
            code_line
                .spans
                .insert(0, Span::styled(bar_ch.to_string(), border_style));
            lines.push(code_line);
        }

        lines.push(Line::from(Span::styled(bot_cap.to_string(), border_style)));

        Some(RenderedView {
            lines,
            spots,
            background_spans: Vec::new(),
            host_attachments: None,
        })
    }

    fn decorate_blockquote(
        &self,
        quote_text: &str,
        mut rendered: RenderedView,
        ctx: &MarkdownContext<'_>,
        _host: &dyn TuiHost,
    ) -> RenderedView {
        let cfg = self.ui_state.config();
        if !cfg.enabled || ctx.nested {
            return rendered;
        }
        let first_plain: String = rendered
            .lines
            .first()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .unwrap_or_default();
        let trimmed_body = first_plain.trim_start_matches(['│', ' ']);
        let starts_with_rule = trimmed_body.starts_with('─')
            || trimmed_body.starts_with("╭─")
            || trimmed_body.starts_with("+-")
            || first_plain.contains(COPY_CHIP);
        if starts_with_rule || trimmed_body.trim().is_empty() {
            return rendered;
        }
        let chip_id = format!("{}:quote:{}", ctx.chip_prefix, ctx.block_index);
        rendered.spots.push(make_spot(
            0,
            0,
            1,
            ACTION_QUOTE_CHIP,
            encode_copy_chip_payload(&chip_id, quote_text),
            TuiHoverBand::None,
        ));
        rendered
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// LaTeX display-environment wrapping & dedenting
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
struct ByteRange {
    start: usize,
    end: usize,
}

fn parse_fence_opener(line: &str) -> Option<(u8, usize, usize)> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let ch = bytes[i];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == ch {
        i += 1;
    }
    let len = i - start;
    (len >= 3).then_some((ch, len, i))
}

fn fence_ranges(text: &str) -> Vec<ByteRange> {
    let mut ranges = Vec::new();
    let mut open: Option<(u8, usize, usize)> = None;
    let mut offset = 0usize;
    for line in text.split('\n') {
        let opener = parse_fence_opener(line);
        if let Some((fch, flen, fstart)) = open {
            if let Some((ch, len, end_col)) = opener
                && ch == fch
                && len >= flen
                && line[end_col..].trim().is_empty()
            {
                ranges.push(ByteRange {
                    start: fstart,
                    end: offset + line.len(),
                });
                open = None;
            }
        } else if let Some((ch, len, _)) = opener {
            open = Some((ch, len, offset));
        }
        offset += line.len() + 1;
    }
    if let Some((_, _, fstart)) = open {
        ranges.push(ByteRange {
            start: fstart,
            end: text.len(),
        });
    }
    ranges
}

fn inline_code_ranges(text: &str, skip: &[ByteRange]) -> Vec<ByteRange> {
    let mut ranges = Vec::new();
    let mut offset = 0usize;
    let mut skipped = 0usize;
    for line in text.split('\n') {
        let start = offset;
        let end = offset + line.len();
        offset = end + 1;
        while skipped < skip.len() && skip[skipped].end < start {
            skipped += 1;
        }
        if skipped < skip.len() && skip[skipped].start <= start && skip[skipped].end >= end {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'`' {
                i += 1;
                continue;
            }
            let mut run = 1usize;
            while i + run < bytes.len() && bytes[i + run] == b'`' {
                run += 1;
            }
            let ticks = "`".repeat(run);
            let mut search_from = i + run;
            let mut found = None;
            while let Some(rel) = line[search_from..].find(&ticks) {
                let pos = search_from + rel;
                if bytes.get(pos + run) != Some(&b'`') {
                    found = Some(pos + run);
                    break;
                }
                search_from = pos + run + 1;
            }
            let Some(close_end) = found else {
                break;
            };
            ranges.push(ByteRange {
                start: start + i,
                end: start + close_end,
            });
            i = close_end;
        }
    }
    ranges
}

fn mask_ranges(text: &str, ranges: &[ByteRange]) -> String {
    if ranges.is_empty() {
        return text.to_string();
    }
    let mut bytes = text.as_bytes().to_vec();
    for range in ranges {
        let start = range.start.min(bytes.len());
        let end = range.end.min(bytes.len());
        for byte in &mut bytes[start..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|_| text.to_string())
}

fn block_math_ranges(masked: &str) -> Vec<ByteRange> {
    let mut ranges = Vec::new();
    for (open, close) in [("$$", "$$"), ("\\[", "\\]")] {
        let mut pos = 0usize;
        while let Some(rel) = masked[pos..].find(open) {
            let start = pos + rel;
            let after_open = start + open.len();
            if let Some(close_rel) = masked[after_open..].find(close) {
                let end = after_open + close_rel + close.len();
                ranges.push(ByteRange { start, end });
                pos = end;
            } else {
                break;
            }
        }
    }
    ranges
}

fn line_start_at(text: &str, idx: usize) -> usize {
    text[..idx].rfind('\n').map_or(0, |pos| pos + 1)
}

fn line_end_at(text: &str, idx: usize) -> usize {
    text[idx..].find('\n').map_or(text.len(), |rel| idx + rel)
}

fn display_environment_ranges(masked: &str) -> Vec<ByteRange> {
    let mut ranges = Vec::new();
    let mut search = 0usize;
    while let Some(rel) = masked[search..].find("\\begin{") {
        let start = search + rel;
        let name_start = start + "\\begin{".len();
        let Some(brace_rel) = masked[name_start..].find('}') else {
            break;
        };
        let env = &masked[name_start..name_start + brace_rel];
        let after_begin = name_start + brace_rel + 1;
        let valid_env = !env.is_empty()
            && env
                .strip_suffix('*')
                .unwrap_or(env)
                .bytes()
                .all(|b| b.is_ascii_alphabetic())
            && DISPLAY_MATH_ENVIRONMENTS.contains(&env);
        if !valid_env {
            search = after_begin;
            continue;
        }
        let ls = line_start_at(masked, start);
        if !masked[ls..start].trim().is_empty() {
            search = after_begin;
            continue;
        }
        let closer = format!("\\end{{{env}}}");
        let Some(close_rel) = masked[after_begin..].find(&closer) else {
            search = after_begin;
            continue;
        };
        let end = after_begin + close_rel + closer.len();
        let le = line_end_at(masked, end);
        if !masked[end..le].trim().is_empty() {
            search = after_begin;
            continue;
        }
        ranges.push(ByteRange { start: ls, end });
        search = end;
    }
    ranges
}

fn wrap_display_environments(markdown: &str) -> String {
    if !markdown.contains("\\begin{") {
        return markdown.to_string();
    }
    let fences = fence_ranges(markdown);
    let inline = inline_code_ranges(markdown, &fences);
    let mut excluded = Vec::with_capacity(fences.len() + inline.len());
    excluded.extend(fences);
    excluded.extend(inline);
    let masked_for_math = mask_ranges(markdown, &excluded);
    let math = block_math_ranges(&masked_for_math);
    let masked = mask_ranges(&masked_for_math, &math);
    let ranges = display_environment_ranges(&masked);
    if ranges.is_empty() {
        return markdown.to_string();
    }
    let mut out = String::with_capacity(markdown.len() + ranges.len() * 8);
    let mut cursor = 0usize;
    for range in ranges {
        out.push_str(&markdown[cursor..range.start]);
        out.push_str("$$\n");
        out.push_str(markdown[range.start..range.end].trim());
        out.push_str("\n$$");
        cursor = range.end;
    }
    out.push_str(&markdown[cursor..]);
    out
}

fn indented_math_opener(line: &str) -> Option<(&str, &str)> {
    let trimmed_start = line.trim_start_matches([' ', '\t']);
    let indent_len = line.len() - trimmed_start.len();
    if indent_len < 4 {
        return None;
    }
    let indent = &line[..indent_len];
    let token = trimmed_start.trim_end_matches([' ', '\t']);
    if token == "\\[" || token == "$$" {
        Some((indent, token))
    } else {
        None
    }
}

fn normalize_indented_blocks(markdown: &str) -> String {
    if !markdown.contains("\\[") && !markdown.contains("$$") {
        return markdown.to_string();
    }
    let mut lines: Vec<String> = markdown.split('\n').map(ToString::to_string).collect();
    let mut fence: Option<(u8, usize)> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let opener = parse_fence_opener(&lines[i]);
        if let Some((fch, flen)) = fence {
            if let Some((ch, len, end_col)) = opener
                && ch == fch
                && len >= flen
                && lines[i][end_col..].trim().is_empty()
            {
                fence = None;
            }
            i += 1;
            continue;
        }
        if let Some((ch, len, _)) = opener {
            fence = Some((ch, len));
            i += 1;
            continue;
        }
        if let Some((indent, token)) = indented_math_opener(&lines[i]) {
            let indent_owned = indent.to_string();
            let closer = if token == "\\[" { "\\]" } else { "$$" };
            let mut end = i + 1;
            while end < lines.len() {
                if parse_fence_opener(&lines[end]).is_some() {
                    break;
                }
                if lines[end].trim() == closer {
                    break;
                }
                end += 1;
            }
            if end < lines.len() && lines[end].trim() == closer {
                for row in &mut lines[i..=end] {
                    if let Some(stripped) = row.strip_prefix(&indent_owned) {
                        *row = stripped.to_string();
                    } else {
                        *row = row.trim_start_matches([' ', '\t']).to_string();
                    }
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    lines.join("\n")
}

/// Wraps standalone LaTeX display-math environments in `$$...$$` and dedents indented `\[`/`$$` blocks.
pub(crate) fn transform_latex_environments(markdown: &str) -> String {
    if !markdown.contains("\\begin{") && !markdown.contains("\\[") && !markdown.contains("$$") {
        return markdown.to_string();
    }
    normalize_indented_blocks(&wrap_display_environments(markdown))
}

// ─────────────────────────────────────────────────────────────────────────────
// Hex / RGB / HSL color swatches (TS messages/hex-swatches.ts)
// ─────────────────────────────────────────────────────────────────────────────

fn parse_hex_swatch(hex: &str) -> Option<(u8, u8, u8)> {
    let body = hex.strip_prefix('#')?;
    let rgb_hex: String = match body.len() {
        3 => body.chars().flat_map(|c| [c, c]).collect(),
        4 => body[..3].chars().flat_map(|c| [c, c]).collect(),
        6 => body.to_string(),
        8 => body[..6].to_string(),
        _ => return None,
    };
    let r = u8::from_str_radix(&rgb_hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&rgb_hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&rgb_hex[4..6], 16).ok()?;
    Some((r, g, b))
}

fn is_issue_number(hex: &str) -> bool {
    let body = &hex[1..];
    if body.len() == 4 && body.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if body.len() == 3 && body.bytes().all(|b| b.is_ascii_digit()) {
        let b = body.as_bytes();
        return !(b[0] == b[1] && b[1] == b[2]);
    }
    false
}

fn hsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> (u8, u8, u8) {
    let h = ((hue % 360.0) + 360.0) % 360.0;
    let s = saturation.clamp(0.0, 100.0) / 100.0;
    let l = lightness.clamp(0.0, 100.0) / 100.0;
    let chroma = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let second = chroma * (1.0 - (((h / 60.0) % 2.0) - 1.0).abs());
    let floor = l - chroma / 2.0;
    let (r, g, b) = if h < 60.0 {
        (chroma, second, 0.0)
    } else if h < 120.0 {
        (second, chroma, 0.0)
    } else if h < 180.0 {
        (0.0, chroma, second)
    } else if h < 240.0 {
        (0.0, second, chroma)
    } else if h < 300.0 {
        (second, 0.0, chroma)
    } else {
        (chroma, 0.0, second)
    };
    (
        ((r + floor) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + floor) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + floor) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

fn parse_func_swatch(value: &str) -> Option<(u8, u8, u8)> {
    let open = value.find('(')?;
    let name = value[..open].trim().to_ascii_lowercase();
    let inner = value[open + 1..].trim_end().strip_suffix(')')?;
    let parts: Vec<&str> = inner
        .split(|c: char| c.is_whitespace() || c == ',' || c == '/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 3 {
        return None;
    }
    if name == "rgb" || name == "rgba" {
        let parse_ch = |p: &str| -> Option<u8> {
            let pct = p.ends_with('%');
            let num: f64 = p.trim_end_matches('%').parse().ok()?;
            if !num.is_finite() {
                return None;
            }
            let v = if pct { num * 255.0 / 100.0 } else { num };
            Some(v.round().clamp(0.0, 255.0) as u8)
        };
        return Some((
            parse_ch(parts[0])?,
            parse_ch(parts[1])?,
            parse_ch(parts[2])?,
        ));
    }
    if name == "hsl" || name == "hsla" {
        let parse_f = |p: &str| -> Option<f64> {
            let trimmed = p.trim_end_matches("deg").trim_end_matches('%');
            let num: f64 = trimmed.parse().ok()?;
            num.is_finite().then_some(num)
        };
        return Some(hsl_to_rgb(
            parse_f(parts[0])?,
            parse_f(parts[1])?,
            parse_f(parts[2])?,
        ));
    }
    None
}

fn match_autolink_or_bare_url(s: &str, idx: usize) -> Option<usize> {
    let rest = &s[idx..];
    if rest.starts_with('<') {
        let close = rest.find('>')?;
        let inner = &rest[1..close];
        if !inner.contains(char::is_whitespace)
            && !inner.contains('<')
            && let Some((scheme, _)) = inner.split_once(':')
            && !scheme.is_empty()
            && scheme.len() <= 32
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Some(idx + close + 1);
        }
        return None;
    }
    let prev = s[..idx].bytes().last();
    if prev.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let lower_prefix = rest.as_bytes();
    let is_url = (lower_prefix.len() >= 7 && lower_prefix[..7].eq_ignore_ascii_case(b"http://"))
        || (lower_prefix.len() >= 8 && lower_prefix[..8].eq_ignore_ascii_case(b"https://"))
        || (lower_prefix.len() >= 4 && lower_prefix[..4].eq_ignore_ascii_case(b"www."));
    if !is_url {
        return None;
    }
    let end_rel = rest
        .find(|c: char| c.is_whitespace() || c == '<')
        .unwrap_or(rest.len());
    Some(idx + end_rel)
}

fn match_color_at(s: &str, idx: usize) -> Option<(usize, (u8, u8, u8))> {
    let rest = &s[idx..];
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes[0] == b'#' {
        let mut hex_len = 0usize;
        while 1 + hex_len < bytes.len() && bytes[1 + hex_len].is_ascii_hexdigit() {
            hex_len += 1;
        }
        if bytes
            .get(1 + hex_len)
            .is_some_and(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
        if !matches!(hex_len, 3 | 4 | 6 | 8) {
            return None;
        }
        let token = &rest[..1 + hex_len];
        if is_issue_number(token) {
            return None;
        }
        let rgb = parse_hex_swatch(token)?;
        return Some((idx + 1 + hex_len, rgb));
    }
    if matches!(bytes[0], b'r' | b'R' | b'h' | b'H') {
        let prev = s[..idx].bytes().last();
        if prev.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        let prefix_len = if bytes.len() >= 5
            && (bytes[..5].eq_ignore_ascii_case(b"rgba(")
                || bytes[..5].eq_ignore_ascii_case(b"hsla("))
        {
            5
        } else if bytes.len() >= 4
            && (bytes[..4].eq_ignore_ascii_case(b"rgb(")
                || bytes[..4].eq_ignore_ascii_case(b"hsl("))
        {
            4
        } else {
            return None;
        };
        let search_limit = (prefix_len + 49).min(bytes.len());
        let mut close = None;
        for (offset, &byte) in bytes[prefix_len..search_limit].iter().enumerate() {
            match byte {
                b'(' | b'\n' => return None,
                b')' => {
                    close = Some(prefix_len + offset);
                    break;
                }
                _ => {}
            }
        }
        let close_pos = close?;
        if close_pos == prefix_len {
            return None;
        }
        let token = &rest[..=close_pos];
        let rgb = parse_func_swatch(token)?;
        return Some((idx + close_pos + 1, rgb));
    }
    None
}

/// Expands prose text into spans with colored `●` swatches prepended before valid CSS hex/rgb/hsl colors.
pub(crate) fn expand_hex_swatches(
    text: &str,
    base_style: Style,
    theme: &dyn TuiTheme,
) -> Vec<Span<'static>> {
    let may_have = text.contains('#')
        || text.as_bytes().windows(4).any(|w| {
            w.eq_ignore_ascii_case(b"rgb(")
                || w.eq_ignore_ascii_case(b"hsl(")
                || w.eq_ignore_ascii_case(b"gba(")
                || w.eq_ignore_ascii_case(b"sla(")
        });
    if !may_have {
        return vec![Span::styled(text.to_owned(), base_style)];
    }

    let mut out = Vec::new();
    let mut plain_start = 0usize;
    let mut idx = 0usize;
    while idx < text.len() {
        let ch = text[idx..].chars().next().unwrap();
        if let Some(url_end) = match_autolink_or_bare_url(text, idx) {
            idx = url_end;
            continue;
        }
        if let Some((color_end, (r, g, b))) = match_color_at(text, idx) {
            if idx > plain_start {
                out.push(Span::styled(text[plain_start..idx].to_owned(), base_style));
            }
            let swatch_color = theme.rgb(r, g, b);
            out.push(Span::styled(
                SWATCH_GLYPH.to_string(),
                base_style.fg(swatch_color),
            ));
            out.push(Span::styled(" ".to_string(), base_style));
            out.push(Span::styled(text[idx..color_end].to_owned(), base_style));
            idx = color_end;
            plain_start = color_end;
            continue;
        }
        idx += ch.len_utf8();
    }
    if plain_start < text.len() {
        out.push(Span::styled(text[plain_start..].to_owned(), base_style));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_plugin::ratatui::DefaultTuiTheme;
    use pi_plugin::ratatui::style::Color;

    #[test]
    fn hex_swatches_prepends_dot_and_skips_pr_numbers_and_urls() {
        let theme = DefaultTuiTheme::default();
        let base = Style::default();
        let spans = expand_hex_swatches(
            "Colors #7f849c, #333, rgb(255, 0, 128), hsl(120, 100%, 50%) vs PR #7250 #100 and https://example.com/#ff0000",
            base,
            &theme,
        );
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("● #7f849c"), "{text}");
        assert!(text.contains("● #333"), "{text}");
        assert!(text.contains("● rgb(255, 0, 128)"), "{text}");
        assert!(text.contains("● hsl(120, 100%, 50%)"), "{text}");
        assert!(!text.contains("● #7250"), "{text}");
        assert!(!text.contains("● #100"), "{text}");
        assert!(!text.contains("● #ff0000"), "{text}");
        assert!(
            spans
                .iter()
                .any(|s| s.content == "●" && s.style.fg == Some(Color::Rgb(0x7f, 0x84, 0x9c)))
        );
    }

    #[test]
    fn latex_transform_wraps_bare_environments_and_dedents_indented_blocks() {
        let src = "Before\n\\begin{align}\na &= b\n\\end{align}\n```tex\n\\begin{equation}\nx=1\n\\end{equation}\n```\n    \\[\n    x + y\n    \\]";
        let out = transform_latex_environments(src);
        assert!(
            out.contains("$$\n\\begin{align}\na &= b\n\\end{align}\n$$"),
            "{out}"
        );
        assert!(
            out.contains("```tex\n\\begin{equation}\nx=1\n\\end{equation}\n```"),
            "{out}"
        );
        assert!(out.contains("\n\\[\nx + y\n\\]"), "{out}");
        assert_eq!(transform_latex_environments(&out), out);
    }
}
