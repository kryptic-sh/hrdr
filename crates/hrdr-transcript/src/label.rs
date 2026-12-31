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
    let filtered: String = raw
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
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
        .collect();
    // Trim before capping, so leading whitespace cannot swallow the word.
    filtered
        .trim()
        .chars()
        .take(DISPLAY_LABEL_MAX_CHARS)
        .collect()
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
}
