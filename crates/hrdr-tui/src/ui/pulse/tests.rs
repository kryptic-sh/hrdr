//! The loader row's colour pulse: where the band sits, what it paints and what
//! it leaves alone.

use super::*;

use crate::theme::Theme;

/// The row the tests paint: leading space, spinner, a phrase and the wall time,
/// as the working line renders it.
const ROW: &str = " ⠹ running a tool · 6s";

/// Every cell of `line` as `(char, foreground)`, in order — one entry per char
/// the row carries.
fn cells(line: &Line<'_>) -> Vec<(char, Option<Color>)> {
    line.spans
        .iter()
        .flat_map(|span| {
            let fg = span.style.fg;
            span.content.chars().map(move |c| (c, fg))
        })
        .collect()
}

/// Every cell of `line`'s foreground colours, in order.
fn colors(line: &Line<'_>) -> Vec<Option<Color>> {
    cells(line).into_iter().map(|(_, fg)| fg).collect()
}

/// A truecolour theme: the pulse blends the row's resting colour toward the
/// accent.
fn theme() -> Theme {
    Theme::default()
}

/// The pulse travels: the band sits somewhere else at each frame, so the row
/// paints a different colour at the same cell as the tick advances, and it
/// comes round again after a full sweep.
#[test]
fn the_band_moves_with_the_tick() {
    let theme = theme();
    let width = UnicodeWidthStr::width(ROW);
    let frame = |tick: usize| {
        colors(&pulse_line(
            ROW,
            &theme,
            tick,
            ColorDepth::TrueColor,
            Glyphs::Unicode,
        ))
    };
    let first = frame(0);
    for tick in [1, 2, 17] {
        assert_ne!(
            frame(tick),
            first,
            "tick {tick} paints the row differently from tick 0"
        );
    }
    // The band's centre steps across the row and wraps after one sweep of the
    // row plus its own width on either side.
    let cycle = width as f32 + 2.0 * PULSE_BAND_HALF_CELLS;
    let ticks_per_cycle = (cycle / PULSE_STEP_CELLS).ceil() as usize;
    assert!(
        (band_centre(ticks_per_cycle, width) - band_centre(0, width)).abs() <= PULSE_STEP_CELLS,
        "a cycle later the band is back at the row's left edge"
    );
    for tick in 0..5 {
        assert!(
            band_centre(tick + 1, width) > band_centre(tick, width),
            "the band moves rightward from tick {tick}"
        );
    }
}

/// The pulse paints colours over the row's own glyphs: every char survives in
/// order and the row keeps its width, so nothing below it moves.
#[test]
fn every_cell_keeps_its_glyph_and_its_column() {
    let theme = theme();
    // A wide CJK path in the phrase: two columns for one char, as a real
    // running call's description carries.
    let row = " ⠹ editing 日本語のファイル · 12s";
    let line = pulse_line(row, &theme, 9, ColorDepth::TrueColor, Glyphs::Unicode);
    assert_eq!(
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>(),
        row
    );
    assert_eq!(line.width(), UnicodeWidthStr::width(row));
    assert_eq!(
        cells(&line).len(),
        row.chars().count(),
        "one painted cell per char"
    );
}

/// Render `line` into a one-row buffer and read back what it painted, cell by
/// cell: a wide grapheme occupies its own cell and leaves the ones after it
/// untouched, so the walk steps by the painted symbol's width.
fn painted_text(line: &Line<'_>, columns: usize) -> String {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::widgets::Paragraph;
    let mut terminal =
        Terminal::new(TestBackend::new(columns as u16, 1)).expect("a one-row terminal");
    terminal
        .draw(|frame| frame.render_widget(Paragraph::new(line.clone()), frame.area()))
        .expect("drawing one row");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    let mut x = 0usize;
    while x < columns {
        let symbol = buf
            .cell(Position::new(x as u16, 0))
            .expect("inside the row")
            .symbol();
        out.push_str(symbol);
        x += UnicodeWidthStr::width(symbol).max(1);
    }
    out
}

/// A row carrying clusters — a decomposed accent (NFD, which is what macOS
/// hands back), a variation selector, a ZWJ emoji — paints whole at every tick
/// of a sweep: no span starts inside a cluster, so ratatui's per-span
/// segmentation neither drops a zero-width part nor draws one cluster as
/// several glyphs, and the row keeps the columns it had.
#[test]
fn a_decomposed_or_joined_cluster_paints_whole() {
    let theme = theme();
    for row in [
        " ⠹ running cafe\u{301} · 6s",
        " ⠹ running ⚠\u{fe0f} · 6s",
        " ⠹ running \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} · 6s",
    ] {
        let columns = UnicodeWidthStr::width(row);
        // Every tick of one sweep, so the band's edge crosses the cluster.
        let ticks =
            ((columns as f32 + 2.0 * PULSE_BAND_HALF_CELLS) / PULSE_STEP_CELLS).ceil() as usize;
        for tick in 0..ticks {
            let line = pulse_line(row, &theme, tick, ColorDepth::TrueColor, Glyphs::Unicode);
            for span in &line.spans {
                let first = span
                    .content
                    .chars()
                    .next()
                    .expect("the pulse never emits an empty span");
                assert!(
                    first != '\u{200d}' && UnicodeWidthChar::width(first) != Some(0),
                    "tick {tick}: a span starts inside a cluster: {:?}",
                    span.content
                );
            }
            assert_eq!(
                line.width(),
                columns,
                "{row:?} keeps the columns it measures at tick {tick}"
            );
            assert_eq!(
                painted_text(&line, columns),
                row,
                "{row:?} paints whole at tick {tick}"
            );
        }
    }
}

