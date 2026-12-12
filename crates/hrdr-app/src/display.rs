//! Terminal capability detection: which glyph set and colour depth the UI
//! should draw with, and the config spellings for forcing either.
//!
//! Both resolutions are pure functions over an injected environment, so the
//! detection rules are testable without touching the process environment and
//! without a terminal query. ratatui has none, and crossterm's
//! `available_color_count()` is not one: it reads `COLORTERM` then `TERM` and
//! never `NO_COLOR` or `WT_SESSION`, so it cannot answer what this module has
//! to.
//!
//! The colour rules restate hudr's resolver (`hudr::theme::resolve_color_mode`)
//! rather than call it: `hrdr-app` does not depend on hudr, the answer has to
//! distinguish [`ColorDepth::Ansi16`] — a depth hudr's own `ColorMode` has no
//! spelling for (it offers `auto`, `always`, `256` and `never`) — and two
//! detection rules differ on purpose. hudr's truecolour `TERM` list has no
//! `-direct` (this one does), and `WT_SESSION` is read through the UTF-8-only
//! helper here where hudr reads the raw `OsString`. The embedded status bar
//! keeps using hudr's resolver; this one decides the frame.
//!
//! # Glyph rules (`auto`, first match)
//!
//! 1. `TERM=dumb` → ASCII.
//! 2. The first non-empty of `LC_ALL`, `LC_CTYPE`, `LANG` names a codeset after
//!    `.` and before `@`, case-insensitively `utf8` / `utf-8` → Unicode; any
//!    other codeset, or no codeset at all (`C`, `POSIX`, `en_US`) → ASCII.
//! 3. None of the three is set → `TERM=linux` → ASCII, otherwise Unicode.
//!
//! # Colour rules (`auto`, first match)
//!
//! 1. `NO_COLOR` set and non-empty → [`ColorDepth::None`].
//! 2. `TERM=dumb` → None.
//! 3. Truecolour is advertised (`COLORTERM=truecolor`/`24bit`, a non-empty
//!    `WT_SESSION`, or a `TERM` naming truecolour, `-direct` or a known
//!    truecolour terminal) → [`ColorDepth::TrueColor`].
//! 4. `TERM` contains `256color` → [`ColorDepth::Ansi256`].
//! 5. Otherwise → [`ColorDepth::Ansi16`].
//!
//! An explicit mode wins over all of it, including `NO_COLOR`: a user who asked
//! for colour gets colour.

use std::ffi::OsString;

/// Configured glyph policy: `auto` (detect), or a forced glyph set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlyphMode {
    /// Detect from the locale, falling back to `TERM`.
    #[default]
    Auto,
    /// Strict ASCII.
    Ascii,
    /// The usual Unicode box drawing, spinners and marks.
    Unicode,
}

impl GlyphMode {
    /// Resolve from a config string; anything unrecognized (incl. `None`) is
    /// `Auto` — the default, and [`UiConfig::validate`] warns about the typo.
    ///
    /// [`UiConfig::validate`]: crate::UiConfig::validate
    pub fn from_config(s: Option<&str>) -> Self {
        match s.map(|x| x.trim().to_ascii_lowercase()).as_deref() {
            Some("unicode") => Self::Unicode,
            Some("ascii") => Self::Ascii,
            _ => Self::Auto,
        }
    }

    /// The glyph set to draw with, read from the live process environment.
    pub fn resolve(self) -> Glyphs {
        self.resolve_with(|key| std::env::var_os(key))
    }

    /// [`Self::resolve`]'s decision, apart from where its inputs come from.
    pub fn resolve_with(self, env: impl Fn(&str) -> Option<OsString>) -> Glyphs {
        match self {
            Self::Unicode => Glyphs::Unicode,
            Self::Ascii => Glyphs::Ascii,
            Self::Auto => {
                let term = env_nonempty(&env, "TERM");
                if term
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("dumb"))
                {
                    return Glyphs::Ascii;
                }
                // The locale precedence POSIX defines: the first one that is
                // set (non-empty) decides, and the ones after it are not read.
                let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
                    .iter()
                    .find_map(|key| env_nonempty(&env, key));
                match locale {
                    Some(locale) => {
                        if codeset_is_utf8(&locale) {
                            Glyphs::Unicode
                        } else {
                            Glyphs::Ascii
                        }
                    }
                    // No locale at all: the console case. `TERM=linux` is the
                    // VT, which may or may not have a UTF-8 font loaded; without
                    // a locale to say, assume the ASCII one.
                    None => {
                        if term
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case("linux"))
                        {
                            Glyphs::Ascii
                        } else {
                            Glyphs::Unicode
                        }
                    }
                }
            }
        }
    }
}

