//! Turn terminal output into the text a terminal would have *shown*.
//!
//! A program writing to a pipe still often emits colour: `rustfmt --check`
//! colours its diff unconditionally, and any tool with `color.ui = always` in the
//! user's config does the same. Those bytes are addressed to a terminal, and
//! nothing downstream of a tool call is one — the model reads
//! `\x1b[31m-        let b1 = …` where a terminal shows `-        let b1 = …`, and
//! pays tokens for the difference. Worse, the escape survives into the transcript
//! and out to whatever renders it, so the noise is charged twice.
//!
//! So a tool's captured output is cleaned before it becomes a result: escape
//! sequences are dropped, and a line that a carriage return overwrote is reduced
//! to what would have been left on screen. What is removed is *presentation* —
//! nothing that carries meaning for a reader of the text.
//!
//! A caller that genuinely wants the raw bytes — a model checking that its own
//! CLI emits the right colour, or that a progress line redraws — asks for them
//! (`keep_ansi` on the `shell` tool) and this is skipped entirely. That is the
//! only way to see escapes, which is the point: the escape hatch is explicit, so
//! the default can be clean without hiding anything.

use std::borrow::Cow;

/// One escape sequence, as [`scan_escape`] measured it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Escape<'a> {
    /// The byte offset just past the sequence — `text.len()` when the sequence
    /// is cut off by the end of `text`.
    pub end: usize,
    /// The parameter bytes of a `CSI … m` (SGR), and `None` for every other
    /// sequence. Empty for a bare `ESC [ m`, which is a reset.
    pub sgr: Option<&'a str>,
}

/// Measure the escape sequence that starts at `start`, the index of its `ESC`
/// byte.
///
/// This is the one scanner behind both consumers — [`clean`] here, and
/// `hrdr-tui`'s SGR-to-spans parser — so the two cannot disagree about where a
/// sequence ends. It walks `char`s rather than bytes, so no offset it returns
/// can land inside a multi-byte character, and no `start` inside the text can
/// panic it:
///
/// * **CSI** (`ESC [ … final`) — parameter and intermediate bytes run
///   `0x20..=0x3f`, and only the next ASCII byte in `0x40..=0x7e` ends the
///   sequence. Anything else (a multi-byte char, a control byte, the end of the
///   text) is *not* taken as the final: the sequence stops in front of it, so it
///   stays text. `ESC [ 1 ; 2 🦀` therefore drops the parameters and keeps the
///   crab, where reading bytes would have eaten half of it. `sgr` is set only
///   for a final `m` with no intermediate bytes — the shape SGR actually has.
/// * **OSC** (`ESC ] … BEL` or `ESC ] … ESC \`) — window titles, and the
///   hyperlinks tools now wrap file paths in.
/// * **DCS / APC / PM / SOS** (`ESC P` / `X` / `^` / `_ … ESC \`) — string
///   sequences, whose payload would otherwise leak out as text.
/// * **Charset designation** (`ESC ( ) * + % #`) — exactly one more char.
/// * **Anything else** — a two-byte escape (`ESC =`, `ESC c`, and a mangled
///   `ESC` + non-ASCII char that could never be a real sequence's second byte):
///   the `ESC` and that one char, nothing more.
///
/// A string sequence reached by an `ESC` that is not followed by `\` ends in
/// front of it, so the scan resumes at that `ESC` instead of swallowing the rest
/// of the text; one with no terminator at all ends at `text.len()`.
pub fn scan_escape(text: &str, start: usize) -> Escape<'_> {
    let truncated = Escape {
        end: text.len(),
        sgr: None,
    };
    // `get` rather than slicing: a `start` at the last byte, past the end, or
    // (from a public caller) `usize::MAX` is answered with a truncation, not a
    // panic.
    let Some(rest) = start.checked_add(1).and_then(|i| text.get(i..)) else {
        return truncated;
    };
    let Some(lead) = rest.chars().next() else {
        // A lone `ESC` at the end of the text.
        return truncated;
    };
    let after_lead = start + 1 + lead.len_utf8();
    match lead {
        '[' => {
            let mut i = after_lead;
            let mut intermediate = false;
            while let Some(c) = text[i..].chars().next() {
                match c {
                    '\x20'..='\x2f' => {
                        intermediate = true;
                        i += 1;
                    }
                    '\x30'..='\x3f' => i += 1,
                    _ => break,
                }
            }
            match text[i..].chars().next() {
                Some(c) if ('\x40'..='\x7e').contains(&c) => Escape {
                    end: i + 1,
                    sgr: (c == 'm' && !intermediate).then(|| &text[after_lead..i]),
                },
                _ => Escape { end: i, sgr: None },
            }
        }
        ']' => Escape {
            end: scan_string(text, after_lead, true),
            sgr: None,
        },
        'P' | 'X' | '^' | '_' => Escape {
            end: scan_string(text, after_lead, false),
            sgr: None,
        },
        '(' | ')' | '*' | '+' | '%' | '#' => {
            let end = match text[after_lead..].chars().next() {
                Some(c) => after_lead + c.len_utf8(),
                None => text.len(),
            };
            Escape { end, sgr: None }
        }
        _ => Escape {
            end: after_lead,
            sgr: None,
        },
    }
}

