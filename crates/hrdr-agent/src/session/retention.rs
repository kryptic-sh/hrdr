use std::collections::HashSet;
use std::path::{
    Path,
    PathBuf,
};

use anyhow::{
    Context,
    Result,
};
use serde::Deserialize;

use super::lock::{
    OPEN_LOCK_ACQUIRE_ATTEMPTS,
    SESSION_LOCK_LEASE_FIELD,
    STALE_LOCK_AGE_SECS,
    acquire_open_lock,
    remove_open_lock_file_if_owned,
    write_leased_lock_content,
};
use super::{
    Session,
    SessionStore,
    journal_file,
    read_session_file_text,
    sanitize_name,
    session_id_from_path,
};

// ── retention: compress idle sessions, purge old auto-named ones ──────────────
//
// A background worker calls [`sweep_sessions`] every hour. It is peer-safe:
// multiple hrdr instances can run at once, and `sessions/.sweep.lock` ensures
// only one instance sweeps at a time (if a live owner holds it, the pass skips
// immediately). For each eligible session, the sweep also takes that session's
// open-lock — which fails (skipped) when a live instance has it open.

/// Cross-process lock file held for the duration of one [`sweep_sessions`] pass.
fn sweep_lock_path(base: &Path) -> PathBuf {
    base.join(".sweep.lock")
}

/// Owned guard for `sessions/.sweep.lock`, ensuring at most one hrdr instance
/// runs a retention pass at a time.
#[derive(Debug)]
struct SweepLock {
    lock_path: PathBuf,
    pid: u32,
    created: Option<u64>,
}

impl Drop for SweepLock {
    fn drop(&mut self) {
        remove_open_lock_file_if_owned(&self.lock_path, self.pid, self.created);
    }
}

/// Try to acquire `sessions/.sweep.lock` without waiting.
///
/// Reaps a stale lock (a dead owner past [`STALE_LOCK_AGE_SECS`], or an
/// unparseable lock aged past it) and retries; if a live owner holds the lock
/// or the file cannot be created, returns `None` so this pass skips immediately.
fn acquire_sweep_lock(base: &Path) -> Option<SweepLock> {
    let lock_path = sweep_lock_path(base);
    for _ in 0..OPEN_LOCK_ACQUIRE_ATTEMPTS {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                let (pid, created) = write_leased_lock_content(&mut f);
                drop(f);
                return Some(SweepLock {
                    lock_path,
                    pid,
                    created,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if crate::store_lock::is_stale_lock(
                    &lock_path,
                    STALE_LOCK_AGE_SECS,
                    SESSION_LOCK_LEASE_FIELD,
                ) {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        }
    }
    None
}

/// Minimal header fields read by retention before taking a session's open-lock
/// or deserializing its full message history.
#[derive(Deserialize)]
struct SweepMeta {
    #[serde(default)]
    updated: u64,
}

fn read_sweep_meta(path: &Path) -> Option<SweepMeta> {
    let data = read_session_file_text(path, true).ok()?;
    serde_json::from_str(&data).ok()
}

/// Policy governing session and sub-agent transcript retention sweeps, plus how
/// long a finished background command keeps its registry row for `/background`
/// (`command_purge_after`, which the sweeps themselves do not read).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Compress a session file whose stored [`Session::updated`] timestamp is
    /// older than this many seconds. `None` or `Some(0)` disables compression.
    pub session_compress_after: Option<u64>,
    /// Purge an eligible session whose stored [`Session::updated`] timestamp is
    /// older than this many seconds. `None` or `Some(0)` disables purging.
    pub session_purge_after: Option<u64>,
    /// Compress a sub-agent transcript older than this many seconds.
    /// `None` or `Some(0)` disables compression.
    pub subagent_compress_after: Option<u64>,
    /// Purge a sub-agent transcript older than this many seconds.
    /// `None` or `Some(0)` disables purging.
    pub subagent_purge_after: Option<u64>,
    /// Drop a finished background `shell` command's registry row once it is
    /// older than this many seconds, so `/background` can still show its output
    /// for a while after it settles. `None` or `Some(0)` disables the purge.
    pub command_purge_after: Option<u64>,
    /// Whether user-named sessions (`named_by_user == true`) may be purged when
    /// older than `session_purge_after`. `false` keeps them forever (they may
    /// still be compressed).
    pub purge_named_sessions: bool,
    /// Always keep the N most recently updated sessions across all directories
    /// regardless of age (`0` disables the floor). Protected sessions may still
    /// be compressed.
    pub keep_recent: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            session_compress_after: Some(crate::DEFAULT_RETENTION_SESSION_COMPRESS_AFTER),
            session_purge_after: Some(crate::DEFAULT_RETENTION_SESSION_PURGE_AFTER),
            subagent_compress_after: Some(crate::DEFAULT_RETENTION_SUBAGENT_COMPRESS_AFTER),
            subagent_purge_after: Some(crate::DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER),
            command_purge_after: Some(crate::DEFAULT_RETENTION_COMMAND_PURGE_AFTER),
            purge_named_sessions: crate::DEFAULT_RETENTION_PURGE_NAMED_SESSIONS,
            keep_recent: crate::DEFAULT_RETENTION_KEEP_RECENT,
        }
    }
}

