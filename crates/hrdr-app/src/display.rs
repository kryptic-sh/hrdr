//! Terminal capability detection: which glyph set and colour depth the UI
//! should draw with, and the config-string helpers for parsing hrdr's
//! `glyph_mode` and `color` spellings.
//!
//! The capability types and their pure environment resolvers (`resolve` /
//! `resolve_with`) come from [`capr`]. `hrdr-app` re-exports them and provides
//! lenient config-string parsers ([`parse_glyph_mode`], [`parse_color_mode`])
//! that delegate to `capr`'s [`FromStr`](std::str::FromStr) implementations and
//! fall back to `Auto` on absent or unrecognized values so
//! [`UiConfig::validate`](crate::UiConfig::validate) can emit a startup warning
//! instead of failing to launch.

pub use capr::{
    ColorDepth,
    ColorMode,
    GlyphMode,
    Glyphs,
};

/// Parse a configured `glyph_mode` string via [`GlyphMode`]'s
/// [`FromStr`](std::str::FromStr); absent or unrecognized values fall back to
/// [`GlyphMode::Auto`], and [`UiConfig::validate`](crate::UiConfig::validate)
/// warns about typos.
pub fn parse_glyph_mode(s: Option<&str>) -> GlyphMode {
    s.and_then(|raw| raw.parse().ok())
        .unwrap_or(GlyphMode::Auto)
}