/// Where the body of a string sequence starting at `from` ends: past the `BEL`
/// that terminates an OSC (when `bel` — a `BEL` inside a DCS payload is just a
/// control byte), past an `ESC \`, in front of any other `ESC`, or at the end of
/// the text.
fn scan_string(text: &str, from: usize, bel: bool) -> usize {
    let mut i = from;
    while let Some(c) = text[i..].chars().next() {
        match c {
            '\x07' if bel => return i + 1,
            '\x1b' => {
                return if text[i + 1..].starts_with('\\') {
                    i + 2
                } else {
                    i
                };
            }
            _ => i += c.len_utf8(),
        }
    }
    text.len()
}

/// Clean one chunk of captured terminal output — typically a single line.
///
/// Returns a borrow when there is nothing to strip, which is the common case: a
/// build that prints plain text allocates nothing here.
pub fn clean(text: &str) -> Cow<'_, str> {
    if !needs_clean(text) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(clean_owned(text))
}

/// Whether [`clean`] would change `text` — a byte scan, no allocation.
///
/// Separate from `clean` so a caller holding an owned `String` (every line the
/// `shell` tool reads) can skip cleaning entirely rather than round-tripping a
/// `Cow` back into a fresh allocation.
pub fn needs_clean(text: &str) -> bool {
    text.bytes().any(|b| b == 0x1b || b == b'\r')
}