/// One retention pass over every stored session and sub-agent transcript using
/// a [`RetentionPolicy`].
///
/// - A session whose stored [`Session::updated`] timestamp is older than
///   `policy.session_compress_after` has its plaintext `<id>.json` and sibling
///   `<id>.jsonl` zstd-compressed to `.zst`.
/// - A session whose stored [`Session::updated`] timestamp is older than
///   `policy.session_purge_after` is deleted — unless it is among the global
///   top `policy.keep_recent` most recently updated sessions, or it was named
///   by the user (`named_by_user == true`) and `!policy.purge_named_sessions`.
///   Protected / retained sessions may still be compressed.
/// - Sub-agent transcripts under `subagents/<session-id>/` are compressed past
///   `policy.subagent_compress_after` and purged past
///   `policy.subagent_purge_after` based on their latest stored interaction
///   timestamp, or — for a legacy transcript that records none — the sibling
///   snapshot's `updated`, else the transcript's own mtime. Because a live
///   parent session can still retain and steer a settled sub-agent after
///   `Record::End`, every compression or purge acquires the parent session's
///   open-lock and re-inspects the transcript under it first; if the parent
///   session is open in any process, its sub-agent transcripts are skipped.
///   Transcripts named by `keep` are also left alone entirely — see
///   [`sweep_sessions_with_policy_keeping`].
/// - Session files that cannot be parsed or carry no stored timestamp (`0` /
///   absent) are skipped rather than judged from filesystem mtime.
///
/// Best-effort throughout: acquires `sessions/.sweep.lock` for the entire pass
/// (skipping immediately if another live instance is sweeping), and any
/// per-file error (a busy open-lock, an unreadable file) skips that file while
/// the sweep continues.
pub fn sweep_sessions_with_policy(policy: &RetentionPolicy) {
    sweep_sessions_with_policy_in(&SessionStore::at_default(), policy);
}

/// [`sweep_sessions_with_policy`] in `store`'s layout: one retention pass over
/// every session and sub-agent transcript under `store`'s root.
pub fn sweep_sessions_with_policy_in(store: &SessionStore, policy: &RetentionPolicy) {
    sweep_sessions_with_policy_keeping_in(store, policy, &HashSet::new());
}

/// [`sweep_sessions_with_policy`], but leaving the transcripts whose file stems
/// are in `keep` (a `<dir>/<stem>` path, without the `.jsonl` suffix) untouched.
///
/// A finished sub-agent run's `End` frame is not final while this process still
/// holds the run: a prompt inside its retention window runs another stretch that
/// appends to the same file, and compressing or purging it would unlink the
/// plaintext the writer still holds. The frontend's retention worker passes
/// [`AgentRegistry::retained_transcript_stems`] here; a caller with no live runs
/// (a headless sweep, a test) uses [`sweep_sessions_with_policy`] instead.
///
/// [`AgentRegistry::retained_transcript_stems`]: crate::AgentRegistry::retained_transcript_stems
pub fn sweep_sessions_with_policy_keeping(policy: &RetentionPolicy, keep: &HashSet<PathBuf>) {
    sweep_sessions_with_policy_keeping_in(&SessionStore::at_default(), policy, keep);
}

