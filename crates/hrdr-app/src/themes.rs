//! Bundled themes + the `/theme` picker's choice list, shared by hrdr's
//! frontends. Ten palettes ship baked into the binary: five popular ones
//! (Tokyo Night — the default — plus Catppuccin Mocha, Dracula, Gruvbox Dark,
//! and Nord), and five modelled on the big AI harnesses (Claude Code, Codex
//! CLI, opencode, Antigravity/Gemini CLI, and Grok). User themes are picked up
//! from `~/.config/hrdr/themes/*.toml`. A theme "spec" — what `/theme <spec>`
//! accepts and what the config `theme` key stores — is either a built-in name
//! or a file path.

use std::path::PathBuf;

/// The baked-in themes, as `(name, theme TOML)`. The first entry is the
/// default theme (Tokyo Night).
pub const BUILTIN_THEMES: &[(&str, &str)] = &[
    ("tokyonight", include_str!("../themes/tokyonight.toml")),
    (
        "catppuccin-mocha",
        include_str!("../themes/catppuccin-mocha.toml"),
    ),
    ("dracula", include_str!("../themes/dracula.toml")),
    ("gruvbox-dark", include_str!("../themes/gruvbox-dark.toml")),
    ("nord", include_str!("../themes/nord.toml")),
    ("claude", include_str!("../themes/claude.toml")),
    ("codex", include_str!("../themes/codex.toml")),
    ("opencode", include_str!("../themes/opencode.toml")),
    ("agy", include_str!("../themes/agy.toml")),
    ("grok", include_str!("../themes/grok.toml")),
];

/// The TOML source of a baked-in theme by name (trimmed, case-insensitive).
pub fn builtin_theme_toml(name: &str) -> Option<&'static str> {
    let n = name.trim().to_ascii_lowercase();
    BUILTIN_THEMES
        .iter()
        .find(|(name, _)| *name == n)
        .map(|(_, toml)| *toml)
}

/// Where user theme files live: `$XDG_CONFIG_HOME/hrdr/themes` (default
/// `~/.config/hrdr/themes`). Each `*.toml` inside is offered by the picker
/// under its file stem.
pub fn user_themes_dir() -> Option<PathBuf> {
    Some(hjkl_xdg::config_dir("hrdr").ok()?.join("themes"))
}

/// One pickable theme: the display name, the spec to apply/persist (built-in
/// name or file path), and a short source label for the picker's second column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeChoice {
    /// Display name (built-in name, or the file stem for user themes).
    pub name: String,
    /// What `/theme <spec>` applies and the config `theme` key stores.
    pub spec: String,
    /// Where it comes from: `built-in` or the theme file's directory.
    pub source: String,
}

/// Every theme the user can pick: the baked-in themes (default first), then any
/// `*.toml` under [`user_themes_dir`], sorted by name. A user theme whose stem
/// collides with a built-in name still appears — its path spec keeps the two
/// distinct.
pub fn theme_choices(unix_style_paths: bool) -> Vec<ThemeChoice> {
    let mut out: Vec<ThemeChoice> = BUILTIN_THEMES
        .iter()
        .map(|(name, _)| ThemeChoice {
            name: (*name).to_string(),
            spec: (*name).to_string(),
            source: "built-in".to_string(),
        })
        .collect();
    let mut user: Vec<ThemeChoice> = user_themes_dir()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "toml") {
                return None;
            }
            Some(ThemeChoice {
                name: path.file_stem()?.to_string_lossy().into_owned(),
                spec: path.display().to_string(),
                source: hrdr_agent::display_dir_with_style(path.parent()?, unix_style_paths),
            })
        })
        .collect();
    user.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(user);
    out
}

/// The lowercase haystack [`filter_themes`] matches against: the space-joined
/// `"name source"`, precomputed once per picker open.
pub fn theme_choice_haystack(c: &ThemeChoice) -> String {
    format!("{} {}", c.name, c.source).to_lowercase()
}