/// The band's peak wears the accent and the cells away from it the row's
/// resting colour, with a blend between the two.
#[test]
fn the_peak_wears_the_accent_and_the_rest_the_resting_colour() {
    let theme = theme();
    let row = ROW;
    let width = UnicodeWidthStr::width(row);
    // Tick 4 puts the band's centre on the row's first column.
    let tick = (PULSE_BAND_HALF_CELLS / PULSE_STEP_CELLS) as usize;
    assert_eq!(
        band_centre(tick, width),
        0.0,
        "the band's centre at column 0"
    );
    let line = pulse_line(row, &theme, tick, ColorDepth::TrueColor, Glyphs::Unicode);
    let colors = colors(&line);

    assert_eq!(
        colors[0],
        Some(theme.accent),
        "the band's peak is the theme's accent"
    );
    let far = width - 1;
    assert!(
        far as f32 >= PULSE_BAND_HALF_CELLS,
        "the row is wider than the band"
    );
    assert_eq!(
        colors[far],
        Some(theme.warn),
        "the row's far end keeps its resting colour"
    );
    // Half the band's half-width out, the colour is the channel blend between
    // the two, which is neither of them.
    let half = (PULSE_BAND_HALF_CELLS / 2.0) as usize;
    let from = crate::theme::rgb(theme.warn).expect("a truecolour theme's warn");
    let to = crate::theme::rgb(theme.accent).expect("a truecolour theme's accent");
    let (r, g, b) = crate::theme::mix_rgb(from, to, 0.5);
    assert_eq!(
        colors[half],
        Some(Color::Rgb(r, g, b)),
        "column {half} is halfway through the band"
    );
    assert_ne!(colors[half], colors[0], "the band is a sweep, not a block");
    assert_ne!(colors[half], colors[far]);
}

/// A frame with no colour (`NO_COLOR` / `--color never`) and an ASCII frame
/// keep the row exactly as it was: one span in the theme's resting colour, no
/// band at all.
#[test]
fn the_row_stays_static_without_colour_or_in_ascii() {
    let theme = theme();
    for (name, depth, glyphs) in [
        ("no colour", ColorDepth::None, Glyphs::Unicode),
        ("ascii", ColorDepth::TrueColor, Glyphs::Ascii),
    ] {
        for tick in [0, 4, 31] {
            let line = pulse_line(ROW, &theme, tick, depth, glyphs);
            assert_eq!(line.spans.len(), 1, "{name}: one span at tick {tick}");
            assert_eq!(line.spans[0].content.as_ref(), ROW, "{name}");
            assert_eq!(
                line.spans[0].style.fg,
                Some(theme.warn),
                "{name}: the resting colour at tick {tick}"
            );
        }
    }
}

/// At 16 colours the sweep uses only colours the theme already carries — the
/// resting colour and the accent — never a new blend the terminal could not
/// show.
#[test]
fn a_sixteen_colour_theme_sweeps_the_themes_own_colours() {
    let theme = Theme::load(None, ColorDepth::Ansi16);
    let width = UnicodeWidthStr::width(ROW);
    let tick = (PULSE_BAND_HALF_CELLS / PULSE_STEP_CELLS) as usize;
    assert_eq!(band_centre(tick, width), 0.0);
    let line = pulse_line(ROW, &theme, tick, ColorDepth::Ansi16, Glyphs::Unicode);
    let colors = colors(&line);
    for (column, color) in colors.iter().enumerate() {
        assert!(
            matches!(color, Some(c) if *c == theme.warn || *c == theme.accent),
            "column {column} wears one of the theme's own colours, got {color:?}"
        );
    }
    assert_eq!(
        colors[0],
        Some(theme.accent),
        "the band's peak is the theme's accent"
    );
    assert_eq!(
        colors[width - 1],
        Some(theme.warn),
        "the row's far end is its resting colour"
    );
    // The accent threshold is what picks the colour: at it the accent shows,
    // the column past it falls back to the resting colour.
    let past_the_band = (PULSE_BAND_HALF_CELLS * (1.0 - PULSE_ACCENT_WEIGHT)) as usize + 1;
    assert_eq!(
        colors[past_the_band],
        Some(theme.warn),
        "column {past_the_band} is under the accent threshold"
    );
    assert_eq!(
        colors[past_the_band - 1],
        Some(theme.accent),
        "the column inside the threshold wears the accent"
    );
}
