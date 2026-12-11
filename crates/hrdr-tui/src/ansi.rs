//! ANSI SGR → ratatui spans: the one parser behind both status-line paths, so a
//! custom `statusline_command`'s output and hudr's in-process render paint the
//! same way. Only the first line is kept — the status bar is one row tall.
//!
//! Where a sequence starts and ends is not decided here: it comes from
//! [`hrdr_tools::ansi::scan_escape`], the scanner the `shell` tool's cleaner uses
//! too. One measurement means the two can never disagree about whether a byte is
//! text — and the scan walks chars, so no input can send an index into the middle
//! of a character.

use hrdr_tools::ansi::scan_escape;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// Parse the first line of `input` into styled spans.
///
/// SGR — 16-colour, 256-colour and truecolour foreground/background, bold, dim,
/// italic, underline, reverse and their off codes — becomes the span's style.
/// Every other escape (cursor moves, `\x1b[K`, OSC 8 hyperlinks, DCS payloads, a
/// truncated tail) is dropped rather than printed as text, and the text on
/// either side of it stays one run because the style did not move. Only
/// `;`-separated SGR parameters are understood; colon-form (`38:2::…`) is
/// dropped whole and leaves the run's style alone.
// Crate-internal for now: the status-line renderer that writes the row is the
// next slice, so until it lands the tests below are the only caller.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_line(input: &str) -> Vec<Span<'static>> {
    let first = input.split('\n').next().unwrap_or_default();
    // A mid-line CR is a redraw: the row shows what was written after it, the
    // same rule the `shell` tool's cleaner uses. A trailing CR is a CRLF's.
    let line = match first.rfind('\r') {
        Some(at) if at + 1 < first.len() => &first[at + 1..],
        Some(at) => &first[..at],
        None => first,
    };
    let mut spans = Vec::new();
    let mut text = String::new();
    let mut style = Style::default();
    let mut i = 0;
    while i < line.len() {
        // Everything up to the next escape is text under the current style.
        let Some(offset) = line[i..].find('\x1b') else {
            text.push_str(&line[i..]);
            break;
        };
        if offset > 0 {
            text.push_str(&line[i..i + offset]);
            i += offset;
        }
        let escape = scan_escape(line, i);
        i = escape.end;
        let Some(params) = escape.sgr.and_then(parse_params) else {
            // Some other sequence: dropped, and the text around it stays one run
            // because the style did not move.
            continue;
        };
        let mut next_style = style;
        apply_sgr(&mut next_style, &params);
        if next_style != style {
            push_span(&mut spans, &mut text, style);
            style = next_style;
        }
    }
    push_span(&mut spans, &mut text, style);
    spans
}

/// A CSI's parameters as numbers, `Some(vec![])` for a bare `\x1b[m` (which
/// means reset), or `None` when they are not a plain `;`-separated integer list.
fn parse_params(raw: &str) -> Option<Vec<u32>> {
    if raw.is_empty() {
        return Some(Vec::new());
    }
    raw.split(';')
        .map(|part| {
            // An omitted parameter counts as 0 (`\x1b[;1m`).
            if part.is_empty() {
                return Some(0);
            }
            part.parse::<u32>().ok()
        })
        .collect()
}