fn clean_owned(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let Some(offset) = rest.find(['\x1b', '\r']) else {
            out.push_str(rest);
            break;
        };
        if offset > 0 {
            out.push_str(&rest[..offset]);
            i += offset;
        }
        if text.as_bytes()[i] == b'\r' {
            // A carriage return returns the cursor to the start of the line, and
            // what follows overwrites what came before it — that is how a progress
            // bar redraws in place. What a reader would see is the LAST thing
            // written, so drop everything written so far on this line.
            //
            // Only mid-line. A trailing `\r` is a CRLF line ending with its `\n`
            // already consumed by the line reader, and dropping the line's whole
            // content for that would delete every line on Windows.
            if i + 1 < text.len() {
                out.clear();
            }
            i += 1;
        } else {
            // [`scan_escape`] always advances past the `ESC`, so a sequence
            // truncated at the end of the chunk simply ends it.
            i = scan_escape(text, i).end;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reported case: `rustfmt --check` colours its diff, and every one of
    /// those sequences reached the model as literal text.
    #[test]
    fn a_coloured_diff_reads_as_the_diff() {
        let raw = "\x1b[31m-        let b1 = make_snapshot(\n\x1b[m\x1b[32m+        let b1 = make_snapshot(TickId::from_raw(1));\n\x1b[m";
        assert_eq!(
            clean(raw),
            "-        let b1 = make_snapshot(\n+        let b1 = make_snapshot(TickId::from_raw(1));\n"
        );
    }

    /// Clean text is passed through untouched, and without an allocation — most
    /// output is not coloured, and this runs on every line of every command.
    #[test]
    fn clean_text_is_borrowed_not_rebuilt() {
        let plain = "   Compiling hrdr-tools v0.8.4\n";
        assert!(matches!(clean(plain), Cow::Borrowed(_)));
        assert_eq!(clean(plain), plain);
        assert!(!needs_clean(plain));
    }

    /// A progress bar redraws in place: what a reader would see is the last thing
    /// written, not all forty attempts concatenated.
    #[test]
    fn a_redrawn_progress_line_collapses_to_what_is_left_on_screen() {
        assert_eq!(clean("  0/10\r  5/10\r 10/10 done"), " 10/10 done");
        // A CRLF line ending, whose `\n` the line reader already took. The line's
        // content must survive — this is every line of output on Windows.
        assert_eq!(clean("Compiling\r"), "Compiling");
    }

    /// Cursor and erase sequences go the same way as colour: a build that erases
    /// the line before rewriting it leaves only the text.
    #[test]
    fn cursor_and_erase_sequences_are_dropped() {
        assert_eq!(clean("\x1b[2K\x1b[1G\x1b[Kbuilding"), "building");
        assert_eq!(clean("a\x1b[3Db"), "ab");
    }

    /// OSC — window titles, and the hyperlinks tools now wrap paths in — under
    /// both terminators. The link *text* is content and stays.
    #[test]
    fn osc_sequences_are_dropped_but_their_text_stays() {
        assert_eq!(clean("\x1b]0;a title\x07ready"), "ready");
        assert_eq!(
            clean("\x1b]8;;file:///tmp/a.rs\x1b\\a.rs\x1b]8;;\x1b\\"),
            "a.rs"
        );
    }

    /// A sequence cut in half by the line boundary must not leak its tail, and
    /// must not swallow the text after it either.
    #[test]
    fn a_truncated_sequence_does_not_leak() {
        assert_eq!(clean("done\x1b"), "done");
        assert_eq!(clean("done\x1b["), "done");
        // Charset selection takes exactly one more byte — not the word after it.
        assert_eq!(clean("\x1b(Bplain"), "plain");
    }

    /// An `ESC` followed by a multi-byte char is a mangled two-byte escape: the
    /// `ESC` and that one char are dropped, the char is never half-read, and
    /// nothing panics.
    #[test]
    fn a_multibyte_char_after_esc_is_dropped_not_sliced() {
        assert_eq!(clean("\x1bé"), "");
        assert_eq!(clean("\x1b\u{fffd}tail"), "tail");
        assert_eq!(clean("a\x1béb"), "ab");
    }

    /// A CSI that runs into a non-ASCII char: the char cannot be a final byte, so
    /// the sequence stops in front of it and the char stays — it used to be
    /// dropped out of the sequence and then printed as `1;2🦀`.
    #[test]
    fn a_csi_never_consumes_a_multibyte_char() {
        assert_eq!(clean("\x1b[1;2🦀"), "🦀");
        assert_eq!(clean("\x1b[31mred\x1b[🦀"), "red🦀");
    }

    /// String sequences whose payload is not text: DCS/APC/PM/SOS run to `ESC \`
    /// and their body never reaches the reader, where the old catch-all dropped
    /// only the introducer and printed the rest.
    #[test]
    fn string_sequences_do_not_leak_their_payload() {
        assert_eq!(clean("\x1bP+q544e\x1b\\x"), "x");
        assert_eq!(clean("\x1b_some apc\x1b\\after"), "after");
        assert_eq!(clean("\x1b^pm\x1b\\!"), "!");
        assert_eq!(clean("\x1bXunterminated"), "");
        // A BEL is only a terminator for OSC; inside DCS it is payload.
        assert_eq!(clean("\x1bPq\x07still payload\x1b\\ok"), "ok");
        // A non-ST `ESC` ends a string sequence in front of itself, so scanning
        // resumes there and the SGR after it still applies.
        assert_eq!(clean("\x1b]0;x\x1b[31mred"), "red");
        // A CSI stops in front of a control byte: the byte is text, not a final.
        assert_eq!(clean("\x1b[1\x08x"), "\x08x");
    }

    /// The scanner both consumers share: where each sequence ends, and which ones
    /// carry SGR parameters.
    #[test]
    fn scan_escape_measures_every_sequence_shape() {
        let scan = |text: &str| {
            let e = scan_escape(text, 0);
            (e.end, e.sgr.map(str::to_string))
        };
        assert_eq!(scan("\x1b[1;31mrest"), (7, Some("1;31".to_string())));
        assert_eq!(scan("\x1b[mrest"), (3, Some(String::new())));
        assert_eq!(scan("\x1b[2Krest"), (4, None));
        // Intermediates are not SGR parameters, even with a final `m`.
        assert_eq!(scan("\x1b[1 qrest"), (5, None));
        assert_eq!(scan("\x1b[1;2🦀rest"), (5, None));
        assert_eq!(scan("\x1b]0;t\x07rest"), (6, None));
        assert_eq!(scan("\x1b]8;;u\x1b\\rest"), (8, None));
        assert_eq!(scan("\x1bPq\x1b\\rest"), (5, None));
        assert_eq!(scan("\x1b(Brest"), (3, None));
        assert_eq!(scan("\x1b=rest"), (2, None));
        assert_eq!(scan("\x1bérest"), (3, None));
        // Truncated sequences end at the end of the text.
        assert_eq!(scan("\x1b"), (1, None));
        assert_eq!(scan("\x1b["), (2, None));
        assert_eq!(scan("\x1b[1;2"), (5, None));
        assert_eq!(scan("\x1b]0;unterminated"), (16, None));
    }

    /// What is NOT presentation stays: tabs and newlines are layout a reader
    /// depends on, and a stray `\x1b`-free control char is left alone.
    #[test]
    fn real_layout_survives() {
        assert_eq!(clean("a\tb\nc\n"), "a\tb\nc\n");
        assert_eq!(
            clean("warning: \x1b[33munused\x1b[0m\tsrc/a.rs"),
            "warning: unused\tsrc/a.rs"
        );
    }

    // ── deterministic property / fuzz-style stress tests ──────────────────────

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
    fn prop_ansi_clean_invariants_under_fuzz() {
        const PIECES: &[&str] = &[
            "plain text ",
            "error[E0308]",
            "\x1b",
            "\x1b[",
            "\x1b[31m",
            "\x1b[0m",
            "\x1b[38;5;208m",
            "\x1b[38;2;255;0;128m",
            "\x1b[?25l",
            "\x1b[2K\x1b[1G",
            "\x1b[12345;67890",
            "\x1b]",
            "\x1b]0;window title\x07",
            "\x1b]8;;file:///tmp/a.rs\x1b\\a.rs\x1b]8;;\x1b\\",
            "\x1b]52;c;unterminated",
            "\x1bP+q544e\x1b\\",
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

        let mut rng = Rng(0xA451_C1EA_4000_0009);

        for case in 0..500 {
            let count = rng.gen_range(24);
            let mut input = String::new();
            for _ in 0..count {
                input.push_str(PIECES[rng.gen_range(PIECES.len())]);
            }
            // Occasionally slice at a random char boundary to produce mid-sequence truncations.
            if !input.is_empty() && rng.gen_range(3) == 0 {
                let mut cut = rng.gen_range(input.len() + 1);
                while cut > 0 && !input.is_char_boundary(cut) {
                    cut -= 1;
                }
                input.truncate(cut);
            }

            let cleaned = clean(&input);
            assert!(
                cleaned.len() <= input.len(),
                "case {case}: clean grew output ({} > {})",
                cleaned.len(),
                input.len()
            );
            assert!(
                !cleaned.contains('\x1b'),
                "case {case}: ESC survived clean: {cleaned:?}"
            );
            assert!(
                !cleaned.contains('\r'),
                "case {case}: CR survived clean: {cleaned:?}"
            );
            assert!(
                !needs_clean(&cleaned),
                "case {case}: cleaned output still reports needs_clean: {cleaned:?}"
            );

            // Idempotence and zero-allocation borrow on already-clean text.
            let second = clean(&cleaned);
            assert!(
                matches!(second, Cow::Borrowed(_)),
                "case {case}: second clean allocated"
            );
            assert_eq!(second, cleaned, "case {case}: clean is not idempotent");

            if !needs_clean(&input) {
                assert!(
                    matches!(cleaned, Cow::Borrowed(_)),
                    "case {case}: clean allocated when needs_clean was false"
                );
                assert_eq!(cleaned.as_ref(), input.as_str());
            }
        }
    }
}
