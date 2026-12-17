//! The final pass over a drawn frame: the ASCII glyph substitution and the
//! colour-depth mapping.
//!
//! Everything the UI draws ends up in one [`Buffer`] — theme colours, syntect's
//! token styles, the splash's own RGB trail, a custom status line's ANSI, and
//! hudr's embedded bar. So one pass over that buffer is the single authority on
//! what reaches a terminal that cannot take the rich forms. It runs as the last
//! statement of [`crate::ui::draw`], after the selection has read the real cells
//! into the clipboard.
//!
//! # Glyphs
//!
//! The runes hrdr draws are mapped one cell to one ASCII cell. A wide rune
//! (`🔑`) replaces the symbol its first cell holds and leaves the continuation
//! cell alone, so the layout and the click rects never shift. Braille, box
//! drawing and block elements cover more than the inventory names, so those
//! ranges are mapped too; anything else non-ASCII becomes `?`, except a grapheme
//! of several scalars that keeps its base when that base is ASCII. The literals in
//! the source stay Unicode — this pass rewrites them at draw time, which keeps
//! one table instead of hundreds of call sites and keeps the tests that assert
//! on the Unicode literals honest.
//!
//! # Colour
//!
//! Foreground and background are mapped independently and modifiers are left
//! untouched, so bold, reverse and underline still read on a monochrome frame:
//! [`ColorDepth::Ansi256`] quantizes an [`Color::Rgb`] with hudr's own
//! `rgb_to_ansi256`; [`ColorDepth::Ansi16`] maps an `Rgb` and any `Indexed` above
//! the base 16 to the nearest xterm base-16 entry; [`ColorDepth::None`] resets
//! both. Named colours and [`Color::Reset`] already mean a base ANSI value and
//! pass through every depth except `None`.

use hrdr_app::{ColorDepth, Glyphs};
use ratatui::buffer::Buffer;
use ratatui::style::Color;

/// The 1:1 replacements for the runes hrdr draws itself, and for the ones a
/// tool's own output text carries into the transcript (`↳`).
///
/// The braille frames cycle through `| / - \` in the spinner's own order, so the
/// animation survives the fallback even though the pass sees one cell at a time.
const REPLACEMENTS: &[(char, &str)] = &[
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
    ('•', "*"),
    ('🔑', "*"),
    ('⚠', "!"),
    ('❯', ">"),
    ('🤖', "*"),
    // Drawn text from outside this crate's chrome: the cost floor in `/status`
    // and `/cost`, the paused mark in the goal list, and the minus in a config
    // warning.
    ('≥', ">"),
    ('⏸', "|"),
    ('−', "-"),
    // The terminal title is an OSC string, never a frame cell, but hudr's own
    // bar can still emit these and the title's runes cost nothing to name.
    ('✅', "+"),
    ('❓', "?"),
    ('💤', "z"),
    ('⏳', "~"),
];

/// Every rune the ASCII pass maps, for the frame test that scans for survivors.
///
/// Derived from [`REPLACEMENTS`] rather than copied, so a mapping added to the
/// table can never leave the scan blind to the rune it maps; the extra entries
/// are one representative per mapped range (braille, box drawing, block
/// elements), which [`range_symbol`] covers beyond the table.
#[cfg(test)]
pub(crate) fn inventory() -> Vec<char> {
    REPLACEMENTS
        .iter()
        .map(|(rune, _)| *rune)
        .chain([
            '⠿', '─', '┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼', '═', '║', '╔', '╗', '╚', '╝',
            '▀', '▄', '▐', '░', '▒', '▓',
        ])
        .collect()
}

/// The xterm base-16 palette, in index order.
const XTERM_BASE16: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00),
    (0x80, 0x00, 0x00),
    (0x00, 0x80, 0x00),
    (0x80, 0x80, 0x00),
    (0x00, 0x00, 0x80),
    (0x80, 0x00, 0x80),
    (0x00, 0x80, 0x80),
    (0xc0, 0xc0, 0xc0),
    (0x80, 0x80, 0x80),
    (0xff, 0x00, 0x00),
    (0x00, 0xff, 0x00),
    (0xff, 0xff, 0x00),
    (0x00, 0x00, 0xff),
    (0xff, 0x00, 0xff),
    (0x00, 0xff, 0xff),
    (0xff, 0xff, 0xff),
];

/// Map `buf` for the resolved glyph set and colour depth. The Unicode plus
/// truecolour default is a no-op: it returns before touching a cell, so the
/// rich frame is byte-for-byte what it would have been.
pub(crate) fn sanitize(buf: &mut Buffer, glyphs: Glyphs, depth: ColorDepth) {
    if glyphs == Glyphs::Unicode && depth == ColorDepth::TrueColor {
        return;
    }
    let ascii = glyphs.is_ascii();
    // Reused for every borrowed replacement (a decomposed grapheme keeps its
    // own base letter), so the pass allocates once rather than per cell.
    let mut mapped = String::new();
    for cell in &mut buf.content {
        if ascii && !cell.symbol().is_ascii() {
            mapped.clear();
            mapped.push_str(ascii_symbol(cell.symbol()));
            cell.set_symbol(&mapped);
        }
        match depth {
            ColorDepth::TrueColor => {}
            ColorDepth::Ansi256 => {
                cell.fg = ansi256(cell.fg);
                cell.bg = ansi256(cell.bg);
            }
            ColorDepth::Ansi16 => {
                cell.fg = quantize16(cell.fg);
                cell.bg = quantize16(cell.bg);
            }
            ColorDepth::None => {
                cell.fg = Color::Reset;
                cell.bg = Color::Reset;
            }
        }
    }
}