/// A resolved glyph set — `GlyphMode::Auto` already decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyphs {
    /// Unicode box drawing, spinners and marks.
    Unicode,
    /// Strict ASCII replacements for every rune the TUI's frame draws. The
    /// trust prompt paints its own screen and keeps its Unicode runes.
    Ascii,
}

impl Glyphs {
    /// Whether the UI must draw the ASCII set.
    pub fn is_ascii(self) -> bool {
        matches!(self, Self::Ascii)
    }
}

/// Configured colour policy: `auto` (detect), or a forced depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMode {
    /// Detect from `NO_COLOR`, `COLORTERM`, `WT_SESSION` and `TERM`.
    #[default]
    Auto,
    /// Truecolour, whatever the environment says.
    Always,
    /// The xterm 256-colour palette.
    Ansi256,
    /// The base 16 ANSI colours.
    Ansi16,
    /// No colour at all; modifiers (bold, reverse, underline) remain.
    Never,
}

impl ColorMode {
    /// Resolve from a config string; anything unrecognized (incl. `None`) is
    /// `Auto` — the default, and [`UiConfig::validate`] warns about the typo.
    ///
    /// [`UiConfig::validate`]: crate::UiConfig::validate
    pub fn from_config(s: Option<&str>) -> Self {
        match s.map(|x| x.trim().to_ascii_lowercase()).as_deref() {
            Some("always") => Self::Always,
            Some("256") => Self::Ansi256,
            Some("16") => Self::Ansi16,
            Some("never") => Self::Never,
            _ => Self::Auto,
        }
    }

    /// The colour depth to draw with, read from the live process environment.
    pub fn resolve(self) -> ColorDepth {
        self.resolve_with(|key| std::env::var_os(key))
    }

    /// [`Self::resolve`]'s decision, apart from where its inputs come from.
    pub fn resolve_with(self, env: impl Fn(&str) -> Option<OsString>) -> ColorDepth {
        match self {
            Self::Always => ColorDepth::TrueColor,
            Self::Ansi256 => ColorDepth::Ansi256,
            Self::Ansi16 => ColorDepth::Ansi16,
            Self::Never => ColorDepth::None,
            Self::Auto => {
                // no-color.org: a variable set to any non-empty value disables
                // colour. Checked on the raw OsString, so a non-UTF-8 value
                // still counts as set.
                if env("NO_COLOR").is_some_and(|value| !value.is_empty()) {
                    return ColorDepth::None;
                }
                let term = env_nonempty(&env, "TERM").unwrap_or_default();
                if term.eq_ignore_ascii_case("dumb") {
                    return ColorDepth::None;
                }
                let colorterm = env_nonempty(&env, "COLORTERM").unwrap_or_default();
                let term_lower = term.to_ascii_lowercase();
                if colorterm.eq_ignore_ascii_case("truecolor")
                    || colorterm.eq_ignore_ascii_case("24bit")
                    || env_nonempty(&env, "WT_SESSION").is_some()
                    || term_lower.contains("truecolor")
                    || term_lower.contains("24bit")
                    || term_lower.contains("-direct")
                    || term_lower.contains("kitty")
                    || term_lower.contains("alacritty")
                    || term_lower.contains("wezterm")
                    || term_lower.contains("ghostty")
                {
                    ColorDepth::TrueColor
                } else if term_lower.contains("256color") {
                    ColorDepth::Ansi256
                } else {
                    ColorDepth::Ansi16
                }
            }
        }
    }
}

/// The colour depth the terminal can take — `ColorMode::Auto` already decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    /// 24-bit RGB.
    TrueColor,
    /// The xterm 256-colour palette.
    Ansi256,
    /// The base 16 ANSI colours.
    Ansi16,
    /// Terminal defaults only; modifiers are still rendered.
    None,
}

