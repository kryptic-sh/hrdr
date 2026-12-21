use std::path::Path;

use crate::Message;

/// Reduce an arbitrary name to a safe, length-capped, lowercase file stem.
pub fn sanitize_name(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let s = s.trim_matches('-').to_lowercase();
    if s.is_empty() {
        "session".to_string()
    } else {
        s
    }
}

/// Longest session name, in characters. Long enough to stay recognisable in the
/// `/resume` picker, short enough that the name column does not push the other
/// columns off a narrow terminal. The value lives in
/// [`hrdr_tools::DISPLAY_LABEL_MAX_CHARS`], which display labels (a shell
/// description included) share.
pub const SESSION_NAME_MAX_CHARS: usize = hrdr_tools::DISPLAY_LABEL_MAX_CHARS;

pub use hrdr_tools::sanitize_display_label;

/// How an unnamed session is auto-named (`session_naming` in config, default
/// [`SessionNaming::Cwd`]).
///
/// `Cwd` names a new session after its working directory's basename, so
/// concurrent sessions in a project read as the project. `Msg` names it from
/// the first user turn, falling back to the cwd basename when that turn is
/// unusable.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum SessionNaming {
    /// Name from the working directory's basename (the default).
    #[default]
    Cwd,
    /// Name from the first user turn, falling back to the cwd basename.
    Msg,
}

impl SessionNaming {
    /// Parse the config/env spelling: `"cwd"` or `"msg"`, trimmed and
    /// case-insensitive. Anything else is `None`.
    pub fn from_config(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cwd" => Some(Self::Cwd),
            "msg" => Some(Self::Msg),
            _ => None,
        }
    }
}

/// A short session name derived from the first real user turn (first line,
/// trimmed, capped at [`SESSION_NAME_MAX_CHARS`]), or `None` when there is no
/// usable text. This is what [`SessionNaming::Msg`] names a session from
/// (falling back to the cwd basename when it returns `None`). A user-role
/// message that is compaction's own summary, a nudge or a detached sub-agent
/// report is not the user speaking and does not name the session — after a
/// compaction the first user-role message is the summary, and naming a session
/// after it would be "This conversation was compacted…".
///
/// The caller supplies the default when this returns `None`
/// ([`default_session_name`] — the working directory's basename).
pub fn session_name_from(msgs: &[Message]) -> Option<String> {
    msgs.iter()
        .find(|m| crate::compaction::is_user_turn(m))
        .and_then(|m| m.content.as_deref())
        // The user turn's content carries an immutable model-facing timestamp
        // prefix; a session name is for humans, so strip it first.
        .map(crate::strip_user_timestamp)
        .map(|c| {
            c.lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(SESSION_NAME_MAX_CHARS)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
}

/// The default session name when no conversation-derived name exists: the
/// working directory's basename (`~/Projects/my-app` → `my-app`), capped at
/// [`SESSION_NAME_MAX_CHARS`], so an unnamed session is identifiable in the
/// `/resume` picker instead of reading "untitled". Falls back to `"untitled"`
/// only when the cwd has no basename (the filesystem root, or an empty path).
pub fn default_session_name(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(|n| n.chars().take(SESSION_NAME_MAX_CHARS).collect())
        .unwrap_or_else(|| "untitled".to_string())
}

#[cfg(test)]
mod tests;
