//! Watched-file change tracking: per-turn baseline snapshots, debounced event
//! coalescing, unified diff computation, native-edit deduplication, and
//! bounded caps.
//!
//! Models that modify files outside `edit`/`write`/`replace` (for example via
//! `shell`, `python`, `sed`, or redirection) leave those edits invisible unless
//! watched filesystem events drive transcript notices and diffs. This module
//! holds the UI-agnostic state machine so both the TUI and any other frontend
//! can share it.

use std::collections::{
    BTreeMap,
    HashMap,
    HashSet,
};
use std::path::{
    Component,
    Path,
    PathBuf,
};
use std::sync::Arc;
use std::time::{
    Duration,
    Instant,
    SystemTime,
};

use crate::{
    PaneId,
    WALK_SKIP_DIRS,
};

/// Maximum bytes of a single file snapshotted and diffed by the watcher.
/// Files larger than this emit a notice-only entry with no diff.
pub const WATCH_DIFF_FILE_MAX_BYTES: usize = 256 * 1024;

/// Maximum total unified-diff bytes emitted across a single turn. Once reached,
/// subsequent changes in the same turn still emit a notice line but omit the
/// diff body.
pub const WATCH_DIFF_TURN_MAX_BYTES: usize = 512 * 1024;

/// Maximum number of pre-existing workspace files snapshotted at turn start.
pub const WATCH_BASELINE_MAX_FILES: usize = 2_000;

/// Maximum total bytes read into turn-start baseline snapshots.
pub const WATCH_BASELINE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Maximum directory depth walked when building the turn-start baseline.
const WATCH_BASELINE_MAX_DEPTH: usize = 12;

/// Debounce window for coalescing rapid bursts of filesystem writes (e.g.
/// formatters rewriting a file multiple times).
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// Path argument aliases accepted by `edit` and `write` tools.
const NATIVE_PATH_ARG_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filepath",
    "file",
    "filename",
    "file_name",
    "path_to_file",
];

/// Configurable caps and debounce timing for [`FileWatchTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileWatchLimits {
    pub diff_file_max_bytes: usize,
    pub diff_turn_max_bytes: usize,
    pub baseline_max_files: usize,
    pub baseline_max_bytes: usize,
    pub debounce: Duration,
}

impl Default for FileWatchLimits {
    fn default() -> Self {
        Self {
            diff_file_max_bytes: WATCH_DIFF_FILE_MAX_BYTES,
            diff_turn_max_bytes: WATCH_DIFF_TURN_MAX_BYTES,
            baseline_max_files: WATCH_BASELINE_MAX_FILES,
            baseline_max_bytes: WATCH_BASELINE_MAX_BYTES,
            debounce: WATCH_DEBOUNCE,
        }
    }
}

/// One emitted watched-file change ready to be rendered in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedFileChange {
    /// The pane whose agent made the change: the agent whose tool call it is
    /// attributed to, or the session's own when no call is (an edit from the
    /// user's editor). Its transcript is where the change is shown.
    pub pane: PaneId,
    /// Concise notice line, e.g. `[shell] changed src/lib.rs (+12 −3)`.
    pub notice: String,
    /// Unified diff against the prior baseline, or `None` for notice-only
    /// changes (binary, oversized, per-turn cap exceeded, or missing baseline).
    pub diff: Option<String>,
}

/// Why a file was snapshotted without text content (notice-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpaqueReason {
    Binary,
    Oversized,
}

impl OpaqueReason {
    fn label(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Oversized => "oversized",
        }
    }
}

/// Baseline state recorded for one watched file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileSnapshot {
    /// UTF-8 text file within `diff_file_max_bytes` and without NUL bytes.
    Text {
        content: String,
        len: u64,
        modified: Option<SystemTime>,
    },
    /// Binary or oversized file; tracked by size and mtime so unchanged/deduped
    /// files do not re-fire while later mutations still emit a notice.
    Opaque {
        reason: OpaqueReason,
        len: u64,
        modified: Option<SystemTime>,
    },
}

impl FileSnapshot {
    /// True if this cached snapshot matches an on-disk stat (when mtime is
    /// available), so consecutive turns can reuse it without re-reading the file.
    fn matches_stat(&self, len: u64, modified: Option<SystemTime>) -> bool {
        let Some(m) = modified else {
            return false;
        };
        match self {
            Self::Text {
                len: old_len,
                modified: Some(old_m),
                ..
            }
            | Self::Opaque {
                len: old_len,
                modified: Some(old_m),
                ..
            } => *old_len == len && *old_m == m,
            _ => false,
        }
    }

    fn text_byte_len(&self) -> usize {
        match self {
            Self::Text { content, .. } => content.len(),
            Self::Opaque { .. } => 0,
        }
    }
}

/// True if any path component of a relative path belongs to [`WALK_SKIP_DIRS`],
/// or if its final component is one of hrdr's own temp names — the
/// write-then-rename files `unique_sibling_path` mints (`.config.toml.hrdr-tmp-123-0`).
/// Those are hrdr's own writes, not the user's: reporting one as a change
/// would show an atomic save as a `deleted` row for a file that never was the
/// target.
pub fn is_watch_skipped_rel(rel: &Path) -> bool {
    if hrdr_agent::is_hrdr_temp_name(rel) {
        return true;
    }
    rel.components().any(|comp| {
        matches!(
            comp,
            Component::Normal(name)
                if WALK_SKIP_DIRS.contains(&name.to_string_lossy().as_ref())
        )
    })
}

/// True if `path` should be ignored by the recursive file watcher rooted at
/// `root`: outside `root`, containing any [`WALK_SKIP_DIRS`] directory
/// component (`target`, `.git`, `node_modules`, etc.), or one of hrdr's own
/// temp names (`is_hrdr_temp_name`), which [`is_watch_skipped_rel`] drops too.
pub fn is_watch_skipped_path(path: &Path, root: &Path) -> bool {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    rel_under_root(path, root, &canonical_root).is_none_or(|rel| is_watch_skipped_rel(&rel))
}

/// Filter a batch of raw `notify` paths against `root` / `canonical_root`,
/// dropping anything outside the root, under [`WALK_SKIP_DIRS`] or named as one
/// of hrdr's own temp files (`is_hrdr_temp_name`), and deduplicating paths
/// within the batch.
pub fn filter_watch_paths(paths: &[PathBuf], root: &Path, canonical_root: &Path) -> Vec<PathBuf> {
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        let Some(rel) = rel_under_root(path, root, canonical_root) else {
            continue;
        };
        if rel.as_os_str().is_empty() || is_watch_skipped_rel(&rel) {
            continue;
        }
        if seen.insert(rel) {
            kept.push(path.clone());
        }
    }
    kept
}