/// [`sweep_sessions_with_policy_keeping`] in `store`'s layout.
pub fn sweep_sessions_with_policy_keeping_in(
    store: &SessionStore,
    policy: &RetentionPolicy,
    keep: &HashSet<PathBuf>,
) {
    let compress_after = policy.session_compress_after.filter(|&t| t > 0);
    let purge_after = policy.session_purge_after.filter(|&t| t > 0);
    let subagent_compress_after = policy.subagent_compress_after.filter(|&t| t > 0);
    let subagent_purge_after = policy.subagent_purge_after.filter(|&t| t > 0);
    if compress_after.is_none()
        && purge_after.is_none()
        && subagent_compress_after.is_none()
        && subagent_purge_after.is_none()
    {
        return;
    }
    let base = store.root().to_path_buf();
    if !base.is_dir() {
        return;
    }
    let Some(_sweep_lock) = acquire_sweep_lock(&base) else {
        return;
    };
    // Each directory directly under the root, not the root itself: the legacy
    // flat layout (snapshots at the root, `subagents/` directly under it) is
    // not swept. A cwd dir's own `subagents/` sits one level below it and
    // holds `.jsonl` files, so it is swept by `sweep_subagents_dir` rather
    // than as a session dir.
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            }
        }
    }
    let protected: std::collections::HashSet<(PathBuf, String)> =
        if policy.keep_recent > 0 && purge_after.is_some() {
            let mut by_session: std::collections::HashMap<(PathBuf, String), u64> =
                std::collections::HashMap::new();
            for dir in &dirs {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if !name.ends_with(".json") && !name.ends_with(".json.zst") {
                        continue;
                    }
                    let Some(id) = session_id_from_path(&path) else {
                        continue;
                    };
                    if id != sanitize_name(&id) {
                        continue;
                    }
                    let Some(meta) = read_sweep_meta(&path) else {
                        continue;
                    };
                    if meta.updated > 0 {
                        let key = (dir.clone(), id);
                        by_session
                            .entry(key)
                            .and_modify(|u| *u = (*u).max(meta.updated))
                            .or_insert(meta.updated);
                    }
                }
            }
            let mut seen: Vec<(u64, PathBuf, String)> = by_session
                .into_iter()
                .map(|((dir, id), updated)| (updated, dir, id))
                .collect();
            // Most recently updated first, tie-broken deterministically by (dir, id).
            seen.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| b.2.cmp(&a.2))
            });
            seen.into_iter()
                .take(policy.keep_recent)
                .map(|(_, dir, id)| (dir, id))
                .collect()
        } else {
            std::collections::HashSet::new()
        };
    for dir in &dirs {
        if compress_after.is_some() || purge_after.is_some() {
            sweep_dir(
                dir,
                compress_after,
                purge_after,
                policy.purge_named_sessions,
                &protected,
            );
        }
        if subagent_compress_after.is_some() || subagent_purge_after.is_some() {
            sweep_subagents_dir(dir, subagent_compress_after, subagent_purge_after, keep);
        }
    }
}

/// One retention pass over every stored session. `compress_after` /
/// `purge_after` are ages in seconds; `None` or `0` disables that phase.
///
/// Convenience wrapper around [`sweep_sessions_with_policy`] that never purges
/// user-named sessions and disables the `keep_recent` floor.
pub fn sweep_sessions(compress_after: Option<u64>, purge_after: Option<u64>) {
    sweep_sessions_in(&SessionStore::at_default(), compress_after, purge_after);
}

/// [`sweep_sessions`] in `store`'s layout.
pub fn sweep_sessions_in(
    store: &SessionStore,
    compress_after: Option<u64>,
    purge_after: Option<u64>,
) {
    sweep_sessions_with_policy_in(
        store,
        &RetentionPolicy {
            session_compress_after: compress_after,
            session_purge_after: purge_after,
            subagent_compress_after: None,
            subagent_purge_after: None,
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        },
    );
}