/// Apply one SGR parameter list to `style`.
fn apply_sgr(style: &mut Style, params: &[u32]) {
    if params.is_empty() {
        *style = Style::default();
        return;
    }
    let mut i = 0;
    while i < params.len() {
        let code = params[i];
        i += 1;
        match code {
            0 => *style = Style::default(),
            1 => style.add_modifier |= Modifier::BOLD,
            2 => style.add_modifier |= Modifier::DIM,
            3 => style.add_modifier |= Modifier::ITALIC,
            4 => style.add_modifier |= Modifier::UNDERLINED,
            7 => style.add_modifier |= Modifier::REVERSED,
            // 22 clears both intensities; the rest clear one attribute each.
            22 => style.add_modifier.remove(Modifier::BOLD | Modifier::DIM),
            23 => style.add_modifier.remove(Modifier::ITALIC),
            24 => style.add_modifier.remove(Modifier::UNDERLINED),
            27 => style.add_modifier.remove(Modifier::REVERSED),
            30..=37 => style.fg = Some(Color::Indexed((code - 30) as u8)),
            90..=97 => style.fg = Some(Color::Indexed((code - 90 + 8) as u8)),
            40..=47 => style.bg = Some(Color::Indexed((code - 40) as u8)),
            100..=107 => style.bg = Some(Color::Indexed((code - 100 + 8) as u8)),
            39 => style.fg = None,
            49 => style.bg = None,
            38 | 48 => {
                let Some((colour, used)) = extended_colour(&params[i..]) else {
                    // A malformed extended colour leaves the rest unreadable.
                    return;
                };
                if code == 38 {
                    style.fg = Some(colour);
                } else {
                    style.bg = Some(colour);
                }
                i += used;
            }
            // Every other code (blink, hidden, fonts, …) has no equivalent here:
            // ignored, and the run it appears in keeps its style.
            _ => {}
        }
    }
}

/// The colour an extended `38`/`48` introduces, plus how many parameters it
/// consumed: `5;n` (256-colour) or `2;r;g;b` (truecolour).
fn extended_colour(rest: &[u32]) -> Option<(Color, usize)> {
    match rest {
        [5, index, ..] => Some((Color::Indexed(u8::try_from(*index).ok()?), 2)),
        [2, r, g, b, ..] => Some((
            Color::Rgb(
                u8::try_from(*r).ok()?,
                u8::try_from(*g).ok()?,
                u8::try_from(*b).ok()?,
            ),
            4,
        )),
        _ => None,
    }
}