/// One cell's ASCII replacement: the inventory's exact entry, the base letter of
/// a decomposed grapheme, then the range rules, then `?` for a rune the pass
/// does not know.
fn ascii_symbol(symbol: &str) -> &str {
    let mut chars = symbol.chars();
    let Some(first) = chars.next() else {
        return "?";
    };
    if let Some((_, replacement)) = REPLACEMENTS.iter().find(|(rune, _)| *rune == first) {
        return replacement;
    }
    // A grapheme of more than one scalar (an emoji plus its variation selector, a
    // decomposed `e` plus its accent) keeps its base when that base is ASCII: the
    // rest is zero-width and dropping it is what makes the cell ASCII. A
    // non-ASCII base has no one-cell substitution, so `?` says what it is.
    if chars.next().is_some() {
        return if first.is_ascii() {
            &symbol[..first.len_utf8()]
        } else {
            "?"
        };
    }
    range_symbol(first)
}

/// The range rules for braille, box drawing and block elements. Everything the
/// inventory names exactly is already handled by [`REPLACEMENTS`]; these cover
/// the rest of the block, so a rune added to the source tomorrow is still ASCII.
fn range_symbol(c: char) -> &'static str {
    match c {
        '\u{2800}'..='\u{28ff}' => "|",
        '\u{2500}'..='\u{257f}' => match c {
            '─' | '━' | '═' => "-",
            '│' | '┃' | '║' => "|",
            _ => "+",
        },
        '\u{2580}'..='\u{259f}' => match c {
            '▌' | '▐' => "|",
            '░' => ".",
            _ => "#",
        },
        _ => "?",
    }
}

/// The xterm 256-colour quantizer, for an [`Color::Rgb`] only: an existing index
/// is already a palette entry and is kept. hudr's `rgb_to_ansi256` is the one
/// quantizer hrdr uses elsewhere, and it skips the theme-owned base-16 slots.
fn ansi256(color: Color) -> Color {
    match color {
        Color::Rgb(r, g, b) => Color::Indexed(hudr::theme::rgb_to_ansi256(r, g, b)),
        other => other,
    }
}

/// The nearest xterm base-16 entry for a colour, by squared sRGB distance.
///
/// An [`Color::Rgb`] is decoded directly; an [`Color::Indexed`] above the base
/// 16 is decoded through the xterm palette first, so hudr's own 256-colour bar
/// lands on a base colour like the theme's RGB does. Named colours and
/// [`Color::Reset`] already mean a base ANSI value and pass through.
fn quantize16(color: Color) -> Color {
    match color {
        Color::Rgb(r, g, b) => Color::Indexed(nearest_base16(r, g, b)),
        Color::Indexed(index) if index > 15 => {
            let (r, g, b) = xterm_rgb(index);
            Color::Indexed(nearest_base16(r, g, b))
        }
        other => other,
    }
}

/// The RGB the xterm palette assigns to a cube or grayscale `index`: `16..=231`
/// is the 6x6x6 colour cube, `232..=255` the 24-step grayscale ramp. The caller
/// keeps an index inside the base 16 as it is, so those are never decoded here.
fn xterm_rgb(index: u8) -> (u8, u8, u8) {
    debug_assert!(index > 15, "a base-16 index is not decoded here");
    const CUBE: [u8; 6] = [0x00, 0x5f, 0x87, 0xaf, 0xd7, 0xff];
    match index {
        16..=231 => {
            let n = usize::from(index - 16);
            (CUBE[n / 36], CUBE[(n / 6) % 6], CUBE[n % 6])
        }
        _ => {
            let gray = 8 + 10 * (index - 232);
            (gray, gray, gray)
        }
    }
}

