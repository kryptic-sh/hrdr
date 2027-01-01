//! The on-disk session layout.
//!
//! [`SessionStore`] owns the path shapes under one sessions root: per-cwd
//! session folders, session snapshots and transcripts, the round journal,
//! sub-agent transcript directories and the writer-start lock. The root is the
//! sessions directory itself — [`SessionStore::default_root`] for a local hrdr,
//! or a hub's per-node directory — so every writer of session files lays the
//! same tree out under the root it is given.

use std::path::{
    Path,
    PathBuf,
};

use crate::cwd_slug_with;

use super::journal_file;
use super::naming::sanitize_name;
use super::relative::{
    ChildTranscriptDir,
    SessionRelativePath,
};

/// A sessions root directory and the layout of the files under it.
#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
    /// Whether [`Self::cwd_dir`] slugs a cwd in Windows style (lowercased
    /// before hashing), rather than in this machine's style.
    windows: bool,
}

impl SessionStore {
    /// A store rooted at `root`, which is the sessions directory itself (not
    /// its parent): every path the store builds is under it. Its cwds are
    /// slugged in this machine's style.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            windows: cfg!(windows),
        }
    }

    /// Slug cwds in `windows` style rather than this machine's style, so a hub
    /// can lay out a node's tree — Windows or Unix — from any host.
    pub fn with_windows_slugs(mut self, windows: bool) -> Self {
        self.windows = windows;
        self
    }

    /// The default local sessions root: `$XDG_DATA_HOME/hrdr/sessions`, or
    /// `~/.local/share/hrdr/sessions`.
    pub fn default_root() -> PathBuf {
        // The fallback must be absolute: a relative path would scatter session
        // JSON into whatever directory the agent happens to run in.
        hjkl_xdg::data_dir("hrdr")
            .unwrap_or_else(|_| std::env::temp_dir().join("hrdr"))
            .join("sessions")
    }

    /// The store at [`Self::default_root`].
    pub fn at_default() -> Self {
        Self::new(Self::default_root())
    }

    /// The sessions root this store builds every path under.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/<cwd_slug(cwd)>` — the per-working-directory directory a
    /// session lives in, slugged in this store's platform style and capped at
    /// `CWD_SLUG_MAX_BYTES` so a long cwd still names a legal folder.
    pub fn cwd_dir(&self, cwd: &str) -> PathBuf {
        self.root.join(cwd_slug_with(cwd, self.windows))
    }

    /// `<cwd-slug>/<sanitize_name(id)>.json` — the session snapshot.
    pub fn session_json(&self, cwd: &str, id: &str) -> PathBuf {
        self.cwd_dir(cwd)
            .join(format!("{}.json", sanitize_name(id)))
    }

    /// `<cwd-slug>/<sanitize_name(id)>.jsonl` — the main agent's durable
    /// transcript, a sibling of its [`Self::session_json`] snapshot.
    pub fn session_jsonl(&self, cwd: &str, id: &str) -> PathBuf {
        self.cwd_dir(cwd)
            .join(format!("{}.jsonl", sanitize_name(id)))
    }

    /// `<cwd-slug>/<sanitize_name(id)>.rounds` — the round journal beside the
    /// snapshot.
    pub fn journal(&self, cwd: &str, id: &str) -> PathBuf {
        journal_file(&self.cwd_dir(cwd), id)
    }

    /// `<cwd-slug>/subagents/<sanitize_name(session_id)>/` — where a session's
    /// sub-agent transcripts live (one `.jsonl` per delegated `task`).
    pub fn subagent_dir(&self, cwd: &str, session_id: &str) -> PathBuf {
        self.cwd_dir(cwd)
            .join("subagents")
            .join(sanitize_name(session_id))
    }

    /// [`Self::subagent_dir`] paired with its session-relative form
    /// (`subagents/<sanitize_name(session_id)>`), as a run record stores it.
    pub fn child_transcript_dir(&self, cwd: &str, session_id: &str) -> ChildTranscriptDir {
        ChildTranscriptDir::resolve(
            &self.cwd_dir(cwd),
            SessionRelativePath::subagent_dir(session_id),
        )
    }

    /// `<cwd-slug>/.writer-start.lock` — the per-working-directory advisory
    /// lock file that serialises writer-startup conflict checks across
    /// processes, so two starts cannot both pass before the other's open lock
    /// is on disk.
    pub fn writer_start_lock(&self, cwd: &str) -> PathBuf {
        self.cwd_dir(cwd).join(".writer-start.lock")
    }
}

#[cfg(test)]
mod tests;
