//! The final pass over a drawn frame: the ASCII glyph substitution and the
//! colour-depth mapping, delegated to [`capr`].
//!
//! Everything the UI draws ends up in one [`Buffer`] — theme colours, syntect's
//! token styles, the splash's own RGB trail, a custom status line's ANSI, and
//! hudr's embedded bar. So one pass over that buffer is the single authority on
//! what reaches a terminal that cannot take the rich forms. It runs as the last
//! statement of [`crate::ui::draw`] (after the selection has read the real cells
//! into the clipboard) and of the trust prompt's draw.
//!
//! # Glyphs
//!
//! [`capr::sanitize_glyphs`] rewrites every non-ASCII cell using `capr`'s base
//! table and Unicode block ranges, with [`EXTRA`] supplying hrdr's spinner
//! frames and the `/usage` progress-bar shade (`░` → `.`). A wide rune (`🔑`)
//! becomes its replacement plus a space across the two cells it occupied, so
//! the layout and click rects never shift. The literals in the source stay
//! Unicode — this pass rewrites them at draw time.
//!
//! # Colour
//!
//! [`capr::map_colors`] maps foreground, background and underline colour
//! independently while leaving modifiers untouched, so bold, reverse and
//! underline still read on a monochrome frame: [`ColorDepth::Ansi256`]
//! quantizes [`ratatui::style::Color::Rgb`] with tmux's `colour_find_rgb`
//! (`capr::nearest_256`); [`ColorDepth::Ansi16`] maps `Rgb` and `Indexed` to
//! named base-16 ratatui colours; [`ColorDepth::None`] resets colours to
//! [`ratatui::style::Color::Reset`].

use hrdr_app::{
    ColorDepth,
    Glyphs,
};
use ratatui::buffer::Buffer;

/// hrdr-specific ASCII replacements checked before [`capr`]'s shared table.
///
/// - hrdr's 8-frame braille spinner (`⠹ ⢸ ⣰ ⣤ ⣆ ⡇ ⠏ ⠛`) cycles through
///   `| / - \` in its own order (`capr`'s `BASE` maps the 10-frame dots spinner
///   with `⠹`/`⠏` replaced differently, and its braille range maps the rest to
///   `|`).
/// - The light shade `░` maps to `.` so `/usage` progress bars distinguish
///   filled (`█` → `#`) from empty (`░` → `.`).
pub(crate) const EXTRA: &[(char, &str)] = &[
    ('⠹', "|"),
    ('⢸', "/"),
    ('⣰', "-"),
    ('⣤', "\\"),
    ('⣆', "|"),
    ('⡇', "/"),
    ('⠏', "-"),
    ('⠛', "\\"),
    ('░', "."),
];

/// Every rune the ASCII pass is expected to map, for the e2e frame test that
/// scans for survivors.
#[cfg(test)]
pub(crate) fn inventory() -> Vec<char> {
    EXTRA
        .iter()
        .map(|(rune, _)| *rune)
        .chain([
            '✓', '✗', '○', '●', '▾', '▸', '↑', '↓', '←', '→', '↳', '×', '…', '·', '—', '–', '⋮',
            '▌', '│', '┃', '█', '•', '🔑', '⚠', '❯', '🤖', '≥', '⏸', '−', '✅', '❓', '💤', '⏳',
            '⠿', '─', '┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼', '═', '║', '╔', '╗', '╚', '╝',
            '▀', '▄', '▐', '▒', '▓',
        ])
        .collect()
}

