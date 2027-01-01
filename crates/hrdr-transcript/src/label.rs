//! Display-label sanitizing, shared by every label a person reads.

/// Longest display label — a session name or a shell description — in
/// characters. Long enough to stay recognisable in a picker or a transcript
/// row, short enough not to push other content off a narrow terminal.
pub const DISPLAY_LABEL_MAX_CHARS: usize = 60;

/// Sanitize a display label — a session name or a shell description — to a
/// single line stripped of control characters and invisible/bidi formatting
/// marks, trimmed, and capped at [`DISPLAY_LABEL_MAX_CHARS`]. Shared by sender
/// and receiver so local and peer/remote renames enforce identical rules, and
/// by the transcript's shell description label, the peer header label and the
/// shell tool's check for a usable description.
pub fn sanitize_display_label(raw: &str) -> String {
    // Trim before capping, so leading whitespace cannot swallow the word.
    clean_line(raw.lines().next().unwrap_or_default())
        .chars()
        .take(DISPLAY_LABEL_MAX_CHARS)
        .collect()
}

/// The first line of `raw` that carries visible content — control characters
/// and invisible/bidi formatting marks stripped and trimmed, blank lines
/// skipped, and no length cap: a one-line summary cuts it to its own width.
/// `None` when every line is blank.
///
/// The same sanitizing [`sanitize_display_label`] applies to a name, so a
/// model- or peer-written message shown as a summary line can never paint a
/// control character.
pub fn first_content_line(raw: &str) -> Option<String> {
    raw.lines().map(clean_line).find(|line| !line.is_empty())
}

/// Upper-case the first character of `text`, leaving the rest as written. A
/// summary segment leads its own sentence (`ran 1 command` → `Ran 1 command`)
/// while the same words stay lowercase inside a phrase (`spinner running a
/// command`).
pub fn capitalize_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// One line of text stripped of control characters and invisible/bidi
/// formatting marks, then trimmed — the filter both label helpers share.
fn clean_line(line: &str) -> String {
    line.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{00ad}'
                        | '\u{061c}'
                        | '\u{180e}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2060}'..='\u{206f}'
                        | '\u{1bca0}'..='\u{1bca3}'
                        | '\u{1d173}'..='\u{1d17a}'
                        | '\u{fff9}'..='\u{fffb}'
                        | '\u{e0000}'..='\u{e007f}'
                        | '\u{feff}'
                )
        })
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A label keeps its first line, loses control and invisible formatting
    /// marks, trims, and caps at [`DISPLAY_LABEL_MAX_CHARS`].
    #[test]
    fn a_display_label_is_one_sanitized_capped_line() {
        assert_eq!(sanitize_display_label("  release  "), "release");
        assert_eq!(sanitize_display_label("one\ntwo"), "one");
        assert_eq!(sanitize_display_label("bad\u{1b}name"), "badname");
        assert_eq!(sanitize_display_label("a\u{202e}b"), "ab");
        assert_eq!(sanitize_display_label("  x  "), "x");

        let long = "é".repeat(DISPLAY_LABEL_MAX_CHARS + 20);
        let capped = sanitize_display_label(&long);
        assert_eq!(capped.chars().count(), DISPLAY_LABEL_MAX_CHARS);
        assert!(capped.chars().all(|c| c == 'é'), "{capped}");
    }

    /// The first content line is the first line with something left after
    /// sanitizing: blank lines are skipped, control and invisible marks are
    /// stripped, and the line is not capped — a summary cuts it to its own
    /// width.
    #[test]
    fn the_first_content_line_skips_blanks_and_keeps_its_full_length() {
        assert_eq!(
            first_content_line("first line\nsecond line").as_deref(),
            Some("first line")
        );
        assert_eq!(
            first_content_line("\n  \n\t\n  real text  \nrest").as_deref(),
            Some("real text")
        );
        assert_eq!(
            first_content_line("bad\u{1b}line\u{202e}").as_deref(),
            Some("badline")
        );
        assert_eq!(first_content_line(""), None);
        assert_eq!(first_content_line("   \n\t\n"), None);
        let long = "x".repeat(DISPLAY_LABEL_MAX_CHARS + 20);
        assert_eq!(first_content_line(&long), Some(long));
    }

    /// Only the first character is upper-cased; the rest of the text is left as
    /// written, and an empty string stays empty.
    #[test]
    fn capitalizing_a_segment_leaves_the_rest_as_written() {
        assert_eq!(capitalize_first("ran 1 command"), "Ran 1 command");
        assert_eq!(capitalize_first("read src/lib.rs"), "Read src/lib.rs");
        assert_eq!(capitalize_first("Thought for 2s"), "Thought for 2s");
        assert_eq!(capitalize_first(""), "");
    }
}
