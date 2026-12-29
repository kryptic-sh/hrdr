//! WCAG 2.2 text contrast: the measurement, the minimum, and the walk that
//! raises a colour to it — the whole calculation behind [`crate::theme::Theme`]'s
//! derived colours, kept here with its tests.
//!
//! At [`ColorDepth::Ansi256`] a colour reaches the terminal only as the palette
//! entry `capr` maps it to, so every measurement goes through [`measured`], the
//! same mapping `capr::map_colors` applies to a painted cell. At
//! [`ColorDepth::Ansi16`] the terminal picks its own RGB for the names it is
//! given, so nothing painted there can be measured: the theme uses the
//! terminal's names instead, and measures only its own block colours to choose
//! among them.

use ratatui::style::Color;

use hrdr_app::ColorDepth;
use hrdr_app::Rgb;

/// The minimum contrast ratio text must reach against the surface it is drawn
/// on — WCAG 2.2 SC 1.4.3 (AA text), 4.5:1.
pub(crate) const MIN_TEXT_CONTRAST: f64 = 4.5;

/// The WCAG 2 contrast ratio between two colors, from 1.0 (identical) to 21.0
/// (black on white): `(L1 + 0.05) / (L2 + 0.05)` over the relative luminances
/// of their sRGB components, linearised per
/// <https://www.w3.org/TR/WCAG22/#dfn-relative-luminance>. Symmetric, so it
/// measures a pair either way round.
pub(crate) fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let luminance = |(r, g, b): Rgb| {
        let linear = |v: u8| {
            let c = f64::from(v) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    };
    let (a, b) = (luminance(a), luminance(b));
    let (hi, lo) = (a.max(b), a.min(b));
    (hi + 0.05) / (lo + 0.05)
}

/// The colour a cell painted `rgb` actually shows at `depth`: at 256 colours
/// the RGB of the palette entry `capr` maps it to (the fixed xterm values, read
/// back through [`capr::xterm_rgb`]), otherwise the colour itself. This is the
/// transformation `capr::map_colors` performs on a frame, applied to one colour
/// so a candidate can be measured before it is painted.
pub(crate) fn measured(rgb: Rgb, depth: ColorDepth) -> Rgb {
    match depth {
        ColorDepth::Ansi256 => {
            match capr::map_color(Color::Rgb(rgb.0, rgb.1, rgb.2), depth) {
                Color::Indexed(index) => capr::xterm_rgb(index),
                // An RGB colour always maps to an index at 256; keep the input
                // if capr's mapping ever says otherwise.
                _ => rgb,
            }
        }
        _ => rgb,
    }
}