/// Map `buf` for the resolved glyph set and colour depth. The Unicode plus
/// truecolour default is a no-op: neither pass touches a cell, so the rich
/// frame is byte-for-byte what it would have been.
pub(crate) fn sanitize(buf: &mut Buffer, glyphs: Glyphs, depth: ColorDepth) {
    capr::sanitize_glyphs(buf, glyphs, EXTRA);
    capr::map_colors(buf, depth);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::{
        Position,
        Rect,
    };
    use ratatui::style::{
        Color,
        Modifier,
        Style,
    };
    use ratatui::text::{
        Line,
        Span,
    };
    use unicode_width::UnicodeWidthStr;

    /// A one-row buffer whose cells exercise the whole pass: the inventory's
    /// own runes, a wide rune with its continuation cell, a range-only rune, and
    /// a plain ASCII cell.
    fn sample() -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
        let cells = [
            ("┃", Style::default().fg(Color::Rgb(255, 0, 0))),
            ("⠹", Style::default().fg(Color::Indexed(196))),
            ("🔑", Style::default().bg(Color::Rgb(0, 128, 255))),
            // The wide rune's continuation cell stays empty.
            ("", Style::default()),
            ("┌", Style::default().fg(Color::Rgb(255, 255, 255))),
            ("x", Style::default().fg(Color::Indexed(9))),
        ];
        for (x, (symbol, style)) in cells.iter().enumerate() {
            let cell = buf
                .cell_mut(Position::new(x as u16, 0))
                .expect("the sample's cells exist");
            if !symbol.is_empty() {
                cell.set_symbol(symbol);
            }
            cell.set_style(*style);
        }
        buf
    }

    fn symbols(buf: &Buffer) -> Vec<&str> {
        buf.content.iter().map(|cell| cell.symbol()).collect()
    }

    fn ascii_symbol(symbol: &str) -> String {
        capr::sanitize_symbol(symbol, Glyphs::Ascii, EXTRA).into_owned()
    }

    #[test]
    fn the_extra_table_is_one_cell_of_ascii_per_rune() {
        let mut seen = std::collections::HashSet::new();
        for &(rune, ascii) in EXTRA {
            assert!(seen.insert(rune), "{rune} appears twice in EXTRA");
            assert!(!rune.is_ascii(), "{rune} is already ASCII");
            assert_eq!(
                ascii.chars().count(),
                1,
                "{rune} must map to exactly one cell, or every column after it shifts"
            );
            assert!(ascii.is_ascii(), "{rune} maps to {ascii:?}, not ASCII");
            assert_eq!(
                ascii_symbol(&rune.to_string()),
                ascii,
                "{rune}'s cell maps 1:1"
            );
        }
    }

    /// Every rune hrdr draws maps to the same ASCII replacement it had before
    /// `capr` adoption (with wide runes padded to their cell width).
    #[test]
    fn every_hrdr_rune_maps_to_expected_ascii() {
        const EXPECTED: &[(char, &str)] = &[
            ('⠹', "|"),
            ('⢸', "/"),
            ('⣰', "-"),
            ('⣤', "\\"),
            ('⣆', "|"),
            ('⡇', "/"),
            ('⠏', "-"),
            ('⠛', "\\"),
            ('✓', "+"),
            ('✗', "x"),
            ('○', "o"),
            ('●', "o"),
            ('▾', "v"),
            ('▸', ">"),
            ('↑', "^"),
            ('↓', "v"),
            ('←', "<"),
            ('→', ">"),
            ('↳', ">"),
            ('×', "x"),
            ('…', "~"),
            ('·', "|"),
            ('—', "-"),
            ('–', "-"),
            ('⋮', ":"),
            ('▌', "|"),
            ('│', "|"),
            ('┃', "|"),
            ('█', "#"),
            ('░', "."),
            ('•', "*"),
            ('🔑', "* "),
            ('⚠', "!"),
            ('❯', ">"),
            ('🤖', "* "),
            ('≥', ">"),
            ('⏸', "|"),
            ('−', "-"),
            ('✅', "+ "),
            ('❓', "? "),
            ('💤', "z "),
            ('⏳', "~ "),
        ];
        for &(rune, expected) in EXPECTED {
            let symbol = rune.to_string();
            let mapped = ascii_symbol(&symbol);
            assert_eq!(mapped, expected, "{rune:?} mapped unexpectedly");
            assert_eq!(
                mapped.len(),
                symbol.width(),
                "{rune:?} must preserve display width"
            );
        }
    }

    /// The frame scan covers every `EXTRA` mapping and tool-output runes.
    #[test]
    fn the_scan_covers_every_mapping() {
        let covered = inventory();
        for &(rune, ascii) in EXTRA {
            assert!(
                covered.contains(&rune),
                "{rune:?} maps to {ascii:?} but the frame scan would not look for it"
            );
        }
        assert!(
            covered.contains(&'↳'),
            "the scan covers runes a tool's own text writes"
        );
    }

    /// Every rune the frame scan looks for has an ASCII mapping.
    #[test]
    fn every_scanned_rune_has_a_mapping() {
        for rune in inventory() {
            let symbol = rune.to_string();
            let mapped = ascii_symbol(&symbol);
            assert!(mapped.is_ascii(), "{rune:?} did not map to ASCII");
            assert_ne!(mapped, symbol, "{rune:?} is in the scan but has no mapping");
        }
    }

    #[test]
    fn the_ranges_cover_braille_box_drawing_and_blocks() {
        assert_eq!(ascii_symbol("⣿"), "|", "braille outside the inventory");
        assert_eq!(ascii_symbol("─"), "-");
        assert_eq!(ascii_symbol("━"), "-");
        assert_eq!(ascii_symbol("║"), "|");
        assert_eq!(ascii_symbol("├"), "+");
        assert_eq!(ascii_symbol("╭"), "+");
        assert_eq!(ascii_symbol("▀"), "#");
        assert_eq!(ascii_symbol("▐"), "|");
        assert_eq!(ascii_symbol("░"), ".");
        assert_eq!(ascii_symbol("é"), "?", "an unmapped non-ASCII rune");
        assert_eq!(
            ascii_symbol("日本語"),
            "??????",
            "wide unmapped scalars preserve cell width"
        );
        assert_eq!(ascii_symbol(""), "");
    }

    /// A grapheme of more than one scalar keeps an ASCII base: NFD `e` plus a
    /// combining accent is still an `e`, and the accent, being zero-width, is
    /// what the replacement drops. A non-ASCII base has no one-cell form.
    #[test]
    fn a_decomposed_grapheme_keeps_its_ascii_base() {
        assert_eq!(ascii_symbol("e\u{301}"), "e", "NFD e-acute");
        assert_eq!(
            ascii_symbol("\u{301}"),
            "",
            "a bare combining mark is zero-width"
        );
        assert_eq!(
            ascii_symbol("é"),
            "?",
            "the precomposed form is one unmapped scalar"
        );

        // The whole cell is rewritten to that base, so it stays one cell wide.
        let mut buf = Buffer::empty(Rect::new(0, 0, 1, 1));
        buf.cell_mut(Position::new(0, 0))
            .unwrap()
            .set_symbol("e\u{301}");
        sanitize(&mut buf, Glyphs::Ascii, ColorDepth::TrueColor);
        assert_eq!(buf.cell(Position::new(0, 0)).unwrap().symbol(), "e");
    }

    #[test]
    fn sanitize_ascii_maps_every_cell_and_leaves_ascii_text_alone() {
        let mut buf = sample();
        sanitize(&mut buf, Glyphs::Ascii, ColorDepth::TrueColor);

        assert_eq!(
            symbols(&buf),
            vec!["|", "|", "*", " ", "+", "x"],
            "the inventory, the wide rune's first cell and a range rune are mapped"
        );
        assert_eq!(
            buf.cell(Position::new(3, 0)).unwrap().symbol(),
            " ",
            "the wide rune's continuation cell is a space, so the geometry holds"
        );
        assert_eq!(
            buf.cell(Position::new(5, 0)).unwrap().symbol(),
            "x",
            "plain ASCII text is not rewritten"
        );
    }

    #[test]
    fn sanitize_unicode_truecolor_is_byte_identical() {
        let mut buf = sample();
        buf.cell_mut(Position::new(0, 0))
            .unwrap()
            .set_style(Style::default().add_modifier(Modifier::BOLD));
        let before = buf.clone();

        sanitize(&mut buf, Glyphs::Unicode, ColorDepth::TrueColor);

        // `Buffer`'s equality covers every cell's symbol, colours and modifiers,
        // so this is the whole no-op claim; a hash of the same buffer could only
        // ever repeat it.
        assert_eq!(buf, before, "Unicode and truecolour are the no-op default");
    }

    #[test]
    fn sanitize_ansi256_quantizes_rgb_and_keeps_an_existing_index() {
        let mut buf = sample();
        sanitize(&mut buf, Glyphs::Unicode, ColorDepth::Ansi256);

        let first = buf.cell(Position::new(0, 0)).unwrap();
        assert_eq!(first.fg, Color::Indexed(capr::nearest_256(255, 0, 0)));
        assert_eq!(
            buf.cell(Position::new(1, 0)).unwrap().fg,
            Color::Indexed(196),
            "an existing index is a palette entry already"
        );
        assert_eq!(
            buf.cell(Position::new(2, 0)).unwrap().bg,
            Color::Indexed(capr::nearest_256(0, 128, 255))
        );
        assert_eq!(
            buf.cell(Position::new(0, 0)).unwrap().symbol(),
            "┃",
            "Unicode glyphs are untouched"
        );
    }

    #[test]
    fn sanitize_ansi16_quantizes_rgb_and_hudrs_indexed_colours() {
        let mut buf = sample();
        sanitize(&mut buf, Glyphs::Unicode, ColorDepth::Ansi16);

        assert_eq!(
            buf.cell(Position::new(0, 0)).unwrap().fg,
            Color::LightRed,
            "pure red is the base-16 bright red"
        );
        assert_eq!(
            buf.cell(Position::new(1, 0)).unwrap().fg,
            Color::LightRed,
            "index 196 decodes to red and lands on the same base entry"
        );
        assert_eq!(
            buf.cell(Position::new(4, 0)).unwrap().fg,
            Color::White,
            "pure white is the base-16 bright white"
        );
        assert_eq!(
            buf.cell(Position::new(5, 0)).unwrap().fg,
            Color::LightRed,
            "base-16 index 9 maps to its named colour"
        );
    }

    #[test]
    fn sanitize_none_resets_colours_and_keeps_modifiers() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
        let style = Style::default()
            .fg(Color::Rgb(1, 2, 3))
            .bg(Color::Indexed(196))
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        buf.cell_mut(Position::new(0, 0)).unwrap().set_style(style);
        buf.cell_mut(Position::new(1, 0))
            .unwrap()
            .set_style(Style::default().fg(Color::Red).bg(Color::Reset));

        sanitize(&mut buf, Glyphs::Unicode, ColorDepth::None);

        for x in 0..2 {
            let cell = buf.cell(Position::new(x, 0)).unwrap();
            assert_eq!(cell.fg, Color::Reset, "cell {x}'s foreground");
            assert_eq!(cell.bg, Color::Reset, "cell {x}'s background");
        }
        assert_eq!(
            buf.cell(Position::new(0, 0)).unwrap().modifier,
            Modifier::BOLD | Modifier::UNDERLINED,
            "bold and underline still read on a monochrome frame"
        );
    }

    #[test]
    fn map_color_ansi16_picks_named_base_colours_and_keeps_the_rest() {
        let q16 = |c| capr::map_color(c, ColorDepth::Ansi16);
        assert_eq!(q16(Color::Rgb(255, 255, 255)), Color::White);
        assert_eq!(q16(Color::Rgb(255, 0, 0)), Color::LightRed);
        assert_eq!(q16(Color::Rgb(0, 0, 0)), Color::Black);
        assert_eq!(q16(Color::Rgb(128, 0, 0)), Color::Red);
        assert_eq!(q16(Color::Indexed(196)), Color::LightRed);
        assert_eq!(
            q16(Color::Indexed(232)),
            Color::Black,
            "the grayscale ramp's first entry is nearest to black"
        );
        assert_eq!(q16(Color::Indexed(9)), Color::LightRed);
        assert_eq!(q16(Color::Reset), Color::Reset);
        assert_eq!(q16(Color::Red), Color::Red);
    }

    /// The frame the assertions below run on: rendered by ratatui into a
    /// `TestBackend`, then hardened by the same call `ui::draw` makes, so the
    /// colours are the ones the renderer actually paints rather than cells set by
    /// hand.
    ///
    /// `A` and `u` are the live theme's assistant and user roles (RGB), `W` and
    /// `r` are known RGB values, and `h` is hudr's own ANSI — a 256-colour
    /// foreground plus bold — parsed into the `Color::Indexed` cell it emits.
    fn rendered_frame(depth: ColorDepth) -> Buffer {
        use ratatui::widgets::Paragraph;
        use ratatui::{
            Terminal,
            backend::TestBackend,
        };

        let theme = crate::theme::Theme::default();
        let mut spans = vec![
            Span::styled(
                "A",
                Style::default()
                    .fg(theme.assistant)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "u",
                Style::default()
                    .fg(theme.user)
                    .add_modifier(Modifier::UNDERLINED),
            ),
            Span::styled("W", Style::default().fg(Color::Rgb(255, 255, 255))),
            Span::styled("r", Style::default().fg(Color::Rgb(255, 0, 0))),
        ];
        spans.extend(crate::ansi::parse_line("\x1b[38;5;196;1mh\x1b[0m"));
        assert_eq!(spans.len(), 5, "the frame's five cells");

        let mut terminal = Terminal::new(TestBackend::new(5, 1)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(Line::from(spans)), frame.area());
                sanitize(frame.buffer_mut(), Glyphs::Unicode, depth);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn cell_of<'a>(buf: &'a Buffer, symbol: &str) -> &'a ratatui::buffer::Cell {
        buf.content
            .iter()
            .find(|cell| cell.symbol() == symbol)
            .unwrap_or_else(|| panic!("the rendered frame holds {symbol:?}"))
    }

    fn theme_rgb(role: Color) -> (u8, u8, u8) {
        match role {
            Color::Rgb(r, g, b) => (r, g, b),
            other => panic!("the default theme's roles are RGB, got {other:?}"),
        }
    }

    #[test]
    fn a_rendered_frame_quantizes_to_the_256_palette_with_modifiers_intact() {
        let buf = rendered_frame(ColorDepth::Ansi256);
        let (r, g, b) = theme_rgb(crate::theme::Theme::default().assistant);
        assert_eq!(
            cell_of(&buf, "A").fg,
            Color::Indexed(capr::nearest_256(r, g, b)),
        );
        assert_eq!(
            cell_of(&buf, "A").modifier,
            Modifier::BOLD,
            "the theme cell's bold survives the depth mapping"
        );
        assert_eq!(
            cell_of(&buf, "u").modifier,
            Modifier::UNDERLINED,
            "the theme cell's underline survives the depth mapping"
        );
        assert_eq!(
            cell_of(&buf, "h").fg,
            Color::Indexed(196),
            "hudr's 256 index is already a palette entry"
        );
        assert_eq!(
            cell_of(&buf, "h").modifier,
            Modifier::BOLD,
            "hudr's bold survives the depth mapping"
        );
        for cell in &buf.content {
            assert!(
                !matches!(cell.fg, Color::Rgb(..)) && !matches!(cell.bg, Color::Rgb(..)),
                "no RGB survives at 256: {cell:?}"
            );
        }
    }

    #[test]
    fn a_rendered_frame_quantizes_to_the_base_16_palette_with_modifiers_intact() {
        let buf = rendered_frame(ColorDepth::Ansi16);
        assert_eq!(
            cell_of(&buf, "W").fg,
            Color::White,
            "pure white is base-16 bright white"
        );
        assert_eq!(
            cell_of(&buf, "r").fg,
            Color::LightRed,
            "pure red is base-16 bright red"
        );
        for cell in &buf.content {
            assert!(
                !matches!(cell.fg, Color::Rgb(..) | Color::Indexed(..))
                    && !matches!(cell.bg, Color::Rgb(..) | Color::Indexed(..)),
                "only named base-16 or Reset colours survive at 16: {cell:?}"
            );
        }
        assert_eq!(cell_of(&buf, "A").modifier, Modifier::BOLD);
        assert_eq!(cell_of(&buf, "u").modifier, Modifier::UNDERLINED);
        assert_eq!(
            cell_of(&buf, "h").fg,
            Color::LightRed,
            "hudr's 196 decodes to red and lands on a base-16 named colour"
        );
        assert_eq!(cell_of(&buf, "h").modifier, Modifier::BOLD);
    }

    #[test]
    fn a_rendered_frame_resets_colour_but_keeps_modifiers_at_never() {
        let buf = rendered_frame(ColorDepth::None);
        for cell in &buf.content {
            assert_eq!(cell.fg, Color::Reset, "no foreground colour: {cell:?}");
            assert_eq!(cell.bg, Color::Reset, "no background colour: {cell:?}");
        }
        assert_eq!(
            cell_of(&buf, "A").modifier,
            Modifier::BOLD,
            "bold still reads on a monochrome frame"
        );
        assert_eq!(
            cell_of(&buf, "u").modifier,
            Modifier::UNDERLINED,
            "underline still reads on a monochrome frame"
        );
        assert_eq!(cell_of(&buf, "h").modifier, Modifier::BOLD);
    }
}