/// Parse a configured `color` string via [`ColorMode`]'s
/// [`FromStr`](std::str::FromStr); absent or unrecognized values fall back to
/// [`ColorMode::Auto`], and [`UiConfig::validate`](crate::UiConfig::validate)
/// warns about typos.
pub fn parse_color_mode(s: Option<&str>) -> ColorMode {
    s.and_then(|raw| raw.parse().ok())
        .unwrap_or(ColorMode::Auto)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsString;

    /// A pure `resolve_with` environment built from `(name, value)` pairs. A
    /// name absent from the list is unset.
    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |key| map.get(key).map(|value| OsString::from(*value))
    }

    #[test]
    fn explicit_glyph_modes_ignore_the_environment() {
        let hostile = [("TERM", "dumb"), ("LC_ALL", "C"), ("LANG", "POSIX")];
        assert_eq!(
            GlyphMode::Unicode.resolve_with(env(&hostile)),
            Glyphs::Unicode,
            "an explicit unicode must survive a dumb, C-locale terminal"
        );
        let utf8 = [("TERM", "xterm-256color"), ("LC_ALL", "en_US.UTF-8")];
        assert_eq!(
            GlyphMode::Ascii.resolve_with(env(&utf8)),
            Glyphs::Ascii,
            "an explicit ascii must survive a UTF-8 terminal"
        );
    }

    #[test]
    fn glyph_auto_reads_the_locale_codeset() {
        for locale in [
            "en_US.UTF-8",
            "en_US.utf8",
            "C.UTF-8",
            "de_DE.utf-8@euro",
            "UTF-8",
            "utf8",
        ] {
            assert_eq!(
                GlyphMode::Auto.resolve_with(env(&[("LANG", locale)])),
                Glyphs::Unicode,
                "{locale} is a UTF-8 locale"
            );
        }
        for locale in ["en_US.ISO-8859-1", "C", "POSIX", "en_US", "C.ASCII"] {
            assert_eq!(
                GlyphMode::Auto.resolve_with(env(&[("LANG", locale)])),
                Glyphs::Ascii,
                "{locale} has no UTF-8 codeset"
            );
        }
    }

    #[test]
    fn glyph_auto_prefers_lc_all_then_lc_ctype_then_lang() {
        // LC_ALL wins over a UTF-8 LANG.
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[
                ("LC_ALL", "C"),
                ("LC_CTYPE", "en_US.UTF-8"),
                ("LANG", "en_US.UTF-8"),
            ])),
            Glyphs::Ascii
        );
        // …and beats them the other way round too.
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[
                ("LC_ALL", "en_US.UTF-8"),
                ("LC_CTYPE", "C"),
                ("LANG", "C"),
            ])),
            Glyphs::Unicode
        );
        // Without LC_ALL, LC_CTYPE outranks LANG.
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[("LC_CTYPE", "C"), ("LANG", "en_US.UTF-8")])),
            Glyphs::Ascii
        );
    }

    #[test]
    fn glyph_auto_skips_empty_locale_values() {
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[
                ("LC_ALL", ""),
                ("LC_CTYPE", ""),
                ("LANG", "en_US.UTF-8"),
            ])),
            Glyphs::Unicode,
            "an empty LC_ALL must not shadow a set LANG"
        );
    }

    #[test]
    fn glyph_auto_checks_dumb_linux_and_numbered_vt_before_locale() {
        for term in ["dumb", "linux", "vt100", "vt220", "vt100-am"] {
            assert_eq!(
                GlyphMode::Auto.resolve_with(env(&[("TERM", term), ("LC_ALL", "en_US.UTF-8")])),
                Glyphs::Ascii,
                "TERM={term} is checked before the locale"
            );
        }
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[("TERM", "xterm-256color")])),
            Glyphs::Unicode
        );
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[])),
            Glyphs::Unicode,
            "nothing to say otherwise: the modern default"
        );
    }

    #[test]
    fn glyph_config_strings_parse_and_unknown_falls_back_to_auto() {
        for (s, mode) in [
            ("auto", GlyphMode::Auto),
            ("unicode", GlyphMode::Unicode),
            ("ascii", GlyphMode::Ascii),
        ] {
            assert_eq!(parse_glyph_mode(Some(s)), mode, "{s}");
        }
        assert_eq!(parse_glyph_mode(None), GlyphMode::Auto);
        assert_eq!(parse_glyph_mode(Some(" ASCII ")), GlyphMode::Ascii);
        assert_eq!(
            parse_glyph_mode(Some("ansii")),
            GlyphMode::Auto,
            "a typo falls back to detection; validate() warns"
        );
        assert!(Glyphs::Ascii.is_ascii());
        assert!(!Glyphs::Unicode.is_ascii());
    }

    #[test]
    fn explicit_color_modes_ignore_the_environment() {
        let hostile = [("NO_COLOR", "1"), ("TERM", "dumb")];
        assert_eq!(
            ColorMode::Always.resolve_with(env(&hostile)),
            ColorDepth::TrueColor,
            "an explicit always overrides NO_COLOR and a dumb terminal"
        );
        assert_eq!(
            ColorMode::Ansi256.resolve_with(env(&hostile)),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorMode::Ansi16.resolve_with(env(&hostile)),
            ColorDepth::Ansi16
        );
        assert_eq!(ColorMode::Never.resolve_with(env(&[])), ColorDepth::None);
    }

    #[test]
    fn color_auto_honours_no_color_dumb_and_numbered_vt() {
        let utf8_truecolor = [("COLORTERM", "truecolor"), ("TERM", "xterm-256color")];
        let mut pairs = utf8_truecolor.to_vec();
        pairs.push(("NO_COLOR", "1"));
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&pairs)),
            ColorDepth::None,
            "NO_COLOR beats a truecolour advertisement"
        );
        let mut pairs = utf8_truecolor.to_vec();
        pairs.push(("NO_COLOR", ""));
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&pairs)),
            ColorDepth::TrueColor,
            "an empty NO_COLOR means nothing (no-color.org)"
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "dumb")])),
            ColorDepth::None
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "dumb"), ("WT_SESSION", "abc")])),
            ColorDepth::None,
            "TERM=dumb is checked before truecolour hints"
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "vt100"), ("COLORTERM", "truecolor")])),
            ColorDepth::None,
            "numbered DEC VT is checked before truecolour hints"
        );
    }

    #[test]
    fn color_auto_detects_truecolor() {
        for pairs in [
            vec![("COLORTERM", "truecolor")],
            vec![("COLORTERM", "24BIT")],
            vec![("WT_SESSION", "some-guid")],
            vec![("TERM", "xterm-truecolor")],
            vec![("TERM", "xterm-24bit")],
            vec![("TERM", "xterm-direct")],
            vec![("TERM", "xterm-kitty")],
            vec![("TERM", "alacritty")],
            vec![("TERM", "wezterm")],
            vec![("TERM", "xterm-ghostty")],
            vec![("TERM", "foot")],
            vec![("TERM_PROGRAM", "iTerm.app")],
            vec![("TERM_PROGRAM", "WezTerm")],
            vec![("TERM_PROGRAM", "ghostty")],
            vec![("TERM_PROGRAM", "vscode")],
        ] {
            assert_eq!(
                ColorMode::Auto.resolve_with(env(&pairs)),
                ColorDepth::TrueColor,
                "{pairs:?} advertises truecolour"
            );
        }
    }

    #[test]
    fn color_auto_detects_256_and_16() {
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "xterm-256color")])),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "screen-256color")])),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[])),
            ColorDepth::Ansi256,
            "unset TERM (e.g. Windows consoles) defaults to 256 colours"
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "linux")])),
            ColorDepth::Ansi16
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "xterm")])),
            ColorDepth::Ansi16
        );
        // `COLORTERM` is a hint only in its two truecolour spellings; any other
        // value leaves the decision to `TERM`.
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("COLORTERM", "256"), ("TERM", "xterm-256color")])),
            ColorDepth::Ansi256,
            "COLORTERM=256 is not a truecolour advertisement"
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("COLORTERM", "yes"), ("TERM", "xterm")])),
            ColorDepth::Ansi16,
            "an unrecognized COLORTERM is no hint at all"
        );
        // A truecolour terminal that also names 256 is still truecolour: the
        // truecolour checks come first.
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "xterm-kitty-256color")])),
            ColorDepth::TrueColor
        );
    }

    #[test]
    fn color_config_strings_parse_and_unknown_falls_back_to_auto() {
        for (s, mode) in [
            ("auto", ColorMode::Auto),
            ("always", ColorMode::Always),
            ("256", ColorMode::Ansi256),
            ("16", ColorMode::Ansi16),
            ("never", ColorMode::Never),
        ] {
            assert_eq!(parse_color_mode(Some(s)), mode, "{s}");
        }
        assert_eq!(parse_color_mode(None), ColorMode::Auto);
        assert_eq!(parse_color_mode(Some(" ALWAYS ")), ColorMode::Always);
        assert_eq!(
            parse_color_mode(Some("truecolor")),
            ColorMode::Auto,
            "a typo falls back to detection; validate() warns"
        );
    }
}