/// A non-empty, UTF-8 environment value, or `None`. A variable set to the empty
/// string is treated as unset, as `locale` semantics require.
fn env_nonempty(env: &dyn Fn(&str) -> Option<OsString>, key: &str) -> Option<String> {
    env(key)
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
}

/// Whether a POSIX locale string names a UTF-8 codeset: the part after `.` and
/// before any `@modifier`, case-insensitively `utf8` / `utf-8`. A locale with
/// no codeset (`C`, `POSIX`, `en_US`) is not UTF-8.
fn codeset_is_utf8(locale: &str) -> bool {
    let Some((_, rest)) = locale.split_once('.') else {
        return false;
    };
    let codeset = rest.split('@').next().unwrap_or(rest);
    codeset.eq_ignore_ascii_case("utf8") || codeset.eq_ignore_ascii_case("utf-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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
        for locale in ["en_US.UTF-8", "en_US.utf8", "C.UTF-8", "de_DE.utf-8@euro"] {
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
            GlyphMode::Auto.resolve_with(env(&[("LC_CTYPE", "C"), ("LANG", "en_US.UTF-8"),])),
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
    fn glyph_auto_falls_back_to_term_when_no_locale_is_set() {
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[("TERM", "linux")])),
            Glyphs::Ascii,
            "the console without a locale gets ASCII"
        );
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[("TERM", "xterm-256color")])),
            Glyphs::Unicode
        );
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[])),
            Glyphs::Unicode,
            "nothing to say otherwise: the modern default"
        );
        // A UTF-8 locale on TERM=linux is a working console font.
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[("TERM", "linux"), ("LANG", "en_US.UTF-8"),])),
            Glyphs::Unicode
        );
    }

    #[test]
    fn dumb_term_is_ascii_whatever_the_locale() {
        assert_eq!(
            GlyphMode::Auto.resolve_with(env(&[("TERM", "dumb"), ("LC_ALL", "en_US.UTF-8"),])),
            Glyphs::Ascii,
            "TERM=dumb is checked before the locale"
        );
    }

    #[test]
    fn glyph_config_strings_parse_and_unknown_falls_back_to_auto() {
        for (s, mode) in [
            ("auto", GlyphMode::Auto),
            ("unicode", GlyphMode::Unicode),
            ("ascii", GlyphMode::Ascii),
        ] {
            assert_eq!(GlyphMode::from_config(Some(s)), mode, "{s}");
        }
        assert_eq!(GlyphMode::from_config(None), GlyphMode::Auto);
        assert_eq!(GlyphMode::from_config(Some(" ASCII ")), GlyphMode::Ascii);
        assert_eq!(
            GlyphMode::from_config(Some("ansii")),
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
    fn color_auto_honours_no_color_and_dumb() {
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
            ColorMode::Auto.resolve_with(env(&[("TERM", "dumb"), ("WT_SESSION", "abc"),])),
            ColorDepth::None,
            "TERM=dumb is checked before truecolour hints"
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
        ] {
            assert_eq!(
                ColorMode::Auto.resolve_with(env(&pairs)),
                ColorDepth::TrueColor,
                "{pairs:?} advertises truecolour"
            );
        }
    }

    #[test]
    fn color_auto_detects_256_and_defaults_to_16() {
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "xterm-256color")])),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "screen-256color")])),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[("TERM", "xterm")])),
            ColorDepth::Ansi16
        );
        assert_eq!(
            ColorMode::Auto.resolve_with(env(&[])),
            ColorDepth::Ansi16,
            "no TERM at all is the conservative base-16 assumption"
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
            assert_eq!(ColorMode::from_config(Some(s)), mode, "{s}");
        }
        assert_eq!(ColorMode::from_config(None), ColorMode::Auto);
        assert_eq!(ColorMode::from_config(Some(" ALWAYS ")), ColorMode::Always);
        assert_eq!(
            ColorMode::from_config(Some("truecolor")),
            ColorMode::Auto,
            "a typo falls back to detection; validate() warns"
        );
    }
}
