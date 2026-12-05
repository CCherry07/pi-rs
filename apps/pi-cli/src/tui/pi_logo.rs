//! Pi 4x2 half-block pixel logo and Apple Terminal wordmark fallback.
//!
//! Ported 1:1 from `legacy/pi/packages/coding-agent/src/modes/interactive/components/pi-logo.ts`.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::theme::quantize_rgb_to_256;

const CORAL: (u8, u8, u8) = (228, 138, 122);
const BLUE: (u8, u8, u8) = (79, 142, 179);
const YELLOW: (u8, u8, u8) = (234, 182, 93);

fn brand_color((r, g, b): (u8, u8, u8), quantize_256: bool) -> Color {
    if quantize_256 {
        Color::Indexed(quantize_rgb_to_256(r, g, b))
    } else {
        Color::Rgb(r, g, b)
    }
}

/// Whether the active terminal renders Unicode half-block rows without vertical seams.
///
/// Apple Terminal draws gaps between rows and misaligns half blocks, so `legacy/pi`
/// falls back to the colored `Pi` wordmark there.
pub(in crate::tui) fn supports_pi_logo() -> bool {
    !matches!(
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        Some("Apple_Terminal")
    )
}

/// 4-cell wide, 2-row tall half-block Pi pixel art logo:
/// ```text
///   coral coral coral .
///   blue  .     coral .
///   blue  blue  .     yellow
///   blue  .     .     yellow
/// ```
pub(in crate::tui) fn pi_logo_spans(quantize_256: bool) -> [Vec<Span<'static>>; 2] {
    let coral = brand_color(CORAL, quantize_256);
    let blue = brand_color(BLUE, quantize_256);
    let yellow = brand_color(YELLOW, quantize_256);
    let top = vec![
        Span::styled("▀", Style::default().fg(coral).bg(blue)),
        Span::styled("▀█", Style::default().fg(coral)),
        Span::raw(" "),
    ];
    let bottom = vec![
        Span::styled("█▀", Style::default().fg(blue)),
        Span::raw(" "),
        Span::styled("█", Style::default().fg(yellow)),
    ];
    [top, bottom]
}

/// Colored `"Pi"` text wordmark fallback for Apple Terminal.
pub(in crate::tui) fn pi_wordmark_spans(quantize_256: bool) -> Vec<Span<'static>> {
    let coral = brand_color(CORAL, quantize_256);
    let yellow = brand_color(YELLOW, quantize_256);
    vec![
        Span::styled("P", Style::default().fg(coral)),
        Span::styled("i", Style::default().fg(yellow)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn pi_logo_spans_measure_exactly_four_cells_wide_on_both_rows() {
        let [top, bottom] = pi_logo_spans(false);
        let top_text: String = top.iter().map(|span| span.content.as_ref()).collect();
        let bottom_text: String = bottom.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(UnicodeWidthStr::width(top_text.as_str()), 4);
        assert_eq!(UnicodeWidthStr::width(bottom_text.as_str()), 4);
        assert_eq!(top[0].style.fg, Some(Color::Rgb(228, 138, 122)));
        assert_eq!(top[0].style.bg, Some(Color::Rgb(79, 142, 179)));
        assert_eq!(bottom[2].style.fg, Some(Color::Rgb(234, 182, 93)));
    }

    #[test]
    fn pi_wordmark_uses_coral_and_yellow_brand_colors() {
        let spans = pi_wordmark_spans(false);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "P");
        assert_eq!(spans[0].style.fg, Some(Color::Rgb(228, 138, 122)));
        assert_eq!(spans[1].content, "i");
        assert_eq!(spans[1].style.fg, Some(Color::Rgb(234, 182, 93)));

        let quantized = pi_wordmark_spans(true);
        assert!(matches!(quantized[0].style.fg, Some(Color::Indexed(_))));
        assert!(matches!(quantized[1].style.fg, Some(Color::Indexed(_))));
    }
}
