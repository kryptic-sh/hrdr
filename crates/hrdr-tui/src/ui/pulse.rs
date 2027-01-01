//! The colour pulse across the active loader row: a highlight band that travels
//! over the row's text on the spinner's own clock, one step per
//! [`SPINNER_FRAME_MS`] frame.

use super::*;

use crate::theme::{
    mix_rgb,
    rgb,
};
use hrdr_app::Glyphs;
use unicode_segmentation::UnicodeSegmentation;

/// Half-width of the highlight band, in display cells: the band is brightest at
/// its centre and fades back to the row's resting colour this many cells out.
const PULSE_BAND_HALF_CELLS: f32 = 6.0;

/// Display cells the band's centre advances per spinner frame.
const PULSE_STEP_CELLS: f32 = 1.5;

/// The band strength from which a depth that cannot blend shows the theme's
/// accent outright instead of the resting colour.
const PULSE_ACCENT_WEIGHT: f32 = 0.5;

/// The loader row `text` wearing the pulse at `tick`: every grapheme cluster
/// keeps its glyph and its column, and its colour is the row's resting
/// `theme.warn` away from the band and a blend toward `theme.accent` at the
/// band's peak.
///
/// Spans break only between clusters: ratatui segments each span on its own, so
/// a cluster cut across two spans loses its zero-width parts (a combining mark,
/// a variation selector) or draws as several glyphs (a ZWJ emoji), and the row
/// outgrows the columns it had.
pub(super) fn pulse_line(
    text: &str,
    theme: &Theme,
    tick: usize,
    depth: ColorDepth,
    glyphs: Glyphs,
) -> Line<'static> {
    let base = Style::default().fg(theme.warn);
    if !pulses(depth, glyphs) {
        return Line::from(Span::styled(text.to_string(), base));
    }
    let clusters: Vec<&str> = text.graphemes(true).collect();
    // The band sweeps the columns the clusters advance, so a wide cluster (a CJK
    // char, a ZWJ emoji) takes the cells it paints.
    let width: usize = clusters
        .iter()
        .map(|cluster| UnicodeWidthStr::width(*cluster))
        .sum();
    let centre = band_centre(tick, width);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_color = theme.warn;
    let mut column = 0usize;
    for cluster in clusters {
        let color = pulse_color(
            theme.warn,
            theme.accent,
            band_weight(column as f32, centre),
            depth,
        );
        if color != run_color && !run.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut run), base.fg(run_color)));
        }
        run_color = color;
        run.push_str(cluster);
        column += UnicodeWidthStr::width(cluster);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, base.fg(run_color)));
    }
    Line::from(spans)
}

/// [`pulse_line`] for `app`'s loader row at `tick`: the frame's own theme,
/// colour depth and glyph set.
pub(super) fn loader_pulse(text: &str, app: &App, tick: usize) -> Line<'static> {
    pulse_line(text, &app.theme, tick, app.color_depth, app.glyphs)
}

/// Whether the loader row can show the pulse at all: a frame painted in colour
/// ([`ColorDepth::None`] is `NO_COLOR` / `--color never`) drawn with the braille
/// spinner ([`Glyphs::Ascii`] substitutes `| / - \`, and the row stays static
/// there).
fn pulses(depth: ColorDepth, glyphs: Glyphs) -> bool {
    depth != ColorDepth::None && glyphs != Glyphs::Ascii
}

/// Where the band's centre sits at `tick` on a row `width` cells wide: the band
/// enters past the row's left edge, crosses it and leaves past its right one,
/// then starts again.
fn band_centre(tick: usize, width: usize) -> f32 {
    let cycle = width as f32 + 2.0 * PULSE_BAND_HALF_CELLS;
    (tick as f32 * PULSE_STEP_CELLS) % cycle - PULSE_BAND_HALF_CELLS
}

/// The band's strength at `column`: 1 at the band's centre, falling to 0
/// [`PULSE_BAND_HALF_CELLS`] cells either side of it.
fn band_weight(column: f32, centre: f32) -> f32 {
    (1.0 - (column - centre).abs() / PULSE_BAND_HALF_CELLS).clamp(0.0, 1.0)
}

/// The colour a cell `weight` through the band wears: `base` at 0 and `accent`
/// at 1, blended per channel. A depth that cannot show a blend — the terminal
/// picks its own RGB for the names [`ColorDepth::Ansi16`] is given — and a
/// theme colour without RGB components take the accent itself from
/// [`PULSE_ACCENT_WEIGHT`] up, so the sweep still reads from colours the theme
/// already has.
fn pulse_color(base: Color, accent: Color, weight: f32, depth: ColorDepth) -> Color {
    if depth != ColorDepth::Ansi16
        && let (Some(from), Some(to)) = (rgb(base), rgb(accent))
    {
        let (r, g, b) = mix_rgb(from, to, weight);
        return Color::Rgb(r, g, b);
    }
    if weight >= PULSE_ACCENT_WEIGHT {
        accent
    } else {
        base
    }
}

#[cfg(test)]
mod tests;