/// Sweep one directory of session files (non-recursive), acting on each whose
/// stored [`Session::updated`] timestamp is past a threshold. See
/// [`sweep_sessions_with_policy`].
fn sweep_dir(
    dir: &Path,
    compress_after: Option<u64>,
    purge_after: Option<u64>,
    purge_named_sessions: bool,
    protected: &std::collections::HashSet<(PathBuf, String)>,
) {
    let now = hrdr_tools::unix_now();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // Set once a purge actually deletes something, so the blob GC below — which
    // has to re-read every surviving session in the directory — only runs when
    // there is a reason to.
    let mut purged = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let is_json = name.ends_with(".json");
        if !is_json && !name.ends_with(".json.zst") {
            continue;
        }
        let Some(id) = session_id_from_path(&path) else {
            continue;
        };
        // A session file hrdr writes always carries a sanitized id. A stem that
        // does not round-trip (empty, `.`/`..`, uppercase, embedded separators)
        // is not one of ours — skip it rather than delete derived data under a
        // path derived from an unsanitized id (`subagents/..` would resolve to
        // the session directory itself and wipe the whole cwd's sessions).
        if id != sanitize_name(&id) {
            continue;
        }
        // Decide from the stored `updated` timestamp, never filesystem mtime.
        // Unparseable files or files without a stored timestamp (`0`) are
        // skipped rather than guessed from mtime.
        let Some(meta) = read_sweep_meta(&path) else {
            continue;
        };
        if meta.updated == 0 {
            continue;
        }
        let is_protected = protected.contains(&(dir.to_path_buf(), id.clone()));
        let age = now.saturating_sub(meta.updated);
        let jsonl_path = dir.join(format!("{id}.jsonl"));
        let want_purge = !is_protected && purge_after.is_some_and(|t| age > t);
        let want_compress_json = is_json && compress_after.is_some_and(|t| age > t);
        let want_compress_jsonl = compress_after.is_some_and(|t| age > t) && jsonl_path.exists();
        if !want_purge && !want_compress_json && !want_compress_jsonl {
            continue;
        }
        // Take the session's open-lock. Busy → a live instance is using it;
        // skip. Held for the whole action.
        let Ok(_lock) = acquire_open_lock(dir, &id) else {
            continue;
        };
        // Re-read under the open-lock so a session saved between the pre-check
        // and lock acquisition is never purged or compressed on a stale
        // timestamp, and corrupt files are left intact for `/doctor`.
        let Ok(session) = Session::parse_path(&path, true) else {
            continue;
        };
        if session.updated == 0 {
            continue;
        }
        let age = hrdr_tools::unix_now().saturating_sub(session.updated);
        let want_purge = !is_protected && purge_after.is_some_and(|t| age > t);
        let want_compress_json = is_json && compress_after.is_some_and(|t| age > t);
        let want_compress_jsonl = compress_after.is_some_and(|t| age > t) && jsonl_path.exists();
        if want_purge && (purge_named_sessions || !session.state.named_by_user) {
            // Eligible and old enough → purge outright, together with the
            // session's derived data: its sibling transcript jsonl (plaintext
            // or compressed) and its sub-agents' transcript dir. Otherwise
            // deleting the `.json` orphans them under `sessions/<cwd>/`.
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(&jsonl_path);
            let _ = std::fs::remove_file(crate::transcript_log::compressed_transcript_path(
                &jsonl_path,
            ));
            let _ = std::fs::remove_file(journal_file(dir, &id));
            let _ = std::fs::remove_dir_all(dir.join("subagents").join(&id));
            // Its attachment blobs are shared with every other session in this
            // directory, so they cannot be deleted from here — the GC below
            // decides, once every survivor has been consulted.
            purged = true;
            continue;
        }
        if want_compress_json {
            let _ = compress_session_file(&path);
        }
        if want_compress_jsonl {
            let _ = compress_file_zst(&jsonl_path);
        }
    }
    if purged {
        collect_blob_garbage(dir);
    }
}

