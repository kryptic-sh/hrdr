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
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => skip_escape(&mut chars),
            // A carriage return returns the cursor to the start of the line, and
            // what follows overwrites what came before it — that is how a progress
            // bar redraws in place. What a reader would see is the LAST thing
            // written, so drop everything written so far on this line.
            //
            // Only mid-line. A trailing `\r` is a CRLF line ending with its `\n`
            // already consumed by the line reader, and dropping the line's whole
            // content for that would delete every line on Windows.
            '\r' => {
                if chars.peek().is_some() {
                    out.clear();
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Consume the rest of one escape sequence, having already taken the `ESC`.
///
/// Covers what a program writes to a pipe in practice:
///
/// * **CSI** (`ESC [ … final`) — colour, cursor movement, line erase. Parameter
///   and intermediate bytes run `0x20..=0x3f`; the first byte outside that range
///   ends the sequence.
/// * **OSC** (`ESC ] … BEL` or `… ESC \`) — window titles, and the hyperlinks
///   `cargo`-adjacent tools now emit around file paths.
/// * **Two-byte** escapes (`ESC (B`, `ESC =`, …) — charset and keypad selection.
///
/// An `ESC` at the very end of the chunk, or one whose sequence is cut off by the
/// line boundary, simply disappears: it is presentation either way, and a
/// half-sequence is exactly what should not reach a reader.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            // CSI: parameters/intermediates, then one final byte that ends it.
            while let Some(&c) = chars.peek() {
                chars.next();
                if !('\x20'..='\x3f').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            // OSC: terminated by BEL, or by ST (`ESC \`).
            while let Some(c) = chars.next() {
                match c {
                    '\x07' => break,
                    '\x1b' => {
                        // `ESC \` ends it; anything else starts a fresh sequence,
                        // so let the outer loop see it.
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        // `ESC (B`, `ESC )0`, … take one more byte; `ESC =`, `ESC >`, `ESC c` and
        // friends take none. Peeking for the pair keeps a following printable
        // character from being eaten.
        Some('(') | Some(')') | Some('*') | Some('+') | Some('%') | Some('#') => {
            chars.next();
        }
        _ => {}
    }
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