/// Case-insensitive fuzzy filter over precomputed theme haystacks (built by
/// [`theme_choice_haystack`]): the query's characters must appear in order
/// within the haystack. Returns matching indices in input order; an empty query
/// matches everything.
pub fn filter_themes(haystacks: &[String], query: &str) -> Vec<usize> {
    hrdr_agent::fuzzy_filter(haystacks, query)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every bundled theme must parse — `load_hjkl_theme` swallows a parse
    /// error and silently falls back to the default palette, so a typo in a
    /// bundled TOML would ship the wrong colors with no warning.
    ///
    /// Regression (from the Tokyo Night file): `[palette]` values must be
    /// literal hex — only `[ui]` resolves `$refs`.
    #[test]
    fn every_bundled_theme_parses() {
        for (name, toml) in BUILTIN_THEMES {
            hjkl_theme::Theme::from_toml_str(toml)
                .unwrap_or_else(|e| panic!("bundled theme {name} must parse: {e}"));
        }
    }

    /// Each bundled theme resolves the roles hrdr actually renders with —
    /// nothing silently falls through to a frontend fallback color.
    #[test]
    fn every_bundled_theme_covers_the_chat_roles() {
        for (name, toml) in BUILTIN_THEMES {
            let t = hjkl_theme::Theme::from_toml_str(toml).unwrap();
            let p = crate::ChatPalette::from_hjkl(&t);
            for (role, v) in [
                ("background", p.background),
                ("user", p.user),
                ("user_bg", p.user_bg),
                ("assistant", p.assistant),
                ("faint", p.faint),
                ("warn", p.warn),
                ("command_bg", p.command_bg),
                ("stats_bg", p.stats_bg),
                ("activity_bg", p.activity_bg),
                ("peer_sent_bg", p.peer_sent_bg),
                ("peer_received_bg", p.peer_received_bg),
                ("prompt_border", p.prompt_border),
                ("peer_sent_border", p.peer_sent_border),
                ("peer_received_border", p.peer_received_border),
                ("success", p.success),
                ("error", p.error),
                ("accent", p.accent),
                ("accent2", p.accent2),
            ] {
                assert!(v.is_some(), "{name}: role {role} unresolved");
            }
            // The block backgrounds must be tellable apart (the transcript
            // relies on it), and the two accents must differ.
            assert_ne!(p.user_bg, p.command_bg, "{name}: user vs command bg");
            assert_ne!(
                p.activity_bg, p.background,
                "{name}: the expanded section shares the page"
            );
            assert_ne!(
                p.activity_bg, p.command_bg,
                "{name}: the expanded section shares the command block"
            );
            assert_ne!(
                p.activity_bg, p.user_bg,
                "{name}: the expanded section shares the prompt/tool block"
            );
            assert_ne!(
                p.activity_bg, p.stats_bg,
                "{name}: the expanded section shares the stats block"
            );
            assert_ne!(
                p.peer_sent_bg, p.peer_received_bg,
                "{name}: sent vs received peer bg"
            );
            assert_ne!(
                p.peer_sent_border, p.peer_received_border,
                "{name}: sent vs received peer border"
            );
            assert_ne!(
                p.peer_received_border, p.prompt_border,
                "{name}: received peer border shares the prompt border"
            );
            assert_ne!(p.accent, p.accent2, "{name}: accent2 fell back to accent");
        }
    }

    /// The five harness palettes are registered under the names `/theme`,
    /// `follow_model_theme` and `[model_themes]` spell, and each is a real
    /// picker row that parses.
    #[test]
    fn the_harness_palettes_are_registered_in_the_picker_list() {
        const HARNESS: &[&str] = &["claude", "codex", "opencode", "agy", "grok"];
        let names: Vec<&str> = BUILTIN_THEMES.iter().map(|(n, _)| *n).collect();
        for name in HARNESS {
            assert!(
                names.contains(name),
                "{name} is missing from the picker list"
            );
            let toml = builtin_theme_toml(name).unwrap_or_else(|| panic!("{name} unregistered"));
            let t = hjkl_theme::Theme::from_toml_str(toml)
                .unwrap_or_else(|e| panic!("{name} must parse: {e}"));
            assert!(
                t.palette.contains_key("bg"),
                "{name} names a page background"
            );
        }
    }

    #[test]
    fn builtin_lookup_is_case_insensitive_and_choices_start_with_the_default() {
        assert!(builtin_theme_toml("TokyoNight").is_some());
        assert!(builtin_theme_toml(" nord ").is_some());
        assert!(builtin_theme_toml("no-such-theme").is_none());
        let choices = theme_choices(true);
        assert_eq!(choices[0].name, "tokyonight", "default first");
        assert!(choices.len() >= BUILTIN_THEMES.len());
    }

    #[test]
    fn theme_path_labels_follow_style_without_changing_spec() {
        hrdr_test_support::with_test_env(|_| {
            let dir = user_themes_dir().unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("custom.toml");
            std::fs::write(&path, BUILTIN_THEMES[0].1).unwrap();
            for style in [true, false] {
                let choices = theme_choices(style);
                let custom = choices.iter().find(|c| c.name == "custom").unwrap();
                assert_eq!(custom.spec, path.to_string_lossy());
                assert_eq!(
                    custom.source,
                    hrdr_agent::display_dir_with_style(&dir, style)
                );
                assert_eq!(choices[0].source, "built-in");
            }
        });
    }

    #[test]
    fn filter_themes_matches_name_and_source() {
        let choices: Vec<ThemeChoice> = theme_choices(true)
            .into_iter()
            .filter(|c| c.source == "built-in")
            .collect();
        let hay = choices
            .iter()
            .map(theme_choice_haystack)
            .collect::<Vec<_>>();
        let hits = |q: &str| filter_themes(&hay, q);
        assert_eq!(hits("").len(), choices.len());
        let nord = hits("nord");
        assert_eq!(nord.len(), 1);
        assert_eq!(choices[nord[0]].name, "nord");
        // Source column matches too.
        assert_eq!(hits("built-in").len(), choices.len());
        assert!(hits("zzz").is_empty());
    }
}
