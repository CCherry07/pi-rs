//! Pi 4x2 half-block pixel logo and Apple Terminal wordmark fallback.
//!
//! Preserves the 4x2 half-block geometry and Apple Terminal fallback from
//! `legacy/pi/packages/coding-agent/src/modes/interactive/components/pi-logo.ts`,
//! with a deliberate `pi-rs-community` brand palette adopting the Rust-infused
//! copper/glacier-blue/molten-amber emblem colors.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::theme::quantize_rgb_to_256;

const RUST_HIGHLIGHT: (u8, u8, u8) = (255, 138, 76); // #FF8A4C
const RUST_COPPER: (u8, u8, u8) = (240, 100, 48); // #F06430
const RUST_TERRACOTTA: (u8, u8, u8) = (214, 76, 29); // #D64C1D
const GLACIER_BLUE: (u8, u8, u8) = (69, 150, 198); // #4596C6
const GLACIER_BLUE_DEEP: (u8, u8, u8) = (54, 130, 176); // #3682B0
const MOLTEN_AMBER: (u8, u8, u8) = (244, 183, 66); // #F4B742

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

/// 4-cell wide, 2-row tall half-block `pi-rs` pixel art logo:
/// ```text
///   rust  rust  rust  .
///   blue  .     rust  .
///   blue  blue  .     amber
///   blue  .     .     amber
/// ```
///
/// Truecolor mode renders a directional Rust-copper sheen across the top arch and
/// glacier-blue crossbar while keeping the vertical left stem (`top[0].bg` + `bottom[0].fg`)
/// and right full-block columns uniform so no horizontal row seam appears.
/// 256-color mode uses one quantized color per polyomino module.
pub(in crate::tui) fn pi_logo_spans(quantize_256: bool) -> [Vec<Span<'static>>; 2] {
    if quantize_256 {
        let rust = brand_color(RUST_COPPER, true);
        let blue = brand_color(GLACIER_BLUE, true);
        let amber = brand_color(MOLTEN_AMBER, true);
        let top = vec![
            Span::styled("▀", Style::default().fg(rust).bg(blue)),
            Span::styled("▀█", Style::default().fg(rust)),
            Span::raw(" "),
        ];
        let bottom = vec![
            Span::styled("█▀", Style::default().fg(blue)),
            Span::raw(" "),
            Span::styled("█", Style::default().fg(amber)),
        ];
        return [top, bottom];
    }

    let rust_left = brand_color(RUST_HIGHLIGHT, false);
    let rust_mid = brand_color(RUST_COPPER, false);
    let rust_right = brand_color(RUST_TERRACOTTA, false);
    let blue_stem = brand_color(GLACIER_BLUE, false);
    let blue_arm = brand_color(GLACIER_BLUE_DEEP, false);
    let amber = brand_color(MOLTEN_AMBER, false);

    let top = vec![
        Span::styled("▀", Style::default().fg(rust_left).bg(blue_stem)),
        Span::styled("▀", Style::default().fg(rust_mid)),
        Span::styled("█", Style::default().fg(rust_right)),
        Span::raw(" "),
    ];
    let bottom = vec![
        Span::styled("█", Style::default().fg(blue_stem)),
        Span::styled("▀", Style::default().fg(blue_arm)),
        Span::raw(" "),
        Span::styled("█", Style::default().fg(amber)),
    ];
    [top, bottom]
}

/// Colored `"Pi"` text wordmark fallback for Apple Terminal.
pub(in crate::tui) fn pi_wordmark_spans(quantize_256: bool) -> Vec<Span<'static>> {
    let rust = brand_color(RUST_COPPER, quantize_256);
    let amber = brand_color(MOLTEN_AMBER, quantize_256);
    vec![
        Span::styled("P", Style::default().fg(rust)),
        Span::styled("i", Style::default().fg(amber)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn pi_logo_spans_measure_exactly_four_cells_wide_on_both_rows() {
        for quantize_256 in [false, true] {
            let [top, bottom] = pi_logo_spans(quantize_256);
            let top_text: String = top.iter().map(|span| span.content.as_ref()).collect();
            let bottom_text: String = bottom.iter().map(|span| span.content.as_ref()).collect();
            assert_eq!(UnicodeWidthStr::width(top_text.as_str()), 4);
            assert_eq!(UnicodeWidthStr::width(bottom_text.as_str()), 4);
        }

        let [top, bottom] = pi_logo_spans(false);
        assert_eq!(top[0].style.fg, Some(Color::Rgb(255, 138, 76)));
        assert_eq!(top[1].style.fg, Some(Color::Rgb(240, 100, 48)));
        assert_eq!(top[2].style.fg, Some(Color::Rgb(214, 76, 29)));
        assert_eq!(top[0].style.bg, Some(Color::Rgb(69, 150, 198)));
        assert_eq!(bottom[0].style.fg, top[0].style.bg);
        assert_eq!(bottom[1].style.fg, Some(Color::Rgb(54, 130, 176)));
        assert_eq!(bottom[3].style.fg, Some(Color::Rgb(244, 183, 66)));

        let [q_top, q_bottom] = pi_logo_spans(true);
        assert!(matches!(q_top[0].style.fg, Some(Color::Indexed(_))));
        assert_eq!(q_top[0].style.fg, q_top[1].style.fg);
        assert_eq!(q_top[0].style.bg, q_bottom[0].style.fg);
    }

    #[test]
    fn pi_wordmark_uses_rust_copper_and_amber_brand_colors() {
        let spans = pi_wordmark_spans(false);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "P");
        assert_eq!(spans[0].style.fg, Some(Color::Rgb(240, 100, 48)));
        assert_eq!(spans[1].content, "i");
        assert_eq!(spans[1].style.fg, Some(Color::Rgb(244, 183, 66)));

        let quantized = pi_wordmark_spans(true);
        assert!(matches!(quantized[0].style.fg, Some(Color::Indexed(_))));
        assert!(matches!(quantized[1].style.fg, Some(Color::Indexed(_))));
    }
}