/// `start` walked toward `target` in 1% steps, returning the first shade
/// whose contrast reaches `min` against **every** surface — how `muted` is
/// derived from the theme's dim colour (or its background), how the readable
/// error colour is derived from the error one, and how reasoning text is
/// raised back toward its undimmed colour. Every shade and every surface is
/// measured as the colour it is mapped to at `depth` (see [`measured`]), so
/// the pair that clears the line is the pair the terminal paints.
///
/// `start` itself is tried first, so a colour that already clears `min` comes
/// back unchanged. When no shade clears the line on every surface, the shade
/// whose **lowest** contrast over the surfaces is highest comes back instead —
/// `start` and `target` included — so the walk gives the most readable of its
/// own candidates rather than always `target`. No surfaces at all returns
/// `start`.
pub(crate) fn raise_to_contrast(
    start: Rgb,
    target: Rgb,
    surfaces: &[Rgb],
    min: f64,
    depth: ColorDepth,
) -> Rgb {
    let surfaces: Vec<Rgb> = surfaces.iter().map(|s| measured(*s, depth)).collect();
    let mix = |t: f64| {
        let step = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8;
        (
            step(start.0, target.0),
            step(start.1, target.1),
            step(start.2, target.2),
        )
    };
    for step in 0..=100 {
        let shade = mix(f64::from(step) / 100.0);
        if surfaces
            .iter()
            .all(|s| contrast_ratio(measured(shade, depth), *s) >= min)
        {
            return shade;
        }
    }
    // Nothing cleared the line: the shade with the highest lowest contrast
    // over the surfaces is the best of the candidates the walk tried.
    let worst = |shade: Rgb| {
        surfaces
            .iter()
            .map(|s| contrast_ratio(measured(shade, depth), *s))
            .fold(f64::INFINITY, f64::min)
    };
    let mut best = mix(0.0);
    let mut best_worst = worst(best);
    for step in 1..=100 {
        let shade = mix(f64::from(step) / 100.0);
        let low = worst(shade);
        if low > best_worst {
            best = shade;
            best_worst = low;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The WCAG reference values, so a slip in the linearisation or the weights
    /// cannot pass unnoticed: black on white is exactly 21, and the two greys
    /// straddle the 4.5 line (#767676 clears it by a hair, #777777 misses).
    #[test]
    fn contrast_ratio_matches_the_wcag_reference_values() {
        let white = (255, 255, 255);
        assert!((contrast_ratio((0, 0, 0), white) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio((0x76, 0x76, 0x76), white) - 4.54).abs() < 0.005);
        assert!((contrast_ratio((0x77, 0x77, 0x77), white) - 4.48).abs() < 0.005);
        assert_eq!(contrast_ratio(white, white), 1.0);
    }

    /// The raise keeps a colour that already clears the line, walks to the
    /// first shade that does, and — when none does — the shade that reads
    /// best of all it tried.
    #[test]
    fn raise_to_contrast_walks_from_start_to_target() {
        let dark = (10, 10, 10);
        let white = (255, 255, 255);
        // Already readable: unchanged.
        assert_eq!(
            raise_to_contrast((200, 200, 200), white, &[dark], 4.5, ColorDepth::TrueColor),
            (200, 200, 200)
        );
        // Unreadable on the surface: the first shade that clears the line —
        // somewhere between the two ends, quieter than the text colour.
        let raised = raise_to_contrast((40, 40, 40), white, &[dark], 4.5, ColorDepth::TrueColor);
        assert!(contrast_ratio(raised, dark) >= MIN_TEXT_CONTRAST);
        assert_ne!(raised, (40, 40, 40), "the walk moved");
        assert_ne!(raised, white, "it stopped short of the text colour");
        // Neither end reaches it (both are too light for a white surface):
        // no shade clears the line, so the one whose lowest contrast over the
        // surface is highest comes back — here the start, which reads better
        // on white than the target does.
        assert_eq!(
            raise_to_contrast(
                (140, 140, 140),
                (200, 200, 200),
                &[white],
                4.5,
                ColorDepth::TrueColor
            ),
            (140, 140, 140)
        );
        // No surface to read on: the start stands.
        assert_eq!(
            raise_to_contrast((1, 2, 3), (9, 9, 9), &[], 4.5, ColorDepth::TrueColor),
            (1, 2, 3)
        );
    }

    /// `measured` is capr's own frame mapping read one colour at a time: the
    /// same entry `capr::map_colors` leaves in a painted cell, in the fixed RGB
    /// of the 256 palette. A table of ours could drift from capr's; this pins
    /// the composition to capr's buffer pass.
    #[test]
    fn measured_agrees_with_caprs_frame_mapping() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::{
            Position,
            Rect,
        };

        for rgb in [
            (0, 48, 60),
            (255, 255, 255),
            (0x56, 0x5f, 0x89),
            (1, 2, 3),
            (0, 0, 0),
        ] {
            let mut buf = Buffer::empty(Rect::new(0, 0, 1, 1));
            buf.cell_mut(Position::new(0, 0)).unwrap().fg = Color::Rgb(rgb.0, rgb.1, rgb.2);
            capr::map_colors(&mut buf, ColorDepth::Ansi256);
            let painted = match buf.cell(Position::new(0, 0)).unwrap().fg {
                Color::Indexed(index) => capr::xterm_rgb(index),
                Color::Rgb(r, g, b) => (r, g, b),
                other => panic!("256 colours maps an RGB cell to an index, got {other:?}"),
            };
            assert_eq!(measured(rgb, ColorDepth::Ansi256), painted, "{rgb:?}");
        }
        // TrueColor paints the colour as it is.
        assert_eq!(measured((9, 9, 9), ColorDepth::TrueColor), (9, 9, 9));
    }
}