/// Flush the pending text run as a span, if there is any.
fn push_span(spans: &mut Vec<Span<'static>>, text: &mut String, style: Style) {
    if !text.is_empty() {
        spans.push(Span::styled(std::mem::take(text), style));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts<'a>(spans: &'a [Span<'static>]) -> Vec<&'a str> {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn plain_text_is_one_unstyled_span() {
        let spans = parse_line(" hello world ");
        assert_eq!(texts(&spans), [" hello world "]);
        assert_eq!(spans[0].style, Style::default());
    }

    #[test]
    fn bold_and_colour_stop_at_a_reset() {
        let spans = parse_line("\x1b[1;31mred bold\x1b[0mplain");
        assert_eq!(texts(&spans), ["red bold", "plain"]);
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(1)));
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[1].style, Style::default());
    }

    /// Each supported attribute applies and clears on its own off code.
    #[test]
    fn attributes_turn_on_and_off() {
        let spans =
            parse_line("\x1b[7mr\x1b[27mn\x1b[3mi\x1b[23mn\x1b[4mu\x1b[24mn\x1b[2md\x1b[22mn");
        let modifier_at = |index: usize| spans[index].style.add_modifier;
        assert_eq!(modifier_at(0), Modifier::REVERSED);
        assert_eq!(modifier_at(1), Modifier::empty());
        assert_eq!(modifier_at(2), Modifier::ITALIC);
        assert_eq!(modifier_at(3), Modifier::empty());
        assert_eq!(modifier_at(4), Modifier::UNDERLINED);
        assert_eq!(modifier_at(5), Modifier::empty());
        assert_eq!(modifier_at(6), Modifier::DIM);
        assert_eq!(modifier_at(7), Modifier::empty());
    }

    /// 256-colour and truecolour, foreground and background, plus the default
    /// colour codes that walk each back.
    #[test]
    fn extended_colours_become_indexed_and_rgb() {
        let spans =
            parse_line("\x1b[38;5;196mX\x1b[48;5;21mY\x1b[38;2;10;20;30m\x1b[48;2;40;50;60mZ");
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(196)));
        // The background set for "Y" also covers the rest of the run.
        assert_eq!(spans[1].style.bg, Some(Color::Indexed(21)));
        assert_eq!(spans[1].style.fg, Some(Color::Indexed(196)));
        assert_eq!(spans[2].style.fg, Some(Color::Rgb(10, 20, 30)));
        assert_eq!(spans[2].style.bg, Some(Color::Rgb(40, 50, 60)));

        let spans = parse_line("\x1b[31;41ma\x1b[39mb\x1b[49mc");
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(1)));
        assert_eq!(spans[0].style.bg, Some(Color::Indexed(1)));
        assert_eq!(spans[1].style.fg, None);
        assert_eq!(spans[1].style.bg, Some(Color::Indexed(1)));
        assert_eq!(spans[2].style.bg, None);
    }

    /// Bright foreground/background; a 256-colour index that is not a palette
    /// index is dropped instead of wrapping to a wrong colour.
    #[test]
    fn bright_colours_and_out_of_range_indexes() {
        let spans = parse_line("\x1b[97;104mA\x1b[38;5;300mB");
        assert_eq!(texts(&spans), ["AB"]);
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(15)));
        assert_eq!(spans[0].style.bg, Some(Color::Indexed(12)));
    }

    /// A code we do not implement leaves the style alone rather than resetting.
    #[test]
    fn an_unknown_code_is_ignored() {
        let spans = parse_line("\x1b[1ma\x1b[53mb\x1b[999mc");
        assert_eq!(texts(&spans), ["abc"]);
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    /// OSC 8 hyperlinks, erase-line and cursor-move sequences never reach the row.
    #[test]
    fn hyperlinks_and_cursor_codes_are_stripped() {
        let spans = parse_line("\x1b]8;;https://example.sh\x07link\x1b]8;;\x07 \x1b[Kdone");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "link done");

        let spans = parse_line("\x1b[2J\x1b[1;1Hhome\x1b[0m");
        assert_eq!(texts(&spans), ["home"]);
    }

    /// A sequence cut off by the end of the line is dropped, and the text before
    /// it survives.
    #[test]
    fn a_truncated_trailing_escape_is_dropped() {
        assert_eq!(texts(&parse_line("text\x1b[1")), ["text"]);
        assert_eq!(texts(&parse_line("text\x1b")), ["text"]);
        assert_eq!(
            texts(&parse_line("text\x1b]8;;https://example.sh")),
            ["text"]
        );
        assert!(parse_line("\x1b[").is_empty());
    }

    /// An `ESC` followed by a multi-byte char is a mangled two-byte escape: it is
    /// dropped whole, and the parser never reads half a character.
    #[test]
    fn a_multibyte_char_after_esc_does_not_panic() {
        assert!(parse_line("\x1bé").is_empty());
        assert!(parse_line("\x1b\u{fffd}").is_empty());
        // The pair is one mangled two-byte escape; the rest is still text.
        assert_eq!(texts(&parse_line("\x1bétail")), ["tail"]);
    }

    /// Charset designation and DCS bodies are sequences too: their bytes are not
    /// the row.
    #[test]
    fn charset_and_string_sequences_are_dropped_whole() {
        assert_eq!(texts(&parse_line("\x1b(Bhello")), ["hello"]);
        assert_eq!(texts(&parse_line("\x1bP+q544e\x1b\\x")), ["x"]);
        assert_eq!(texts(&parse_line("\x1b_apc\x1b\\done")), ["done"]);
    }

    /// A CSI running into a non-ASCII char: the char cannot be a final byte, so
    /// it is not consumed as one — the sequence ends in front of it.
    #[test]
    fn a_csi_never_eats_a_multibyte_char() {
        assert_eq!(texts(&parse_line("\x1b[1;2🦀")), ["🦀"]);
        assert_eq!(texts(&parse_line("\x1b[31mred\x1b[🦀")), ["red🦀"]);
    }

    /// A bare `\x1b[m` is a reset, and an omitted parameter counts as 0.
    #[test]
    fn a_bare_reset_and_omitted_parameters() {
        let spans = parse_line("\x1b[1;31mred\x1b[mbare");
        assert_eq!(texts(&spans), ["red", "bare"]);
        assert_eq!(spans[1].style, Style::default());

        // `\x1b[;1m` is `0;1`: reset, then bold.
        let spans = parse_line("\x1b[31ma\x1b[;1mb");
        assert_eq!(texts(&spans), ["a", "b"]);
        assert_eq!(spans[1].style.fg, None);
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
    }

    /// Only the first line is rendered: the status bar is one row. A mid-line CR
    /// is a redraw, so the row shows what was written after it.
    #[test]
    fn multiple_newlines_take_only_the_first_line() {
        assert_eq!(texts(&parse_line("first\nsecond")), ["first"]);
        assert_eq!(texts(&parse_line("first\r\nsecond")), ["first"]);
        assert_eq!(texts(&parse_line("\x1b[31mfirst\nsecond")), ["first"]);
        assert_eq!(texts(&parse_line("loading\r done")), [" done"]);
        assert_eq!(texts(&parse_line("loading\r")), ["loading"]);
    }

    /// A dropped sequence in the middle of a styled run does not split it, and
    /// the style carries across both chunks.
    #[test]
    fn a_style_spanning_text_chunks_stays_applied() {
        let spans = parse_line("\x1b[1;32mone\x1b[K\x1b]8;;x\x07two");
        assert_eq!(texts(&spans), ["onetwo"]);
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(2)));
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    // ── deterministic property / fuzz-style stress test ───────────────────────

    /// The piece list `hrdr-tools`' cleaner is fuzzed with, plus the pieces only
    /// this parser cares about (SGR runs it turns into spans). Anything a real
    /// status-line command emits is a concatenation of these, so the invariants
    /// cover it.
    const PIECES: &[&str] = &[
        "plain text ",
        "error[E0308]",
        "\x1b",
        "\x1b[",
        "\x1b[31m",
        "\x1b[0m",
        "\x1b[m",
        "\x1b[;1m",
        "\x1b[1;31m",
        "\x1b[38;5;208m",
        "\x1b[38;2;255;0;128m",
        "\x1b[48;2;1;2;3m",
        "\x1b[?25l",
        "\x1b[2K\x1b[1G",
        "\x1b[12345;67890",
        "\x1b]",
        "\x1b]0;window title\x07",
        "\x1b]8;;file:///tmp/a.rs\x1b\\a.rs\x1b]8;;\x1b\\",
        "\x1b]52;c;unterminated",
        "\x1bP+q544e\x1b\\",
        "\x1b_apc body\x1b\\",
        "\x1b(B",
        "\x1b)0",
        "\x1b#8",
        "\x1b=",
        "\x1b>",
        "\r",
        "\r\n",
        "\n",
        "\t",
        "\0",
        "\x07",
        "€",
        "🦀",
        "日本語",
        "e\u{0301}",
    ];

    /// Deterministic xorshift: a fixed seed keeps a failure reproducible.
    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    #[test]
    fn prop_parse_line_never_panics_leaks_an_escape_or_grows() {
        let mut rng = Rng(0x0005_EED0_FA11_0001);
        let mut rendered_any = false;
        for case in 0..500 {
            let mut input = String::new();
            for _ in 0..rng.gen_range(24) {
                input.push_str(PIECES[rng.gen_range(PIECES.len())]);
            }
            // A mid-sequence cut is a truncated tail, which must not panic either.
            if !input.is_empty() && rng.gen_range(3) == 0 {
                let mut cut = rng.gen_range(input.len() + 1);
                while cut > 0 && !input.is_char_boundary(cut) {
                    cut -= 1;
                }
                input.truncate(cut);
            }

            let spans = parse_line(&input);
            let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                !text.contains('\x1b'),
                "case {case}: an escape survived as text: {text:?}"
            );
            assert!(
                text.len() <= input.len(),
                "case {case}: parse grew the text ({} > {})",
                text.len(),
                input.len()
            );
            // No empty spans: a run is only emitted when it has content.
            assert!(
                spans.iter().all(|s| !s.content.is_empty()),
                "case {case}: an empty span was emitted"
            );
            // With no escapes or carriage returns, the row is the text itself —
            // the check an always-empty parser would fail.
            if !input.contains('\x1b') && !input.contains('\r') {
                assert_eq!(
                    text,
                    input.split('\n').next().unwrap_or_default(),
                    "case {case}: plain text was not rendered"
                );
            }
            if !text.is_empty() {
                rendered_any = true;
            }
        }
        assert!(rendered_any, "no case rendered any text");
    }
}
