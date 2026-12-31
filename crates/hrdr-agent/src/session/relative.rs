//! Session-relative paths: what a session file stores for a delegated run's
//! transcript directory and working directory.
//!
//! A session tree is portable — a hub reads the same files a node wrote, under
//! a root of its own — so a run's locations are stored relative to the owning
//! session, never as absolute paths of the machine that wrote them. The
//! serialized form is `/`-separated components on every platform, and parsing
//! validates it as strictly as writing does: a hub reads files written by
//! nodes, so nothing a reader resolves may leave the session it belongs to.

use std::fmt;
use std::path::{
    Component,
    Path,
    PathBuf,
};
use std::str::FromStr;

use serde::{
    Deserialize,
    Serialize,
};

use super::naming::sanitize_name;

/// Why a path cannot be stored or read as session-relative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSessionPath {
    reason: String,
}

impl InvalidSessionPath {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for InvalidSessionPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for InvalidSessionPath {}

/// A path relative to a session's directory (or to the session's working
/// directory), serialized as `/`-separated components.
///
/// The empty path names the base itself: `""` in JSON, which is how a run
/// scoped to the session's own tree is stored. Construction and deserialization
/// refuse anything that could name a place outside that base — an absolute
/// path, a root or drive prefix (at any position, since `PathBuf::push` lets a
/// drive-prefixed component replace the whole path), `..`, a component ending
/// in a space or dot (which Windows drops, turning `".. "` into `..`), or a
/// `\` inside a component (a separator on Windows, so one spelling means one
/// place on every platform).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionRelativePath {
    /// Normal components only, so resolving under any base stays inside it.
    components: Vec<String>,
}

impl SessionRelativePath {
    /// Validate `components` as one relative path. `.` components name the
    /// current directory and are dropped, so `"."` and `""` are the same value.
    pub fn new<I, S>(components: I) -> Result<Self, InvalidSessionPath>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = Vec::new();
        for component in components {
            let component = component.as_ref();
            if component.is_empty() {
                return Err(InvalidSessionPath::new(
                    "a session-relative path cannot have an empty component",
                ));
            }
            if component == "." {
                continue;
            }
            if component == ".." {
                return Err(InvalidSessionPath::new(
                    "`..` is not allowed in a session-relative path",
                ));
            }
            if component.contains('\\') {
                return Err(InvalidSessionPath::new(format!(
                    "'{component}' contains '\\', which is a path separator on Windows"
                )));
            }
            if component.contains('\0') {
                return Err(InvalidSessionPath::new(
                    "a session-relative path cannot contain a NUL",
                ));
            }
            if component.ends_with(' ') || component.ends_with('.') {
                // Windows strips trailing spaces and dots from a component when
                // opening it, so `".. "` or `".. ."` would resolve as `..` there.
                return Err(InvalidSessionPath::new(format!(
                    "'{component}' ends with a space or dot, which Windows drops"
                )));
            }
            if is_drive_prefix(component) {
                // `PathBuf::push` replaces the whole path with a component that
                // has a drive prefix, so this must be refused at every position.
                return Err(InvalidSessionPath::new(format!(
                    "'{component}' begins with a drive prefix"
                )));
            }
            out.push(component.to_string());
        }
        Ok(Self { components: out })
    }

    /// Parse the stored `/`-separated spelling.
    pub fn parse(raw: &str) -> Result<Self, InvalidSessionPath> {
        if raw.is_empty() {
            return Ok(Self::default());
        }
        Self::new(raw.split('/'))
    }

    /// `path` relative to `base`, which must contain it.
    pub fn relative_to(base: &Path, path: &Path) -> Result<Self, InvalidSessionPath> {
        let relative = path.strip_prefix(base).map_err(|_| {
            InvalidSessionPath::new(format!(
                "{} is not under {}",
                path.display(),
                base.display()
            ))
        })?;
        let mut components = Vec::new();
        for component in relative.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => {
                    let name = name.to_str().ok_or_else(|| {
                        InvalidSessionPath::new(format!("{} is not valid UTF-8", path.display()))
                    })?;
                    components.push(name.to_string());
                }
                _ => {
                    return Err(InvalidSessionPath::new(format!(
                        "{} is not a plain relative path",
                        relative.display()
                    )));
                }
            }
        }
        Self::new(components)
    }

    /// The path this names under `base` on this platform; the empty path is
    /// `base` itself.
    pub fn resolve(&self, base: &Path) -> PathBuf {
        let mut out = base.to_path_buf();
        for component in &self.components {
            out.push(component);
        }
        out
    }

    /// Whether this names `base` itself.
    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }

    /// A session's sub-agent directory: `subagents/<sanitize_name(id)>`,
    /// relative to the session's directory.
    pub fn subagent_dir(id: &str) -> Self {
        Self {
            components: vec!["subagents".to_string(), sanitize_name(id)],
        }
    }
}

/// Whether `component` starts with an ASCII drive letter and a colon (`C:` or
/// `C:foo`), which Windows reads as a prefix rather than a folder name.
fn is_drive_prefix(component: &str) -> bool {
    let bytes = component.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

impl fmt::Display for SessionRelativePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.components.join("/"))
    }
}

impl From<SessionRelativePath> for String {
    fn from(path: SessionRelativePath) -> Self {
        path.to_string()
    }
}

impl FromStr for SessionRelativePath {
    type Err = InvalidSessionPath;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<&str> for SessionRelativePath {
    type Error = InvalidSessionPath;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for SessionRelativePath {
    type Error = InvalidSessionPath;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

/// A sub-agent transcript directory: where it is on this machine, beside the
/// session-relative form a [`PersistedSubagentRun`](crate::PersistedSubagentRun)
/// stores for it.
///
/// The pair is constructed together so the durable identity and the directory
/// files are actually written in cannot drift apart.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChildTranscriptDir {
    dir: PathBuf,
    relative: SessionRelativePath,
}

impl ChildTranscriptDir {
    /// `dir` on this machine, with its form relative to the owning session's
    /// directory (`session_dir`).
    pub fn new(session_dir: &Path, dir: PathBuf) -> Result<Self, InvalidSessionPath> {
        let relative = SessionRelativePath::relative_to(session_dir, &dir)?;
        // Keep the halves from disagreeing: the machine directory is the
        // resolved relative form, so a `.` the stored form drops is dropped here
        // too.
        let dir = relative.resolve(session_dir);
        Ok(Self { dir, relative })
    }

    /// The directory `relative` names under `session_dir` on this machine.
    pub fn resolve(session_dir: &Path, relative: SessionRelativePath) -> Self {
        let dir = relative.resolve(session_dir);
        Self { dir, relative }
    }

    /// The directory transcript files are written in on this machine.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The durable identity a [`PersistedSubagentRun`](crate::PersistedSubagentRun)
    /// stores.
    pub fn relative(&self) -> &SessionRelativePath {
        &self.relative
    }
}

#[cfg(test)]
mod tests;