/// Sweep sub-agent transcripts under `dir/subagents/<session-id>/`.
///
/// Compresses `.jsonl` transcripts older than `compress_after` to `.jsonl.zst`
/// and purges `.jsonl` / `.jsonl.zst` transcripts older than `purge_after`,
/// based on their latest stored interaction timestamp (`Record::Start`,
/// `Record::Error`, `Record::End`). A legacy transcript that records no
/// timestamp at all is aged by its sibling `.json` snapshot's `updated`, or by
/// its own mtime when that snapshot is missing or unreadable — see
/// [`subagent_transcript_age_ts`].
///
/// Live-writer safety: a transcript's `Record::End` is not final while its
/// parent session is open — a retained run can still be steered and append
/// after `End`. Every compression or purge therefore acquires the parent
/// session's open-lock and re-inspects the transcript under it before acting;
/// if any live process holds the open-lock, that session's sub-agent
/// transcripts are skipped until it closes.
///
/// `keep` names the transcript file stems (`<dir>/<stem>`, no suffix) this
/// process still holds a run for. Their `End` frame is not final — a steered
/// stretch appends after it — so they are skipped whole, on both the compress
/// and the purge side.
fn sweep_subagents_dir(
    dir: &Path,
    compress_after: Option<u64>,
    purge_after: Option<u64>,
    keep: &HashSet<PathBuf>,
) {
    let subagents_root = dir.join("subagents");
    if !subagents_root.is_dir() {
        return;
    }
    let Ok(session_dirs) = std::fs::read_dir(&subagents_root) else {
        return;
    };
    let now = hrdr_tools::unix_now();
    for entry in session_dirs.flatten() {
        let session_sub_dir = entry.path();
        if !session_sub_dir.is_dir() {
            continue;
        }
        let Some(sid) = session_sub_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if sid != sanitize_name(sid) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&session_sub_dir) else {
            continue;
        };
        let mut parent_busy = false;
        for file_entry in files.flatten() {
            let file_path = file_entry.path();
            let Some(name) = file_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let is_jsonl = name.ends_with(".jsonl");
            let is_zst = name.ends_with(".jsonl.zst");
            if !is_jsonl && !is_zst {
                continue;
            }
            // A file this process still writes to is not the sweep's: its `End`
            // frame is not final, and a steered stretch appends after it.
            let stem = name
                .strip_suffix(".jsonl.zst")
                .or_else(|| name.strip_suffix(".jsonl"));
            if stem.is_some_and(|s| keep.contains(&session_sub_dir.join(s))) {
                continue;
            }
            let Some(info) = crate::transcript_log::inspect_transcript_retention(&file_path) else {
                continue;
            };
            let Some(last_ts) = subagent_transcript_age_ts(&file_path, stem, &info) else {
                continue;
            };
            let age = now.saturating_sub(last_ts);
            let want_purge = purge_after.is_some_and(|t| age > t);
            let want_compress = is_jsonl && compress_after.is_some_and(|t| age > t);
            if !want_purge && !want_compress {
                continue;
            }
            // Acquire the parent session's open-lock before compressing or
            // purging any sub-agent transcript — even one with `Record::End`,
            // since a live parent may still retain and steer it.
            let Ok(_lock) = acquire_open_lock(dir, sid) else {
                parent_busy = true;
                break;
            };
            let Some(fresh) = crate::transcript_log::inspect_transcript_retention(&file_path)
            else {
                continue;
            };
            let Some(fresh_ts) = subagent_transcript_age_ts(&file_path, stem, &fresh) else {
                continue;
            };
            let fresh_age = hrdr_tools::unix_now().saturating_sub(fresh_ts);
            let want_purge = purge_after.is_some_and(|t| fresh_age > t);
            let want_compress = is_jsonl && compress_after.is_some_and(|t| fresh_age > t);
            if want_purge {
                let _ = std::fs::remove_file(&file_path);
                if let Some(stem) = stem {
                    let _ = std::fs::remove_file(session_sub_dir.join(format!("{stem}.json")));
                    let _ = std::fs::remove_file(session_sub_dir.join(format!("{stem}.json.zst")));
                }
            } else if want_compress {
                let _ = compress_file_zst(&file_path);
            }
        }
        // Clean up the session's sub-agent directory once empty (skip when the
        // parent session is open).
        if !parent_busy {
            let _ = std::fs::remove_dir(&session_sub_dir);
        }
    }
}