/// The index of the base-16 entry closest to `(r, g, b)` by squared sRGB
/// distance; a tie keeps the lower index.
fn nearest_base16(r: u8, g: u8, b: u8) -> u8 {
    let sq = |a: u8, b: u8| {
        let d = u32::from(a.abs_diff(b));
        d * d
    };
    let mut best = 0u8;
    let mut best_distance = u32::MAX;
    for (index, (pr, pg, pb)) in XTERM_BASE16.iter().enumerate() {
        let distance = sq(r, *pr) + sq(g, *pg) + sq(b, *pb);
        if distance < best_distance {
            best_distance = distance;
            best = index as u8;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::{Position, Rect};
    use ratatui::style::{Modifier, Style};
    use ratatui::text::{Line, Span};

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

    #[test]
    fn the_ascii_table_is_one_cell_of_ascii_per_rune() {
        let mut seen = std::collections::HashSet::new();
        for &(rune, ascii) in REPLACEMENTS {
            assert!(seen.insert(rune), "{rune} appears twice in the table");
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

    /// The frame scan is derived from the replacement table, so a rune added to
    /// one cannot be missing from the other.
    #[test]
    fn the_scan_covers_every_mapping() {
        let covered = inventory();
        for &(rune, ascii) in REPLACEMENTS {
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

    /// Every rune the frame scan looks for has a mapping: the table's own, and
    /// the range rules' representatives.
    #[test]
    fn every_scanned_rune_has_a_mapping() {
        for rune in inventory() {
            let symbol = rune.to_string();
            let mapped = ascii_symbol(&symbol);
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
        assert_eq!(ascii_symbol("é"), "?", "an unmapped non-ASCII rune");
        assert_eq!(ascii_symbol("日本語"), "?", "a multi-scalar symbol");
        assert_eq!(ascii_symbol(""), "?");
    }

    /// A grapheme of more than one scalar keeps an ASCII base: NFD `e` plus a
    /// combining accent is still an `e`, and the accent, being zero-width, is
    /// what the replacement drops. A non-ASCII base has no one-cell form.
    #[test]
    fn a_decomposed_grapheme_keeps_its_ascii_base() {
        assert_eq!(ascii_symbol("e\u{301}"), "e", "NFD e-acute");
        assert_eq!(ascii_symbol("\u{301}"), "?", "a bare combining mark");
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
            "the wide rune's continuation cell is untouched, so the geometry holds"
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
        assert_eq!(
            first.fg,
            Color::Indexed(hudr::theme::rgb_to_ansi256(255, 0, 0))
        );
        assert_eq!(
            buf.cell(Position::new(1, 0)).unwrap().fg,
            Color::Indexed(196),
            "an existing index is a palette entry already"
        );
        assert_eq!(
            buf.cell(Position::new(2, 0)).unwrap().bg,
            Color::Indexed(hudr::theme::rgb_to_ansi256(0, 128, 255))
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
            Color::Indexed(9),
            "pure red is the base-16 bright red"
        );
        assert_eq!(
            buf.cell(Position::new(1, 0)).unwrap().fg,
            Color::Indexed(9),
            "index 196 decodes to red and lands on the same base entry"
        );
        assert_eq!(
            buf.cell(Position::new(4, 0)).unwrap().fg,
            Color::Indexed(15),
            "pure white is the base-16 bright white"
        );
        assert_eq!(
            buf.cell(Position::new(5, 0)).unwrap().fg,
            Color::Indexed(9),
            "an index already inside 0..=15 is kept"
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
    fn quantize16_picks_the_nearest_base_entry_and_keeps_the_rest() {
        assert_eq!(quantize16(Color::Rgb(255, 255, 255)), Color::Indexed(15));
        assert_eq!(quantize16(Color::Rgb(255, 0, 0)), Color::Indexed(9));
        assert_eq!(quantize16(Color::Rgb(0, 0, 0)), Color::Indexed(0));
        assert_eq!(quantize16(Color::Rgb(128, 0, 0)), Color::Indexed(1));
        assert_eq!(quantize16(Color::Indexed(196)), Color::Indexed(9));
        assert_eq!(
            quantize16(Color::Indexed(232)),
            Color::Indexed(0),
            "the grayscale ramp's first entry is nearest to black"
        );
        assert_eq!(quantize16(Color::Indexed(9)), Color::Indexed(9));
        assert_eq!(quantize16(Color::Reset), Color::Reset);
        assert_eq!(quantize16(Color::Red), Color::Red);
    }

    #[test]
    fn xterm_rgb_decodes_the_cube_and_the_gray_ramp() {
        assert_eq!(xterm_rgb(16), (0, 0, 0));
        assert_eq!(xterm_rgb(196), (255, 0, 0));
        assert_eq!(xterm_rgb(231), (255, 255, 255));
        assert_eq!(xterm_rgb(232), (8, 8, 8));
        assert_eq!(xterm_rgb(255), (238, 238, 238));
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
        use ratatui::{Terminal, backend::TestBackend};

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
            Color::Indexed(hudr::theme::rgb_to_ansi256(r, g, b)),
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
            Color::Indexed(15),
            "pure white is base-16 bright white"
        );
        assert_eq!(
            cell_of(&buf, "r").fg,
            Color::Indexed(9),
            "pure red is base-16 bright red"
        );
        for cell in &buf.content {
            assert!(
                !matches!(cell.fg, Color::Rgb(..)) && !matches!(cell.bg, Color::Rgb(..)),
                "no RGB survives at 16: {cell:?}"
            );
            for color in [cell.fg, cell.bg] {
                if let Color::Indexed(index) = color {
                    assert!(
                        index <= 15,
                        "every index is inside the terminal's base palette: {cell:?}"
                    );
                }
            }
        }
        assert_eq!(cell_of(&buf, "A").modifier, Modifier::BOLD);
        assert_eq!(cell_of(&buf, "u").modifier, Modifier::UNDERLINED);
        assert_eq!(
            cell_of(&buf, "h").fg,
            Color::Indexed(9),
            "hudr's 196 decodes to red and lands on a base-16 entry"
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
