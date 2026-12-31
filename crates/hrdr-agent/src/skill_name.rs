//! The skill-name grammar: `^[a-z0-9]+(-[a-z0-9]+)*$`, at most
//! [`MAX_SKILL_NAME_LEN`] characters.
//!
//! One definition for every place that must agree on it: the runtime validator
//! ([`crate::skills::parse_skill_file`]), the built-in bundle path check
//! ([`crate::builtin_skills`]), and `build.rs`, which includes this file to
//! refuse a `templates/skills/` directory whose name discovery could never load.

/// Longest skill name, in characters — codex's `MAX_NAME_LEN`, and what the
/// format's documented "1–64 characters" rule means.
pub(crate) const MAX_SKILL_NAME_LEN: usize = 64;

/// Whether `name` fits the skill-name grammar. Hand-checked because this crate
/// has no regex dependency and the pattern reads directly: lowercase
/// alphanumeric segments joined by single hyphens, so no leading or trailing
/// `-`, no `--`, and no separator or dot (a name is one path component by
/// construction).
pub(crate) fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_SKILL_NAME_LEN
        && name.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}