/// The timestamp a sub-agent transcript's retention clock runs from.
///
/// A transcript ages by the latest interaction timestamp it records
/// (`TranscriptRetentionInfo::last_ts`). One written before `ts` existed
/// (2026-12-04) records none, so it ages by its sibling `<stem>.json` snapshot's
/// `updated` — the session clock the main sweep reads too — and by its own
/// mtime when that snapshot is missing, unreadable or carries no usable
/// `updated`. `None` when neither yields a timestamp: the snapshot has none
/// and the transcript either cannot be stat'ed or its mtime is epoch `0` or
/// pre-epoch — which leaves the transcript alone rather than judging it from a
/// timestamp it does not have.
fn subagent_transcript_age_ts(
    transcript_path: &Path,
    stem: Option<&str>,
    info: &crate::transcript_log::TranscriptRetentionInfo,
) -> Option<u64> {
    if let Some(ts) = info.last_ts {
        return Some(ts);
    }
    stem.and_then(|stem| {
        let dir = transcript_path.parent()?;
        // A snapshot the sweep already compressed is read from its `.zst`.
        [format!("{stem}.json"), format!("{stem}.json.zst")]
            .iter()
            .find_map(|name| read_sweep_meta(&dir.join(name)))
            .map(|meta| meta.updated)
            .filter(|&updated| updated > 0)
    })
    .or_else(|| file_mtime_secs(transcript_path))
}

/// `path`'s modification time in unix seconds, when it is readable and
/// non-zero.
fn file_mtime_secs(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = modified
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs();
    (secs > 0).then_some(secs)
}

/// Delete the attachment blobs in `dir` that no session left in `dir` still
/// references — the cleanup half of a purge.
///
/// Blobs are content-addressed and shared: two sessions that attached the same
/// image name the same file, so a purged session's references are not its
/// property to delete. The set of live digests is therefore rebuilt from the
/// survivors (mark), and only what is in no survivor is unlinked (sweep).
///
/// **A directory with any unreadable session is left completely alone.** An
/// incomplete mark set does not produce a smaller cleanup, it produces deletion
/// of blobs something still needs — and `sweep_dir` deliberately keeps
/// unparseable session files rather than deleting them, so this case is real.
///
/// **The store's lock is held across mark AND sweep**, so no peer can write a
/// blob and the session naming it in between the two. A lock we cannot take
/// means a peer is writing right now, which is exactly when a mark set goes
/// stale: skip the whole collection, and let the next hourly pass do it.
fn collect_blob_garbage(dir: &Path) {
    let blobs = crate::attachment_store::blob_dir_in(dir);
    if !blobs.is_dir() {
        return;
    }
    let Ok(_lock) = crate::attachment_store::lock_blob_store(dir) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut keep: HashSet<String> = HashSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_session = path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.ends_with(".json") || n.ends_with(".json.zst"));
        if !is_session {
            continue;
        }
        // The unresolved parse: the mark phase needs the digests, not the bytes.
        // GC discards read errors; use the default diagnostic style.
        let Ok(session) = Session::parse_path(&path, true) else {
            return; // a session we cannot read may reference anything — do nothing
        };
        for entry in &session.state.attachment_refs {
            keep.extend(entry.files.iter().map(|r| r.sha256.clone()));
        }
    }
    crate::attachment_store::sweep_blobs(&blobs, &keep);
}

/// Compress `path` to `<path>.zst` (zstd level 3), atomically and preserving
/// the original mtime, then remove the plaintext. Returns an error without
/// touching the plaintext if any step before the swap fails.
fn compress_file_zst(path: &Path) -> Result<PathBuf> {
    let orig_mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .with_context(|| format!("reading mtime for {}", path.display()))?;
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    // Level 3 is zstd's default — strong ratio for very little CPU.
    let compressed = zstd::encode_all(&data[..], 3)
        .with_context(|| format!("compressing {}", path.display()))?;
    let zst_path = crate::transcript_log::compressed_transcript_path(path);
    crate::write_atomic(&zst_path, &compressed)
        .with_context(|| format!("writing {}", zst_path.display()))?;
    // Preserve the plaintext's mtime on the compressed copy as a courtesy for
    // external tools (retention itself reads stored interaction timestamps).
    let _ = std::fs::set_times(
        &zst_path,
        std::fs::FileTimes::new().set_modified(orig_mtime),
    );
    // Only now drop the plaintext: the compressed copy is fully written.
    std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    Ok(zst_path)
}

/// Compress a plaintext `<id>.json` to `<id>.json.zst` (zstd level 3), atomically
/// and preserving the original mtime, then remove the plaintext. The caller must
/// hold the session's open-lock. Returns an error without touching the plaintext
/// if any step before the swap fails.
fn compress_session_file(json_path: &Path) -> Result<()> {
    compress_file_zst(json_path).map(|_| ())
}

#[cfg(test)]
mod tests;