/// Normalize `path` to a clean relative path under `root` (or `canonical_root`),
/// rejecting paths that escape the root.
fn rel_under_root(path: &Path, root: &Path, canonical_root: &Path) -> Option<PathBuf> {
    let raw_rel = if path.is_relative() {
        path.to_path_buf()
    } else if let Ok(r) = path.strip_prefix(root) {
        r.to_path_buf()
    } else if let Ok(r) = path.strip_prefix(canonical_root) {
        r.to_path_buf()
    } else {
        let canon = hrdr_tools::canonicalize_nearest(path);
        canon.strip_prefix(canonical_root).ok()?.to_path_buf()
    };

    let mut clean = PathBuf::new();
    for comp in raw_rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(c) => clean.push(c),
            Component::ParentDir => {
                if !clean.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(clean)
}

/// Snapshot a regular file on disk, rejecting leaf symlinks, special files,
/// and paths whose canonical location escapes `canonical_root`. Bounds memory
/// with `Read::take(file_max_bytes + 1)` so a concurrently growing file cannot
/// allocate unbounded bytes.
fn snapshot_file(
    path: &Path,
    canonical_root: &Path,
    file_max_bytes: usize,
) -> Option<FileSnapshot> {
    use std::io::Read;

    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let canon = std::fs::canonicalize(path).ok()?;
    if !canon.starts_with(canonical_root) {
        return None;
    }
    let len = meta.len();
    let modified = meta.modified().ok();
    if len > file_max_bytes as u64 {
        return Some(FileSnapshot::Opaque {
            reason: OpaqueReason::Oversized,
            len,
            modified,
        });
    }
    let file = std::fs::File::open(&canon).ok()?;
    let mut bytes = Vec::new();
    file.take(file_max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > file_max_bytes {
        return Some(FileSnapshot::Opaque {
            reason: OpaqueReason::Oversized,
            len: bytes.len() as u64,
            modified,
        });
    }
    if bytes.contains(&0) {
        return Some(FileSnapshot::Opaque {
            reason: OpaqueReason::Binary,
            len: bytes.len() as u64,
            modified,
        });
    }
    match String::from_utf8(bytes) {
        Ok(content) => Some(FileSnapshot::Text {
            len: content.len() as u64,
            content,
            modified,
        }),
        Err(e) => Some(FileSnapshot::Opaque {
            reason: OpaqueReason::Binary,
            len: e.as_bytes().len() as u64,
            modified,
        }),
    }
}

/// Snapshot `path` for the turn-start baseline, reusing `previous` when its
/// `(len, modified)` still matches `symlink_metadata` (and canonical
/// containment holds) to avoid re-reading unchanged files on consecutive turns.
fn snapshot_or_reuse(
    path: &Path,
    canonical_root: &Path,
    file_max_bytes: usize,
    previous: Option<&FileSnapshot>,
) -> Option<FileSnapshot> {
    if let Some(prev) = previous {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let canon = std::fs::canonicalize(path).ok()?;
        if !canon.starts_with(canonical_root) {
            return None;
        }
        if prev.matches_stat(meta.len(), meta.modified().ok()) {
            return Some(prev.clone());
        }
    }
    snapshot_file(path, canonical_root, file_max_bytes)
}

/// Count added and removed lines in a unified diff generated by
/// [`hrdr_tools::unified_diff`].
fn count_diff_lines(diff: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    // Skip the two-line `--- a/...` / `+++ b/...` header emitted by
    // `unified_diff`; every following line is a hunk header (`@@`), context
    // (` `), addition (`+`), deletion (`-`), or no-newline marker (`\`).
    for line in diff.lines().skip(2) {
        if line.starts_with("@@ ") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

fn is_native_edit_tool(name: &str) -> bool {
    matches!(name, "edit" | "write" | "replace")
}

/// Extract the target file path from `edit`/`write` JSON tool arguments.
fn extract_native_tool_path(args: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(args).ok()?;
    let obj = val.as_object()?;
    for key in NATIVE_PATH_ARG_KEYS {
        if let Some(p) = obj.get(*key).and_then(serde_json::Value::as_str)
            && !p.is_empty()
        {
            return Some(p.to_string());
        }
    }
    None
}

/// Extract file paths from `+++ b/<path>` unified diff headers in a tool result
/// (used for `replace` across multiple files and as a fallback for `edit`/`write`).
fn extract_diff_result_paths(result: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in result.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let trimmed = rest.trim_end_matches('\r');
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

/// One agent's tool call, as the tracker saw it start.
#[derive(Debug, Clone)]
struct ToolCall {
    /// The pane of the agent that made it. Call ids are only unique within one
    /// agent, so a call is identified by both.
    pane: PaneId,
    id: String,
    name: String,
    /// Order the tracker saw the call in: breaks a tie between calls stamped
    /// with the same start instant.
    seq: u64,
    started_at: Instant,
}

/// Tracks watched filesystem changes during an active agent turn and turns them
/// into bounded, debounced, deduped transcript notices and unified diffs.
pub struct FileWatchTracker {
    root: PathBuf,
    canonical_root: PathBuf,
    unix_style_paths: bool,
    sandbox: Arc<hrdr_tools::SandboxPolicy>,
    limits: FileWatchLimits,
    turn_active: bool,
    /// The session agent's turn has ended while a sub-agent's multi-file
    /// `replace` was still running: the turn stays open, holding its pending
    /// changes, until the `replace` ends and they can be told apart from it.
    closing: bool,
    /// True if the turn-start baseline walk hit `baseline_max_files` or
    /// `baseline_max_bytes`, so a path absent from `baselines` might have
    /// pre-existed rather than been newly created.
    baseline_truncated: bool,
    /// Baseline snapshot per workspace-relative path.
    baselines: HashMap<PathBuf, FileSnapshot>,
    /// Dirty relative paths awaiting debounce expiry, mapped to the most recent
    /// event timestamp (so bursts reset the debounce timer).
    pending: BTreeMap<PathBuf, Instant>,
    /// Tool calls currently in flight, any agent's, in start order.
    in_flight_tools: Vec<ToolCall>,
    /// Calls other than native edits that ended lately, with when they ended:
    /// a write they made can reach the watcher after their end does.
    ended_tools: Vec<(ToolCall, Instant)>,
    /// The next [`ToolCall::seq`].
    next_tool_seq: u64,
    /// In-flight native edit tools (`edit`/`write`/`replace`): `(pane, id,
    /// Some(rel))` for single-file tools, `(pane, id, None)` for multi-file
    /// `replace`.
    in_flight_native_edits: Vec<(PaneId, String, Option<PathBuf>)>,
    /// Total unified-diff bytes emitted so far in the current turn.
    turn_diff_bytes: usize,
}

impl FileWatchTracker {
    pub fn new(
        root: PathBuf,
        unix_style_paths: bool,
        sandbox: Arc<hrdr_tools::SandboxPolicy>,
    ) -> Self {
        Self::with_limits(root, unix_style_paths, FileWatchLimits::default(), sandbox)
    }

    pub fn with_limits(
        root: PathBuf,
        unix_style_paths: bool,
        limits: FileWatchLimits,
        sandbox: Arc<hrdr_tools::SandboxPolicy>,
    ) -> Self {
        let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        Self {
            root,
            canonical_root,
            unix_style_paths,
            sandbox,
            limits,
            turn_active: false,
            closing: false,
            baseline_truncated: false,
            baselines: HashMap::new(),
            pending: BTreeMap::new(),
            in_flight_tools: Vec::new(),
            ended_tools: Vec::new(),
            next_tool_seq: 0,
            in_flight_native_edits: Vec::new(),
            turn_diff_bytes: 0,
        }
    }

    /// Update the watched workspace root (e.g. after `/cwd`) and reset any
    /// previous turn's snapshots.
    pub fn set_root(&mut self, root: PathBuf) {
        self.canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        self.root = root;
        self.baselines.clear();
        self.pending.clear();
        self.in_flight_tools.clear();
        self.ended_tools.clear();
        self.in_flight_native_edits.clear();
        // Nothing held under the old root is left to flush, so a closing turn
        // is over.
        if self.closing {
            self.closing = false;
            self.turn_active = false;
        }
        self.turn_diff_bytes = 0;
        self.baseline_truncated = false;
    }

    pub fn set_unix_style_paths(&mut self, unix_style_paths: bool) {
        self.unix_style_paths = unix_style_paths;
    }

    /// Replace the policy every walk through this tracker is held to.
    pub fn set_sandbox_policy(&mut self, sandbox: Arc<hrdr_tools::SandboxPolicy>) {
        self.sandbox = sandbox;
    }

    pub fn is_turn_active(&self) -> bool {
        self.turn_active
    }

    /// Start tracking a new turn: snapshot existing workspace files (up to
    /// [`FileWatchLimits::baseline_max_files`] and
    /// [`FileWatchLimits::baseline_max_bytes`]) so subsequent external edits
    /// have a baseline to diff against. Reuses unchanged snapshots from the
    /// previous turn when `(len, modified)` still matches.
    ///
    /// The turn is the session agent's: its own calls cannot outlive it, so any
    /// still recorded are dropped, while a sub-agent's calls run across its
    /// parent's turns and are kept. Changes a closing turn still holds carry
    /// over, diffed against the baselines they were seen against.
    pub fn begin_turn(&mut self) {
        let carried = if self.closing {
            std::mem::take(&mut self.pending)
        } else {
            BTreeMap::new()
        };
        self.turn_active = true;
        self.closing = false;
        self.turn_diff_bytes = 0;
        self.baseline_truncated = false;
        let previous = std::mem::take(&mut self.baselines);
        self.pending.clear();
        self.forget_calls(|pane| !pane.is_main());
        self.snapshot_workspace_baseline(&previous);
        for rel in carried.keys() {
            match previous.get(rel) {
                Some(old) => self.baselines.insert(rel.clone(), old.clone()),
                None => self.baselines.remove(rel),
            };
        }
        self.pending = carried;
    }

    /// End the active turn, flushing any remaining pending watched changes
    /// attributed to the turn — or to a sub-agent call still running.
    ///
    /// While a sub-agent's multi-file `replace` runs, which pending change is
    /// its own cannot be told yet, so the turn is left closing instead: its
    /// changes are flushed by the call that ends the `replace` (see
    /// [`Self::on_tool_end`]).
    pub fn end_turn(&mut self) -> Vec<WatchedFileChange> {
        if !self.turn_active {
            return Vec::new();
        }
        self.forget_calls(|pane| !pane.is_main());
        self.closing = true;
        self.finish_closing_turn()
    }

    /// Close a closing turn once no multi-file `replace` holds its pending
    /// changes back, flushing them.
    fn finish_closing_turn(&mut self) -> Vec<WatchedFileChange> {
        if !self.closing || self.has_broad_native_edit_in_flight() {
            return Vec::new();
        }
        let changes = self.flush_all();
        self.closing = false;
        self.turn_active = false;
        self.pending.clear();
        changes
    }

    /// Record a tool call by the agent shown in `pane` starting at
    /// `started_at` — when the agent did it, which can be well before this is
    /// called for a sub-agent whose events are read in batches.
    ///
    /// Recorded even between turns: a sub-agent runs on while its parent is
    /// idle, and a call that started then may still be writing once the
    /// parent's next turn is watching.
    pub fn on_tool_start(
        &mut self,
        pane: PaneId,
        id: &str,
        name: &str,
        args: &str,
        started_at: Instant,
    ) {
        self.in_flight_tools.push(ToolCall {
            pane,
            id: id.to_string(),
            name: name.to_string(),
            seq: self.next_tool_seq,
            started_at,
        });
        self.next_tool_seq += 1;
        if is_native_edit_tool(name) {
            let rel = if name == "replace" {
                None
            } else {
                extract_native_tool_path(args).and_then(|p| self.normalize_rel_path(Path::new(&p)))
            };
            self.in_flight_native_edits
                .push((pane, id.to_string(), rel));
        }
    }

    /// Drop every in-flight call whose pane `keep` refuses — the calls of an
    /// agent that stopped without ending them, which would otherwise suppress
    /// or claim changes forever. Returns what a closing turn flushes once
    /// nothing holds it open any more.
    pub fn forget_tool_calls_unless(
        &mut self,
        keep: impl Fn(PaneId) -> bool,
    ) -> Vec<WatchedFileChange> {
        self.forget_calls(keep);
        self.finish_closing_turn()
    }

    fn forget_calls(&mut self, keep: impl Fn(PaneId) -> bool) {
        self.in_flight_tools.retain(|call| keep(call.pane));
        self.in_flight_native_edits
            .retain(|(pane, _, _)| keep(*pane));
    }

    /// Record a tool call by the agent shown in `pane` finishing at `ended_at`.
    ///
    /// For successful `edit`/`write`/`replace` calls, refreshes the baseline on
    /// disk for every modified file and drops their pending watcher events so
    /// native tool blocks are never duplicated — while subsequent external
    /// edits to the same files in the same turn are still diffed against the
    /// new post-tool baseline.
    ///
    /// For other tools (e.g. `shell`), flushes any pending non-suppressed
    /// changes immediately, each put down to whichever call could have made it
    /// (see `attribution_for`) — the ending call only for changes seen after
    /// it started — and keeps the call for the debounce window after it ends:
    /// a write it made whose event arrives only after its end is still put
    /// down to it.
    ///
    /// Ending the last multi-file `replace` also finishes a closing turn.
    pub fn on_tool_end(
        &mut self,
        pane: PaneId,
        id: &str,
        name: &str,
        result: &str,
        ok: bool,
        ended_at: Instant,
    ) -> Vec<WatchedFileChange> {
        if is_native_edit_tool(name) {
            let recorded_rel = self
                .in_flight_native_edits
                .iter()
                .position(|(p, tid, _)| *p == pane && tid == id)
                .and_then(|idx| self.in_flight_native_edits.remove(idx).2);
            self.remove_in_flight_tool(pane, id);

            if ok && self.turn_active {
                let mut touched: Vec<PathBuf> = Vec::new();
                if let Some(rel) = recorded_rel {
                    touched.push(rel);
                }
                for raw in extract_diff_result_paths(result) {
                    // `unified_diff` strips any leading `/` from absolute paths
                    // (`+++ b/home/u/p/f.rs`), so try re-prefixing `/` first
                    // (which only matches if that absolute path lies under
                    // `self.root`/`self.canonical_root`), then fall back to a
                    // workspace-relative path.
                    if let Some(rel) = self
                        .normalize_rel_path(&PathBuf::from(format!("/{raw}")))
                        .or_else(|| self.normalize_rel_path(Path::new(&raw)))
                        && !touched.contains(&rel)
                    {
                        touched.push(rel);
                    }
                }
                for rel in touched {
                    self.refresh_baseline(&rel);
                    self.pending.remove(&rel);
                }
            }
            return self.finish_closing_turn();
        }

        if let Some(call) = self.remove_in_flight_tool(pane, id) {
            let now = Instant::now();
            // An ended call can only claim a change seen within the window
            // after it ended; one no pending or future change can be seen in
            // time for is dropped.
            let oldest_seen = self.pending.values().min().copied().unwrap_or(now).min(now);
            let window = self.limits.debounce;
            self.ended_tools
                .retain(|(_, ended)| *ended + window >= oldest_seen);
            self.ended_tools.push((call, ended_at));
        }
        // Each pending change goes to whichever call `attribution_for` picks —
        // the ending one only for what it could have written.
        self.flush_all()
    }

    /// Queue raw watched paths observed at `now`. Ignored when no turn is
    /// active or the turn is closing, or when a path is outside the root or
    /// under [`WALK_SKIP_DIRS`].
    pub fn record_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>, now: Instant) {
        // A closing turn only holds what it saw before the session agent's
        // turn ended; anything later happened between turns.
        if !self.turn_active || self.closing {
            return;
        }
        for path in paths {
            let Some(rel) = self.normalize_rel_path(&path) else {
                continue;
            };
            self.pending.insert(rel, now);
        }
    }

    /// Earliest instant at which at least one pending path's debounce window
    /// expires (so the event loop knows when to wake).
    pub fn next_flush_deadline(&self) -> Option<Instant> {
        if !self.turn_active || self.pending.is_empty() || self.has_broad_native_edit_in_flight() {
            return None;
        }
        self.pending
            .iter()
            .filter(|(rel, _)| !self.is_path_suppressed(rel))
            .map(|(_, seen_at)| *seen_at + self.limits.debounce)
            .min()
    }

    /// Flush every pending path whose debounce window has elapsed by `now`.
    pub fn flush_due(&mut self, now: Instant) -> Vec<WatchedFileChange> {
        if !self.turn_active || self.pending.is_empty() || self.has_broad_native_edit_in_flight() {
            return Vec::new();
        }
        let due: Vec<PathBuf> = self
            .pending
            .iter()
            .filter(|(rel, seen_at)| {
                !self.is_path_suppressed(rel)
                    && now.saturating_duration_since(**seen_at) >= self.limits.debounce
            })
            .map(|(rel, _)| rel.clone())
            .collect();
        self.evaluate_paths(due)
    }

    /// Flush all non-suppressed pending paths immediately.
    pub fn flush_all(&mut self) -> Vec<WatchedFileChange> {
        if !self.turn_active || self.pending.is_empty() || self.has_broad_native_edit_in_flight() {
            return Vec::new();
        }
        let ready: Vec<PathBuf> = self
            .pending
            .keys()
            .filter(|rel| !self.is_path_suppressed(rel))
            .cloned()
            .collect();
        self.evaluate_paths(ready)
    }

    fn remove_in_flight_tool(&mut self, pane: PaneId, id: &str) -> Option<ToolCall> {
        let idx = self
            .in_flight_tools
            .iter()
            .position(|call| call.pane == pane && call.id == id)?;
        Some(self.in_flight_tools.remove(idx))
    }

    fn has_broad_native_edit_in_flight(&self) -> bool {
        self.in_flight_native_edits
            .iter()
            .any(|(_, _, rel)| rel.is_none())
    }

    fn is_path_suppressed(&self, rel: &Path) -> bool {
        self.in_flight_native_edits
            .iter()
            .any(|(_, _, target)| match target {
                None => true,
                Some(p) => p == rel,
            })
    }

    /// Who a change last seen at `seen_at`, with no call of its own to answer
    /// for, is put down to. Only a call that had started by then can have made
    /// it: of those, the one that started last among calls that write without
    /// saying what (not a native edit) and were either still running or had
    /// ended no more than the debounce window before the change was seen; else
    /// the newest such call in flight; else the session agent's turn. Which
    /// call wrote is not observable, so with several candidates the latest
    /// start is a guess.
    fn attribution_for(&self, seen_at: Instant) -> (String, PaneId) {
        let window = self.limits.debounce;
        let started = |call: &&ToolCall| call.started_at <= seen_at;
        let ended = self
            .ended_tools
            .iter()
            .filter(|(_, ended_at)| seen_at <= *ended_at + window)
            .map(|(call, _)| call);
        self.in_flight_tools
            .iter()
            .filter(|call| !is_native_edit_tool(&call.name))
            .chain(ended)
            .filter(started)
            .max_by_key(|call| (call.started_at, call.seq))
            .or_else(|| self.in_flight_tools.iter().rev().find(started))
            .map_or(("turn".to_string(), PaneId::MAIN), |call| {
                (call.name.clone(), call.pane)
            })
    }

    fn normalize_rel_path(&self, path: &Path) -> Option<PathBuf> {
        let rel = rel_under_root(path, &self.root, &self.canonical_root)?;
        if rel.as_os_str().is_empty() || is_watch_skipped_rel(&rel) {
            return None;
        }
        Some(rel)
    }

    fn refresh_baseline(&mut self, rel: &Path) {
        let abs = self.root.join(rel);
        match snapshot_file(&abs, &self.canonical_root, self.limits.diff_file_max_bytes) {
            Some(snap) => {
                self.baselines.insert(rel.to_path_buf(), snap);
            }
            None => {
                self.baselines.remove(rel);
            }
        }
    }

    fn evaluate_paths(&mut self, paths: Vec<PathBuf>) -> Vec<WatchedFileChange> {
        if paths.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for rel in paths {
            let seen_at = self.pending.remove(&rel).unwrap_or_else(Instant::now);
            let (source, pane) = self.attribution_for(seen_at);
            if let Some(change) = self.evaluate_one(&rel, &source, pane) {
                out.push(change);
            }
        }
        out
    }

    fn evaluate_one(
        &mut self,
        rel: &Path,
        source: &str,
        pane: PaneId,
    ) -> Option<WatchedFileChange> {
        let abs = self.root.join(rel);
        let display = hrdr_tools::display_path(rel, self.unix_style_paths);
        let current = snapshot_file(&abs, &self.canonical_root, self.limits.diff_file_max_bytes);
        let previous = self.baselines.get(rel).cloned();

        match (previous, current) {
            // File did not exist before and does not exist now (or is a directory / symlink).
            (None, None) => None,

            // File existed before and is now gone.
            (Some(old_snap), None) => {
                // Only emit `deleted` if the path actually disappeared (not if
                // it turned into a directory or symlink).
                if std::fs::symlink_metadata(&abs).is_ok() {
                    return None;
                }
                self.baselines.remove(rel);
                let diff = match old_snap {
                    FileSnapshot::Text {
                        content: old_text, ..
                    } => self.try_take_diff(&display, &old_text, ""),
                    FileSnapshot::Opaque { .. } => None,
                };
                Some(WatchedFileChange {
                    pane,
                    notice: format!("[{source}] deleted {display}"),
                    diff,
                })
            }

            // File was not in the baseline and now exists.
            (None, Some(new_snap)) => {
                if self.baseline_truncated {
                    // Baseline was capped at turn start, so we cannot tell
                    // whether this file pre-existed. Capture it on first sight
                    // so subsequent edits get full diffs, and emit notice-only.
                    let suffix = match &new_snap {
                        FileSnapshot::Text { .. } => String::new(),
                        FileSnapshot::Opaque { reason, .. } => format!(" ({})", reason.label()),
                    };
                    self.baselines.insert(rel.to_path_buf(), new_snap);
                    return Some(WatchedFileChange {
                        pane,
                        notice: format!("[{source}] changed {display}{suffix}"),
                        diff: None,
                    });
                }

                match new_snap {
                    FileSnapshot::Text {
                        content: new_text,
                        len,
                        modified,
                    } => {
                        let line_count = new_text.lines().count();
                        let unit = if line_count == 1 { "line" } else { "lines" };
                        let diff = self.try_take_diff(&display, "", &new_text);
                        self.baselines.insert(
                            rel.to_path_buf(),
                            FileSnapshot::Text {
                                content: new_text,
                                len,
                                modified,
                            },
                        );
                        Some(WatchedFileChange {
                            pane,
                            notice: format!("[{source}] created {display} ({line_count} {unit})"),
                            diff,
                        })
                    }
                    FileSnapshot::Opaque {
                        reason,
                        len,
                        modified,
                    } => {
                        self.baselines.insert(
                            rel.to_path_buf(),
                            FileSnapshot::Opaque {
                                reason,
                                len,
                                modified,
                            },
                        );
                        Some(WatchedFileChange {
                            pane,
                            notice: format!("[{source}] created {display} ({})", reason.label()),
                            diff: None,
                        })
                    }
                }
            }

            // Both baseline and current are text: diff them.
            (
                Some(FileSnapshot::Text {
                    content: old_text, ..
                }),
                Some(FileSnapshot::Text {
                    content: new_text,
                    len,
                    modified,
                }),
            ) => {
                if old_text == new_text {
                    return None;
                }
                let diff = hrdr_tools::unified_diff(&display, &old_text, &new_text);
                let (added, removed) = count_diff_lines(&diff);
                let emitted_diff = self.accept_diff(diff);
                self.baselines.insert(
                    rel.to_path_buf(),
                    FileSnapshot::Text {
                        content: new_text,
                        len,
                        modified,
                    },
                );
                Some(WatchedFileChange {
                    pane,
                    notice: format!("[{source}] changed {display} (+{added} −{removed})"),
                    diff: emitted_diff,
                })
            }

            // Both opaque: emit notice-only if size or mtime actually changed.
            (
                Some(FileSnapshot::Opaque {
                    len: old_len,
                    modified: old_mod,
                    ..
                }),
                Some(FileSnapshot::Opaque {
                    reason,
                    len,
                    modified,
                }),
            ) => {
                if old_len == len && old_mod == modified {
                    return None;
                }
                self.baselines.insert(
                    rel.to_path_buf(),
                    FileSnapshot::Opaque {
                        reason,
                        len,
                        modified,
                    },
                );
                Some(WatchedFileChange {
                    pane,
                    notice: format!("[{source}] changed {display} ({})", reason.label()),
                    diff: None,
                })
            }

            // Text -> Opaque (grew past file cap or became binary).
            (
                Some(FileSnapshot::Text { .. }),
                Some(FileSnapshot::Opaque {
                    reason,
                    len,
                    modified,
                }),
            ) => {
                self.baselines.insert(
                    rel.to_path_buf(),
                    FileSnapshot::Opaque {
                        reason,
                        len,
                        modified,
                    },
                );
                Some(WatchedFileChange {
                    pane,
                    notice: format!("[{source}] changed {display} ({})", reason.label()),
                    diff: None,
                })
            }

            // Opaque -> Text (shrank below file cap or replaced with text).
            (
                Some(FileSnapshot::Opaque { .. }),
                Some(FileSnapshot::Text {
                    content: new_text,
                    len,
                    modified,
                }),
            ) => {
                self.baselines.insert(
                    rel.to_path_buf(),
                    FileSnapshot::Text {
                        content: new_text,
                        len,
                        modified,
                    },
                );
                Some(WatchedFileChange {
                    pane,
                    notice: format!("[{source}] changed {display}"),
                    diff: None,
                })
            }
        }
    }

    fn try_take_diff(&mut self, display: &str, old: &str, new: &str) -> Option<String> {
        let diff = hrdr_tools::unified_diff(display, old, new);
        self.accept_diff(diff)
    }

    fn accept_diff(&mut self, diff: String) -> Option<String> {
        if diff.is_empty() {
            return None;
        }
        if self.turn_diff_bytes.saturating_add(diff.len()) > self.limits.diff_turn_max_bytes {
            return None;
        }
        self.turn_diff_bytes += diff.len();
        Some(diff)
    }

    fn snapshot_workspace_baseline(&mut self, previous: &HashMap<PathBuf, FileSnapshot>) {
        let mut total_bytes = 0usize;
        if hrdr_agent::in_git_repo(&self.root) {
            let walker = hrdr_tools::TreeWalkBuilder::new(&self.root, &self.sandbox)
                .max_depth(WATCH_BASELINE_MAX_DEPTH)
                .hidden(false)
                .filter_entry(|entry| {
                    if entry.depth() == 0 {
                        return true;
                    }
                    let name = entry.file_name().to_string_lossy();
                    !WALK_SKIP_DIRS.contains(&name.as_ref())
                })
                .build();
            for entry in walker.flatten() {
                if self.baselines.len() >= self.limits.baseline_max_files
                    || total_bytes >= self.limits.baseline_max_bytes
                {
                    self.baseline_truncated = true;
                    break;
                }
                let Some(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let Some(rel) = self.normalize_rel_path(entry.path()) else {
                    continue;
                };
                if let Some(snap) = snapshot_or_reuse(
                    entry.path(),
                    &self.canonical_root,
                    self.limits.diff_file_max_bytes,
                    previous.get(&rel),
                ) {
                    let bytes = snap.text_byte_len();
                    if total_bytes.saturating_add(bytes) > self.limits.baseline_max_bytes {
                        self.baseline_truncated = true;
                        break;
                    }
                    total_bytes += bytes;
                    self.baselines.insert(rel, snap);
                }
            }
        } else {
            let mut stack = vec![(self.root.clone(), 0usize)];
            'walk: while let Some((dir, depth)) = stack.pop() {
                if depth > WATCH_BASELINE_MAX_DEPTH {
                    continue;
                }
                if self.baselines.len() >= self.limits.baseline_max_files
                    || total_bytes >= self.limits.baseline_max_bytes
                {
                    self.baseline_truncated = true;
                    break 'walk;
                }
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if self.baselines.len() >= self.limits.baseline_max_files
                        || total_bytes >= self.limits.baseline_max_bytes
                    {
                        self.baseline_truncated = true;
                        break 'walk;
                    }
                    let path = entry.path();
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if ft.is_dir() {
                        if WALK_SKIP_DIRS.contains(&name.as_ref()) {
                            continue;
                        }
                        stack.push((path, depth + 1));
                    } else if ft.is_file()
                        && let Some(rel) = self.normalize_rel_path(&path)
                        && let Some(snap) = snapshot_or_reuse(
                            &path,
                            &self.canonical_root,
                            self.limits.diff_file_max_bytes,
                            previous.get(&rel),
                        )
                    {
                        let bytes = snap.text_byte_len();
                        if total_bytes.saturating_add(bytes) > self.limits.baseline_max_bytes {
                            self.baseline_truncated = true;
                            break 'walk;
                        }
                        total_bytes += bytes;
                        self.baselines.insert(rel, snap);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_policy() -> Arc<hrdr_tools::SandboxPolicy> {
        Arc::new(hrdr_tools::SandboxPolicy::unconfined())
    }

    #[test]
    fn walk_skip_dirs_filter_skips_build_and_vcs_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(is_watch_skipped_path(&root.join("target/debug/app"), root));
        assert!(is_watch_skipped_path(&root.join(".git/index"), root));
        assert!(is_watch_skipped_path(
            &root.join("node_modules/pkg/index.js"),
            root
        ));
        assert!(is_watch_skipped_path(
            &root.join("web/node_modules/a.js"),
            root
        ));
        assert!(!is_watch_skipped_path(&root.join("src/main.rs"), root));
        assert!(!is_watch_skipped_path(
            &root.join(".github/workflows/ci.yml"),
            root
        ));
    }

    /// hrdr's own temp files never reach the watcher: the atomic writer
    /// creates then renames them, so a `deleted` for one is a false alarm —
    /// while a user's file that merely mentions a tag stays watched, both
    /// through the batch filter and the single-path check.
    #[test]
    fn hrdr_temp_files_are_skipped_but_a_users_own_files_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let canonical = std::fs::canonicalize(root).unwrap();

        assert!(is_watch_skipped_path(
            &root.join(".config.toml.hrdr-tmp-123-0"),
            root
        ));
        // A user's own file stays watched: one that only mentions the tag…
        assert!(!is_watch_skipped_path(
            &root.join("notes.hrdr-tmp.md"),
            root
        ));
        assert!(!is_watch_skipped_path(
            &root.join(".env.hrdr-tmp-old"),
            root
        ));
        // …one with no leading dot…
        assert!(!is_watch_skipped_path(&root.join("foo.hrdr-tmp-1-2"), root));
        // …one with something after the digits…
        assert!(!is_watch_skipped_path(
            &root.join(".config.toml.hrdr-tmp-1-2.old"),
            root
        ));
        // …and one carrying a tag hrdr no longer mints.
        assert!(!is_watch_skipped_path(
            &root.join("src/.lib.rs.hrdr-stage-9-1"),
            root
        ));

        let kept = filter_watch_paths(
            &[
                root.join(".secrets.json.hrdr-tmp-7-0"),
                root.join("notes.hrdr-tmp.md"),
            ],
            root,
            &canonical,
        );
        assert_eq!(
            kept,
            vec![root.join("notes.hrdr-tmp.md")],
            "only the user's own file is watched"
        );
    }

    /// A rename event names both sides: hrdr's own temp file is dropped, the
    /// final path the rename lands on stays watched — the atomic save shows
    /// as a change to the file it wrote, never as a deletion of the temp.
    #[test]
    fn a_rename_naming_the_temp_and_the_final_path_keeps_the_final_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let canonical = std::fs::canonicalize(root).unwrap();

        let kept = filter_watch_paths(
            &[
                root.join(".config.toml.hrdr-tmp-123-0"),
                root.join("config.toml"),
            ],
            root,
            &canonical,
        );
        assert_eq!(
            kept,
            vec![root.join("config.toml")],
            "the final path is watched, the temp is not"
        );
    }

    #[test]
    fn changed_existing_file_emits_notice_with_counts_and_unified_diff() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "line1\nline2\nline3\n").unwrap();

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        tracker.begin_turn();
        tracker.on_tool_start(
            PaneId::MAIN,
            "call-1",
            "shell",
            r#"{"command":"sed -i ..."}"#,
            Instant::now(),
        );

        std::fs::write(&file, "line1\nline2_changed\nline3\nline4\n").unwrap();
        let t0 = Instant::now();
        tracker.record_paths([file.clone()], t0);

        let changes =
            tracker.on_tool_end(PaneId::MAIN, "call-1", "shell", "ok", true, Instant::now());
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].notice, "[shell] changed src/lib.rs (+2 −1)");
        let diff = changes[0].diff.as_deref().expect("diff emitted");
        assert!(diff.contains("--- a/src/lib.rs"), "{diff}");
        assert!(diff.contains("-line2"), "{diff}");
        assert!(diff.contains("+line2_changed"), "{diff}");
        assert!(diff.contains("+line4"), "{diff}");
    }

    #[test]
    fn created_and_deleted_files_emit_expected_notices_and_diffs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let doomed = root.join("old.txt");
        std::fs::write(&doomed, "goodbye\nworld\n").unwrap();

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        tracker.begin_turn();

        let created = root.join("new.txt");
        std::fs::write(&created, "alpha\nbeta\ngamma\n").unwrap();
        std::fs::remove_file(&doomed).unwrap();

        let t0 = Instant::now();
        tracker.record_paths([created.clone(), doomed.clone()], t0);
        let changes = tracker.flush_due(t0 + WATCH_DEBOUNCE);

        assert_eq!(changes.len(), 2);
        // Sorted deterministically by relative path (`new.txt` before `old.txt`).
        assert_eq!(changes[0].notice, "[turn] created new.txt (3 lines)");
        let created_diff = changes[0].diff.as_deref().expect("created diff");
        assert!(created_diff.contains("+alpha"), "{created_diff}");
        assert!(created_diff.contains("+gamma"), "{created_diff}");

        assert_eq!(changes[1].notice, "[turn] deleted old.txt");
        let deleted_diff = changes[1].diff.as_deref().expect("deleted diff");
        assert!(deleted_diff.contains("-goodbye"), "{deleted_diff}");
    }

    #[test]
    fn binary_oversized_and_turn_cap_files_emit_notice_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let limits = FileWatchLimits {
            diff_file_max_bytes: 64,
            diff_turn_max_bytes: 80,
            ..FileWatchLimits::default()
        };
        let mut tracker =
            FileWatchTracker::with_limits(root.to_path_buf(), true, limits, test_policy());
        tracker.begin_turn();

        let bin = root.join("img.bin");
        std::fs::write(&bin, [0u8, 1, 2, 3, 255]).unwrap();
        let big = root.join("big.txt");
        std::fs::write(&big, "x".repeat(128)).unwrap();
        let small_a = root.join("a.txt");
        std::fs::write(&small_a, "hello\n").unwrap();
        let small_b = root.join("b.txt");
        std::fs::write(&small_b, "world\nmore text here\n").unwrap();

        let t0 = Instant::now();
        tracker.record_paths([bin, big, small_a, small_b], t0);
        let changes = tracker.flush_due(t0 + WATCH_DEBOUNCE);
        assert_eq!(changes.len(), 4);

        // `a.txt` fits inside the 80-byte turn diff cap.
        assert_eq!(changes[0].notice, "[turn] created a.txt (1 line)");
        assert!(changes[0].diff.is_some());

        // `b.txt` exceeds the remaining turn diff cap → notice-only, no diff.
        assert_eq!(changes[1].notice, "[turn] created b.txt (2 lines)");
        assert!(changes[1].diff.is_none());

        // `big.txt` exceeds per-file cap → notice-only.
        assert_eq!(changes[2].notice, "[turn] created big.txt (oversized)");
        assert!(changes[2].diff.is_none());

        // `img.bin` contains NUL bytes → notice-only.
        assert_eq!(changes[3].notice, "[turn] created img.bin (binary)");
        assert!(changes[3].diff.is_none());
    }

    #[test]
    fn native_edit_write_replace_changes_are_deduped_but_later_shell_edits_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("app.rs");
        std::fs::write(&file, "fn a() {}\n").unwrap();

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        tracker.begin_turn();

        let started = Instant::now();
        let t0 = started + Duration::from_millis(10);
        let t1 = t0 + Duration::from_millis(50);
        let t2 = t1 + Duration::from_millis(50);

        // Native `edit` modifies `app.rs`.
        tracker.on_tool_start(PaneId::MAIN, "e1", "edit", r#"{"path":"app.rs"}"#, started);
        std::fs::write(&file, "fn b() {}\n").unwrap();
        tracker.record_paths([file.clone()], t0);
        // Suppressed while `edit` is still in flight.
        assert!(tracker.flush_due(t0 + WATCH_DEBOUNCE).is_empty());
        assert!(
            tracker
                .on_tool_end(
                    PaneId::MAIN,
                    "e1",
                    "edit",
                    "Replaced 1 occurrence in app.rs",
                    true,
                    t0
                )
                .is_empty()
        );
        // A delayed OS watcher event arriving after `ToolEnd` is also deduped.
        tracker.record_paths([file.clone()], t1);
        assert!(tracker.flush_due(t1 + WATCH_DEBOUNCE).is_empty());

        // Native `replace` modifies `app.rs` (reported via `+++ b/app.rs` in result).
        tracker.on_tool_start(
            PaneId::MAIN,
            "r1",
            "replace",
            r#"{"pattern":"b","replace":"c"}"#,
            t1,
        );
        std::fs::write(&file, "fn c() {}\n").unwrap();
        tracker.record_paths([file.clone()], t1);
        let replace_result = "Replaced 1 occurrence across 1 file\n--- a/app.rs\n+++ b/app.rs\n@@ -1 +1 @@\n-fn b() {}\n+fn c() {}\n";
        assert!(
            tracker
                .on_tool_end(PaneId::MAIN, "r1", "replace", replace_result, true, t1)
                .is_empty()
        );
        tracker.record_paths([file.clone()], t2);
        assert!(tracker.flush_due(t2 + WATCH_DEBOUNCE).is_empty());

        // Later `shell` edit to the SAME file IS reported against the post-replace baseline.
        tracker.on_tool_start(
            PaneId::MAIN,
            "s1",
            "shell",
            r#"{"command":"sed -i 's/c/d/' app.rs"}"#,
            t2,
        );
        std::fs::write(&file, "fn d() {}\n").unwrap();
        tracker.record_paths([file], t2);
        let changes = tracker.on_tool_end(PaneId::MAIN, "s1", "shell", "exit 0", true, t2);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].notice, "[shell] changed app.rs (+1 −1)");
        let diff = changes[0].diff.as_deref().expect("shell diff");
        assert!(diff.contains("-fn c() {}"), "{diff}");
        assert!(diff.contains("+fn d() {}"), "{diff}");
    }

    #[test]
    fn debounce_coalesces_rapid_formatter_writes_into_one_notice_and_diff() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("fmt.rs");
        std::fs::write(&file, "fn x(){}\n").unwrap();

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        tracker.begin_turn();

        let t0 = Instant::now();
        // Write 1
        std::fs::write(&file, "fn x() {}\n").unwrap();
        tracker.record_paths([file.clone()], t0);
        // Before debounce expires → nothing flushed.
        assert!(
            tracker
                .flush_due(t0 + Duration::from_millis(100))
                .is_empty()
        );

        // Write 2 resets the debounce window.
        let t1 = t0 + Duration::from_millis(120);
        std::fs::write(&file, "fn x() {\n}\n").unwrap();
        tracker.record_paths([file.clone()], t1);
        // t0 + WATCH_DEBOUNCE is still inside t1's window → still nothing.
        assert!(tracker.flush_due(t0 + WATCH_DEBOUNCE).is_empty());

        // Once t1 + WATCH_DEBOUNCE elapses → exactly one coalesced notice+diff.
        let changes = tracker.flush_due(t1 + WATCH_DEBOUNCE);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].notice, "[turn] changed fmt.rs (+2 −1)");
        let diff = changes[0].diff.as_deref().expect("coalesced diff");
        assert!(diff.contains("-fn x(){}"), "{diff}");
        assert!(diff.contains("+fn x() {"), "{diff}");
    }

    #[test]
    fn idle_events_outside_an_active_turn_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("notes.md");
        std::fs::write(&file, "v1\n").unwrap();

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        let t0 = Instant::now();
        std::fs::write(&file, "v2\n").unwrap();
        tracker.record_paths([file], t0);
        assert!(tracker.next_flush_deadline().is_none());
        assert!(tracker.flush_due(t0 + WATCH_DEBOUNCE).is_empty());
    }

    #[test]
    fn a_root_change_forgets_calls_that_ended_and_a_closing_turn() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("notes.md");
        std::fs::write(&file, "v1\n").unwrap();
        let sub = PaneId(7);

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        tracker.begin_turn();
        tracker.on_tool_start(sub, "call-1", "shell", "{}", Instant::now());
        assert!(
            tracker
                .on_tool_end(sub, "call-1", "shell", "", true, Instant::now())
                .is_empty()
        );
        tracker.on_tool_start(sub, "call-2", "replace", "{}", Instant::now());
        assert!(tracker.end_turn().is_empty(), "held by the running replace");

        tracker.set_root(root.to_path_buf());
        assert!(!tracker.is_turn_active(), "the closing turn is over");
        tracker.begin_turn();
        std::fs::write(&file, "v2\n").unwrap();
        tracker.record_paths([file], Instant::now());
        let changes = tracker.flush_all();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].pane, PaneId::MAIN, "the ended call is forgotten");
        assert_eq!(changes[0].notice, "[turn] changed notes.md (+1 −1)");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_escaping_cwd_are_never_read_or_diffed() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "TOP_SECRET_VALUE\n").unwrap();

        let outside_dir = outside.path().join("ext_dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_nested = outside_dir.join("nested.txt");
        std::fs::write(&outside_nested, "OUTSIDE_DIR_SECRET\n").unwrap();

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let leaf_link = root.join("link.txt");
        symlink(&secret, &leaf_link).unwrap();
        let dir_link = root.join("ext");
        symlink(&outside_dir, &dir_link).unwrap();
        let escaped_via_parent = dir_link.join("nested.txt");

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        tracker.begin_turn();

        let t0 = Instant::now();
        std::fs::write(&secret, "TOP_SECRET_MODIFIED\n").unwrap();
        std::fs::write(&outside_nested, "OUTSIDE_DIR_MODIFIED\n").unwrap();
        tracker.record_paths([leaf_link, escaped_via_parent], t0);
        let changes = tracker.flush_due(t0 + WATCH_DEBOUNCE);
        assert!(
            changes.is_empty(),
            "symlinks escaping cwd must emit nothing, got: {changes:?}"
        );
    }

    #[test]
    fn stripped_leading_slash_absolute_diff_header_is_deduped_on_tool_end() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("src/main.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "fn old() {}\n").unwrap();

        let mut tracker = FileWatchTracker::new(root.to_path_buf(), true, test_policy());
        tracker.begin_turn();

        // Simulate `replace` (or `edit`) returning a `unified_diff` header built
        // from the absolute path (which strips the leading `/`, producing
        // `+++ b/<abs_without_leading_slash>`).
        tracker.on_tool_start(
            PaneId::MAIN,
            "r-abs",
            "replace",
            r#"{"pattern":"old","replace":"new"}"#,
            Instant::now(),
        );
        std::fs::write(&file, "fn new() {}\n").unwrap();
        let abs_str = file.to_string_lossy().to_string();
        let diff_out = hrdr_tools::unified_diff(&abs_str, "fn old() {}\n", "fn new() {}\n");
        let t0 = Instant::now();
        tracker.record_paths([file.clone()], t0);
        assert!(
            tracker
                .on_tool_end(
                    PaneId::MAIN,
                    "r-abs",
                    "replace",
                    &diff_out,
                    true,
                    Instant::now()
                )
                .is_empty()
        );

        // Delayed event after ToolEnd must also be deduped against the refreshed baseline.
        let t1 = t0 + Duration::from_millis(50);
        tracker.record_paths([file], t1);
        assert!(tracker.flush_due(t1 + WATCH_DEBOUNCE).is_empty());
    }
}
