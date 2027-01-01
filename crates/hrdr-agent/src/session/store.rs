//! The on-disk session layout.
//!
//! [`SessionStore`] owns the path shapes under one sessions root: per-cwd
//! session folders, session snapshots and transcripts, the round journal,
//! sub-agent transcript directories and the writer-start lock. The root is the
//! sessions directory itself — [`SessionStore::default_root`] for a local hrdr,
//! or a hub's per-node directory ([`SessionStore::for_node`]) — so every writer
//! of session files lays the same tree out under the root it is given.

use std::fmt;
use std::path::{
    Path,
    PathBuf,
};

use crate::paths::{
    claim_normalized_dir,
    project_dir_path_with,
    project_dir_with,
};

use super::journal_file;
use super::naming::sanitize_name;
use super::relative::{
    ChildTranscriptDir,
    SessionRelativePath,
};

/// The directory a hub keeps its per-node partitions in, under its state
/// directory.
const HUB_NODES_DIR: &str = "nodes";

/// The hub-only state directory, under the hub's state directory: hub
/// bookkeeping (epochs, cursors, child records, retention numbers) lives here,
/// apart from every node's sessions.
const HUB_ONLY_DIR: &str = "hub";

/// One node's sessions root inside its partition — the same name a local
/// data dir uses.
const SESSIONS_DIR: &str = "sessions";

/// Why a value cannot name a node's partition under a hub's state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidNodeFingerprint {
    reason: String,
}

impl InvalidNodeFingerprint {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for InvalidNodeFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for InvalidNodeFingerprint {}

/// The directory name of one node's partition: the node's Noise static-key
/// fingerprint (`sha256:<64 hex>`) folded into one portable path component.
///
/// A colon is not a legal character in a file name on Windows, so the
/// fingerprint's separator becomes `-` (`sha256-<hex>`): one spelling per node
/// on every host, derived from the key itself rather than from anything the
/// node reports. The value is canonicalised and validated by the hub's own
/// parser ([`crate::hub::parse_node_allow_entry`]), so what names a partition
/// is exactly what the hub pins; anything else is refused rather than folded
/// into a directory that could collide with another node's.
pub fn node_partition(node_fingerprint: &str) -> Result<String, InvalidNodeFingerprint> {
    let canonical = crate::hub::parse_node_allow_entry(node_fingerprint)
        .map_err(InvalidNodeFingerprint::new)?;
    // The canonical fingerprint `parse_node_allow_entry` returns always begins
    // `sha256:`, so this replaces its separator and nothing else.
    Ok(canonical.replacen(':', "-", 1))
}

/// `<state-dir>/nodes/<node-partition>/sessions` — one node's sessions root
/// inside a hub's state directory, the directory tree a local hrdr lays out
/// under its own data dir.
pub fn node_sessions_root(
    state_dir: &Path,
    node_fingerprint: &str,
) -> Result<PathBuf, InvalidNodeFingerprint> {
    Ok(state_dir
        .join(HUB_NODES_DIR)
        .join(node_partition(node_fingerprint)?)
        .join(SESSIONS_DIR))
}

/// `<state-dir>/hub` — the hub-only state directory, beside the per-node
/// partitions and never inside one of them.
pub fn hub_state_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(HUB_ONLY_DIR)
}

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

    /// The store for one node's durable session tree under a hub's state
    /// directory: [`node_sessions_root`], laid out exactly like a local hrdr's
    /// sessions directory, so a session file written by one side is read and
    /// restored by the other. The node's cwds are slugged in this machine's
    /// style unless the caller says which platform the node is with
    /// [`Self::with_windows_slugs`].
    pub fn for_node(
        state_dir: &Path,
        node_fingerprint: &str,
    ) -> Result<Self, InvalidNodeFingerprint> {
        Ok(Self::new(node_sessions_root(state_dir, node_fingerprint)?))
    }

    /// The sessions root this store builds every path under.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/<resolved cwd folder>` — the per-working-directory directory a
    /// session lives in, slugged in this store's platform style. Resolution
    /// carries the `cwd` marker check (a colliding cwd gets the hash-suffixed
    /// name), the `CWD_SLUG_MAX_BYTES` cap, and adoption of an old-scheme
    /// folder for the cwd; the folder itself is not created here.
    pub fn cwd_dir(&self, cwd: &str) -> PathBuf {
        project_dir_with(&self.root, cwd, self.windows).path
    }

    /// [`Self::cwd_dir`] for a pure lookup (is a session file in its cwd's
    /// folder?): no adoption, no claim, no creation.
    pub fn cwd_dir_lookup(&self, cwd: &str) -> PathBuf {
        project_dir_path_with(&self.root, cwd, self.windows)
    }

    /// [`Self::cwd_dir`] and create the folder, writing its `cwd` marker when
    /// it has none; returns the folder.
    pub fn ensure_cwd_dir(&self, cwd: &str) -> std::io::Result<PathBuf> {
        let dir = self.cwd_dir(cwd);
        self.claim_dir(&dir, cwd)?;
        Ok(dir)
    }

    /// Create `dir` (the folder [`Self::cwd_dir`] resolved for `cwd`) and write
    /// its `cwd` marker when it has none.
    pub fn claim_dir(&self, dir: &Path, cwd: &str) -> std::io::Result<()> {
        claim_normalized_dir(dir, &crate::paths::normalize_cwd(cwd, self.windows))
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
