//! On-disk session persistence.
//!
//! A session is the conversation (`ChatMessage` history) plus light metadata,
//! stored as JSON under `$XDG_DATA_HOME/hrdr/sessions` (default
//! `~/.local/share/hrdr/sessions`). Sessions are partitioned by working
//! directory: each lives at `sessions/<cwd-slug>/<name-slug>.json`, so the
//! files are easy to manage by hand and startup auto-resume scopes to a project.

use std::collections::HashMap;
use std::io::{
    Read,
    Write,
};
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Mutex,
    OnceLock,
};
use std::time::SystemTime;

use crate::Message;
use crate::normalize_cwd;
use anyhow::{
    Context,
    Result,
};
use serde::{
    Deserialize,
    Serialize,
};

mod lock;
mod naming;
mod relative;
mod retention;
mod run_state;
mod state;
mod store;

use lock::acquire_existing_open_lock;
pub use lock::{
    LiveSessionLock,
    Reservation,
    SessionBusy,
    SessionLock,
    acquire_open_lock,
    acquire_session_lock,
    acquire_session_lock_in,
    list_live_session_locks,
    list_live_session_locks_in,
    unique_session_id,
    unique_session_id_in,
};
pub(crate) use lock::{
    OPEN_LOCK_ACQUIRE_ATTEMPTS,
    SESSION_LOCK_LEASE_FIELD,
    STALE_LOCK_AGE_SECS,
    remove_open_lock_file_if_owned,
    write_leased_lock_content,
};
pub use naming::{
    SESSION_NAME_MAX_CHARS,
    SessionNaming,
    default_session_name,
    sanitize_display_label,
    sanitize_name,
    session_name_from,
};
pub use relative::{
    ChildTranscriptDir,
    InvalidSessionPath,
    SessionRelativePath,
};
pub use retention::{
    RetentionPolicy,
    sweep_sessions,
    sweep_sessions_in,
    sweep_sessions_with_policy,
    sweep_sessions_with_policy_in,
    sweep_sessions_with_policy_keeping,
    sweep_sessions_with_policy_keeping_in,
};
pub use run_state::RunState;
pub use state::{
    FailedTurn,
    LAST_LOG_MAX_CHARS,
    LegacyRunPaths,
    PersistedAcpSession,
    PersistedAsk,
    PersistedBackgroundTask,
    PersistedSubagentRun,
    RESTART_TOOL_RESULT,
    SessionState,
    SessionUsage,
};
pub use store::{
    InvalidNodeFingerprint,
    SessionStore,
    hub_state_dir,
    node_partition,
    node_sessions_root,
};

use state::persisted_messages;

/// v2: the identity is ONE key — `model: "provider://model"` — where v1 wrote
/// `model` and `provider` side by side. A v1 file is refused: there is no
/// migration before 1.0, and `SessionState` reads its `model` as one identity.
const SESSION_VERSION: u32 = 2;

/// Maximum size of a single session file we are willing to load.
///
/// This prevents OOM from a corrupt or pathologically large session file.
/// The limit is generous: even a conversation with tens of thousands of turns
/// should fit comfortably within it.
pub const MAX_SESSION_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// A saved conversation: file metadata plus the [`SessionState`] it carries.
///
/// `Serialize` is hand-written rather than derived so that there is exactly ONE
/// on-disk shape (`SessionBody`): serializing a `Session` directly and letting
/// [`Session::save`] write it must not be able to produce different files, and a
/// derived impl would have quietly omitted the attachment references (which are
/// derived from the messages, not stored on the struct).
#[derive(Debug, Clone, Deserialize)]
pub struct Session {
    pub version: u32,
    /// Unix seconds.
    pub created: u64,
    /// Unix seconds of the last agent interaction (a save or event) — never a
    /// filesystem event. Retention's compression and purge clocks decide from
    /// this timestamp rather than file mtime; a file with `0` or no stored
    /// timestamp is skipped.
    #[serde(default)]
    pub updated: u64,
    #[serde(flatten)]
    pub state: SessionState,
}

impl Session {
    /// Wrap a state snapshot for writing to disk.
    pub fn new(state: SessionState) -> Self {
        let t = hrdr_tools::unix_now();
        Self {
            version: SESSION_VERSION,
            created: t,
            updated: t,
            state,
        }
    }

    /// The serialized shape of a save: [`Session`] with `created` taken from the
    /// created-cache instead of `self.created` (which is a fresh-timestamp guess
    /// from [`Self::new`] until the first save learns the file's real creation
    /// time). Borrowed, so a save serializes without cloning the whole state —
    /// the message history and transcript used to be deep-cloned once per write
    /// just to patch one `u64`.
    /// `attachments` describes the attachments currently on `state.messages`;
    /// [`Session::save`] passes the set it has just written blobs for, so a save
    /// hashes each attachment exactly once.
    fn body(&self, created: u64, attachments: Vec<crate::MessageAttachments>) -> SessionBody<'_> {
        SessionBody {
            version: self.version,
            created,
            updated: self.updated,
            attachments,
            state: &self.state,
        }
    }
}

impl Serialize for Session {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.body(
            self.created,
            crate::attachment_store::attachment_refs(&self.state.messages),
        )
        .serialize(s)
    }
}

/// The on-disk session body, field-for-field identical to [`Session`]'s
/// serialized shape except that `created` is supplied by the caller.
#[derive(serde::Serialize)]
struct SessionBody<'a> {
    version: u32,
    created: u64,
    updated: u64,
    /// Where each message's attachments are stored — the message's index, plus
    /// the name, media type, length and SHA-256 that names the blob
    /// (`crate::attachment_store`). The bytes are NOT here: a session file is
    /// rewritten on every tool round, and inlining base64 would re-serialize
    /// them all every time.
    ///
    /// Omitted entirely when there are none, so a conversation without
    /// attachments writes the same bytes it wrote before the store existed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<crate::MessageAttachments>,
    #[serde(flatten)]
    state: &'a SessionState,
}

/// Lightweight directory listing entry.
#[derive(Debug, Clone)]
pub struct SessionMeta {
    /// File stem — the id you `/resume` by.
    pub id: String,
    /// The session's display name (empty when the file could not be parsed).
    pub name: String,
    /// The working directory this session belongs to (empty when unreadable).
    pub cwd: String,
    /// Unix seconds of the last agent interaction (`Session.updated`).
    pub updated: u64,
    /// The model the session ran on, when the file parsed.
    pub model: Option<crate::ModelRef>,
    /// Absolute path to the session file.
    pub path: PathBuf,
    /// `None` = valid session; `Some(reason)` = file could not be loaded.
    pub error: Option<String>,
}

impl SessionMeta {
    /// Read listing metadata without resolving transcript sidecars or attachment blobs.
    pub fn read_path(path: &Path, unix_style_paths: bool) -> Result<Self> {
        let session = Session::parse_path(path, unix_style_paths)?;
        Ok(Self {
            id: session_id_from_path(path).unwrap_or_default(),
            name: session.state.name,
            cwd: session.state.cwd,
            updated: session.updated,
            model: Some(session.state.model),
            path: path.to_path_buf(),
            error: None,
        })
    }
}

/// The on-disk path of session `id` under `cwd` — `<cwd-slug>/<id>.json`.
pub fn session_file_path(cwd: &str, id: &str) -> PathBuf {
    SessionStore::at_default().session_json(cwd, id)
}

/// The session id (file stem) for a path, handling both `<id>.json` and the
/// compressed `<id>.json.zst`: `file_stem()` alone leaves `<id>.json` on the
/// compressed form, so strip a trailing `.json` too.
fn session_id_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    Some(stem.strip_suffix(".json").unwrap_or(stem).to_string())
}

/// Byte range of an uncompressed `.jsonl` transcript skipped during a
/// tail-first open so a frontend can backfill the older prefix asynchronously.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillSpec {
    pub path: PathBuf,
    pub end_offset: u64,
}

/// Why [`Session::open_path`] couldn't take ownership of a session.
#[derive(Debug)]
pub enum OpenError {
    /// Another live process holds the session's open-lock. Do not swap it in.
    Busy { pid: u32, started: u64 },
    /// The open-lock was acquired but the file failed to load; the lock has
    /// already been released before this is returned.
    Load(anyhow::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Busy { pid, .. } => {
                write!(f, "session is open in another hrdr instance (pid {pid})")
            }
            OpenError::Load(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// `$XDG_DATA_HOME/hrdr/sessions`, or `~/.local/share/hrdr/sessions`.
pub fn sessions_dir() -> PathBuf {
    SessionStore::default_root()
}

/// The per-cwd directory a session lives in, at the default sessions root.
#[cfg(test)]
fn session_dir(cwd: &str) -> PathBuf {
    SessionStore::at_default().cwd_dir(cwd)
}

/// The per-working-directory advisory lock file that serialises writer-startup
/// conflict checks across processes, at the default sessions root.
#[cfg(test)]
pub(crate) fn writer_start_lock_path(cwd: &str) -> PathBuf {
    SessionStore::at_default().writer_start_lock(cwd)
}

/// Whether the saved session `id` under `cwd` records `read_only: true`, in
/// `store`'s layout.
///
/// Missing or unreadable files answer `false` so a writer-start check keeps
/// treating an unknown holder as a writer.
pub(crate) fn saved_session_is_read_only_in(store: &SessionStore, cwd: &str, id: &str) -> bool {
    let dir = store.cwd_dir(cwd);
    let stem = sanitize_name(id);
    let plain = dir.join(format!("{stem}.json"));
    let path = if plain.exists() {
        plain
    } else {
        let compressed = dir.join(format!("{stem}.json.zst"));
        if !compressed.exists() {
            return false;
        }
        compressed
    };
    let Ok(text) = read_session_file_text(&path, false) else {
        return false;
    };
    #[derive(Deserialize, Default)]
    struct ReadOnlyFlag {
        #[serde(default)]
        read_only: bool,
    }
    serde_json::from_str::<ReadOnlyFlag>(&text)
        .map(|flag| flag.read_only)
        .unwrap_or(false)
}

/// [`saved_session_is_read_only_in`] at the default sessions root.
#[cfg(test)]
pub(crate) fn saved_session_is_read_only(cwd: &str, id: &str) -> bool {
    saved_session_is_read_only_in(&SessionStore::at_default(), cwd, id)
}

/// Whether the session file at `path`, which records `cwd`, sits in the folder
/// this version keys `cwd` to, in `store`'s layout. One that does not was
/// written under another slug (an earlier hrdr's `cwd_slug`, or the flat layout
/// directly under `sessions/`): it is not listed ([`list_sessions`]) and not
/// opened ([`Session::open_path`]), since saving it would write to
/// `store.cwd_dir(cwd)` and split the session across two folders.
fn in_its_session_dir(store: &SessionStore, path: &Path, cwd: &str) -> bool {
    path.parent() == Some(store.cwd_dir_lookup(cwd).as_path())
}

/// `session`, loaded from `path`, unless [`in_its_session_dir`] rejects it: then
/// an error naming the folder it is in and the one it belongs in.
fn refuse_stale_folder(
    store: &SessionStore,
    session: Session,
    path: &Path,
    unix_style_paths: bool,
) -> Result<Session> {
    if in_its_session_dir(store, path, &session.state.cwd) {
        return Ok(session);
    }
    let shown = |p: &Path| hrdr_tools::display_path(p, unix_style_paths);
    let folder = path.parent().unwrap_or(path);
    anyhow::bail!(
        "{} is in {}, which this version of hrdr no longer reads; move its files into {} to resume it",
        shown(path),
        shown(folder),
        shown(&store.cwd_dir(&session.state.cwd))
    )
}

/// `sessions/<cwd-slug>/subagents/<session-id>/` — where a session's sub-agent
/// transcripts live (one `.jsonl` per delegated `task`).
pub fn child_transcript_dir(cwd: &str, id: &str) -> PathBuf {
    SessionStore::at_default().subagent_dir(cwd, id)
}

/// `sessions/<cwd-slug>/<session-id>.jsonl` — the MAIN agent's durable transcript,
/// a sibling of its `<session-id>.json` snapshot. The append-only fold of its
/// `AgentEvent` stream, rebuilt on resume; the same shape as a sub-agent's, so
/// both agents share one on-disk transcript format.
pub fn session_transcript_path(cwd: &str, id: &str) -> PathBuf {
    SessionStore::at_default().session_jsonl(cwd, id)
}

/// In-process cache of each session file's `created` timestamp, keyed by its
/// absolute path.
///
/// `created` is fixed at a file's first write and never changes again, so it
/// only ever needs to be *learned* once per path — either from a load, or (on
/// a cache miss) the one fallback read in [`Session::save`] below. Every
/// subsequent save for the same path is then a hash-map lookup instead of a
/// full read + JSON parse of the previous file — which otherwise carries the
/// entire message history, and autosave runs synchronously on the UI thread
/// after every turn, `!command`, cancel and rename.
fn created_cache() -> &'static Mutex<HashMap<PathBuf, u64>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The first line of a session's journal: which `.json` it extends — how many
/// messages that file holds, and an anchor on the last of them — so a journal
/// left behind by a crash is never replayed onto a different history (a later
/// full save, a compaction that happens to land on the same count).
#[derive(Serialize, Deserialize)]
struct JournalHead {
    base: usize,
    anchor: String,
}

/// One append to a session's journal: the messages one tool round added, in
/// the same persisted form the `.json` uses.
#[derive(Serialize, Deserialize)]
struct JournalChunk {
    #[serde(with = "persisted_messages")]
    messages: Vec<Message>,
}

/// `<id>.rounds` beside `<id>.json`: the round journal.
fn journal_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.rounds", sanitize_name(id)))
}

/// What a journal's head anchors on: the SHA-256 of the last of `messages` in
/// persisted form (empty for none). Stable across processes, unlike `Hash`.
pub fn journal_anchor(messages: &[Message]) -> String {
    messages.last().map_or_else(String::new, |last| {
        let chunk = JournalChunk {
            messages: vec![last.clone()],
        };
        serde_json::to_string(&chunk)
            .map(|json| hrdr_llm::sha256_hex(json.as_bytes()))
            .unwrap_or_default()
    })
}

/// Append each journal chunk to `messages` when the journal extends exactly
/// them; otherwise leave them untouched. A torn last line — a crash mid-append
/// — ends the replay at the last complete chunk.
fn replay_journal(path: &Path, messages: &mut Vec<Message>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let mut lines = text.lines();
    let Some(head) = lines
        .next()
        .and_then(|line| serde_json::from_str::<JournalHead>(line).ok())
    else {
        return;
    };
    if head.base != messages.len() || head.anchor != journal_anchor(messages) {
        return;
    }
    for line in lines {
        let Ok(chunk) = serde_json::from_str::<JournalChunk>(line) else {
            break;
        };
        messages.extend(chunk.messages);
    }
}

/// Refuse to write a session file [`read_session_file_text`] would refuse to
/// load, so the loadable file it would replace stays. `way_out` ends the error
/// with what the user can do, where there is something.
fn ensure_loadable(json: &str, path: &Path, unix_style_paths: bool, way_out: &str) -> Result<()> {
    anyhow::ensure!(
        json.len() as u64 <= MAX_SESSION_FILE_BYTES,
        "session file {} would be over the {:.1} MiB limit{way_out}",
        hrdr_tools::display_path(path, unix_style_paths),
        MAX_SESSION_FILE_BYTES as f64 / (1024.0 * 1024.0),
    );
    Ok(())
}

/// Read a `.json` or `.json.zst` session file into a string, enforcing
/// [`MAX_SESSION_FILE_BYTES`] on both metadata length and decoded bytes.
pub(crate) fn read_session_file_text(path: &Path, unix_style_paths: bool) -> Result<String> {
    let f = std::fs::File::open(path).with_context(|| {
        format!(
            "opening {}",
            hrdr_tools::display_path(path, unix_style_paths)
        )
    })?;
    let len = f
        .metadata()
        .with_context(|| {
            format!(
                "reading metadata for {}",
                hrdr_tools::display_path(path, unix_style_paths)
            )
        })?
        .len();
    // A `.json.zst` file is zstd-compressed (retention compressed an idle
    // session); decode it through the same output cap. The limit for a
    // plaintext file is on its own length; for a compressed one it is on the
    // *decompressed* bytes (a small archive can expand past the cap), so both
    // paths read through `take(limit + 1)` and check the resulting length.
    let is_compressed = path.extension().and_then(|e| e.to_str()) == Some("zst");
    let mut data = String::new();
    if is_compressed {
        let dec = zstd::stream::read::Decoder::new(f).with_context(|| {
            format!(
                "opening zstd stream for {}",
                hrdr_tools::display_path(path, unix_style_paths)
            )
        })?;
        dec.take(MAX_SESSION_FILE_BYTES + 1)
            .read_to_string(&mut data)
            .with_context(|| {
                format!(
                    "decompressing {}",
                    hrdr_tools::display_path(path, unix_style_paths)
                )
            })?;
    } else {
        if len > MAX_SESSION_FILE_BYTES {
            anyhow::bail!(
                "session file {} is {:.1} MiB, exceeds the {:.1} MiB limit",
                hrdr_tools::display_path(path, unix_style_paths),
                len as f64 / (1024.0 * 1024.0),
                MAX_SESSION_FILE_BYTES as f64 / (1024.0 * 1024.0),
            );
        }
        data.reserve(1024.min(len as usize));
        // Read through a limit so a file that grew between metadata and read
        // cannot OOM the process.
        f.take(MAX_SESSION_FILE_BYTES + 1)
            .read_to_string(&mut data)
            .with_context(|| {
                format!(
                    "reading {}",
                    hrdr_tools::display_path(path, unix_style_paths)
                )
            })?;
    }
    // Reject the data if more bytes were present than allowed (take()
    // silently truncates past the limit, so we must check).
    if data.len() as u64 > MAX_SESSION_FILE_BYTES {
        anyhow::bail!(
            "session file {} exceeds the {:.1} MiB limit",
            hrdr_tools::display_path(path, unix_style_paths),
            MAX_SESSION_FILE_BYTES as f64 / (1024.0 * 1024.0),
        );
    }
    Ok(data)
}

impl Session {
    /// Append one tool round's new `messages` to the session's journal, the
    /// cheap per-round write: the full `.json` is rewritten only by
    /// [`Self::save`], at turn end, which also drops the journal.
    ///
    /// `base` and `base_anchor` describe the `.json` as it stands on disk — its
    /// message count and [`journal_anchor`] of its history. With `fresh` the
    /// journal is started over for that base; otherwise the chunk is appended to
    /// the journal already open for it, and a missing journal is an error (the
    /// caller falls back to a full save).
    pub fn append_journal(
        cwd: &str,
        id: &str,
        base: usize,
        base_anchor: &str,
        fresh: bool,
        messages: &[Message],
        unix_style_paths: bool,
    ) -> Result<()> {
        Self::append_journal_in(
            &SessionStore::at_default(),
            cwd,
            id,
            base,
            base_anchor,
            fresh,
            messages,
            unix_style_paths,
        )
    }

    /// [`Self::append_journal`] in `store`'s layout.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors `append_journal` with the store it writes under"
    )]
    pub fn append_journal_in(
        store: &SessionStore,
        cwd: &str,
        id: &str,
        base: usize,
        base_anchor: &str,
        fresh: bool,
        messages: &[Message],
        unix_style_paths: bool,
    ) -> Result<()> {
        let path = store.journal(cwd, id);
        let mut out = String::new();
        if fresh {
            out.push_str(&serde_json::to_string(&JournalHead {
                base,
                anchor: base_anchor.to_string(),
            })?);
            out.push('\n');
        }
        out.push_str(&serde_json::to_string(&JournalChunk {
            messages: messages.to_vec(),
        })?);
        out.push('\n');
        let mut opts = hrdr_llm::owner_only_options();
        if fresh {
            opts.write(true).create(true).truncate(true);
        } else {
            opts.append(true);
        }
        let shown = || hrdr_tools::display_path(&path, unix_style_paths);
        let mut f = opts
            .open(&path)
            .with_context(|| format!("opening {}", shown()))?;
        f.write_all(out.as_bytes())
            .and_then(|()| f.sync_data())
            .with_context(|| format!("writing {}", shown()))?;
        Ok(())
    }

    /// Save as `<cwd-slug>/<id>.json` (the cwd comes from `self.cwd`); returns
    /// the written path.
    pub fn save(&self, id: &str, unix_style_paths: bool) -> Result<PathBuf> {
        self.save_in(&SessionStore::at_default(), id, unix_style_paths)
    }

    /// [`Self::save`] in `store`'s layout, returning the written path.
    pub fn save_in(
        &self,
        store: &SessionStore,
        id: &str,
        unix_style_paths: bool,
    ) -> Result<PathBuf> {
        let dir = store.ensure_cwd_dir(&self.state.cwd).with_context(|| {
            format!(
                "creating the session directory for {}",
                hrdr_tools::display_path(Path::new(&self.state.cwd), unix_style_paths)
            )
        })?;
        let path = store.session_json(&self.state.cwd, id);
        // Autosave rebuilds a fresh `Session` per write; keep the original
        // creation time from the file being overwritten — from the in-process
        // cache when known (see `created_cache`), so this doesn't cost a
        // read + parse of the previous file on every save. A cache miss (the
        // first save this process makes to this path) falls back to reading
        // it once, exactly as before, and remembers the result.
        let cached = created_cache()
            .lock()
            .ok()
            .and_then(|c| c.get(&path).copied());
        let created = match cached {
            Some(c) => c,
            None => {
                let c = Self::load_path(&path, unix_style_paths)
                    .map_or(self.created, |prev| prev.created);
                if let Ok(mut cache) = created_cache().lock() {
                    cache.entry(path.clone()).or_insert(c);
                }
                c
            }
        };
        // Compact, not pretty: a real session reaches multiple MB (full message
        // history + transcript with tool results), and this is rewritten on every
        // tool round — pretty-printing spends ~15-30% more bytes and serialize CPU
        // per save for indentation no one reads (idle files are zstd-compressed by
        // retention anyway).
        // Attachment bytes go into the content-addressed store beside the file
        // BEFORE the file naming them lands, so a crash between the two leaves
        // blobs nothing references (collected by retention) rather than a session
        // referencing blobs that were never written.
        let attachments = crate::attachment_store::attachment_refs(&self.state.messages);
        // Both halves under the blob store's lock, so a peer's garbage collector
        // sees either no blob yet or the session that references it, never the
        // gap between (the guard lives to the end of this function, past the
        // `write_atomic` below). No attachments → no lock: that save adds
        // nothing to the collector's mark set, and it is the path taken on every
        // tool round. Contended → save anyway and fall back to the sweep's grace
        // window; see `lock_blob_store`.
        let _blob_lock = (!attachments.is_empty())
            .then(|| crate::attachment_store::lock_blob_store(&dir).ok())
            .flatten();
        crate::attachment_store::write_blobs(
            &crate::attachment_store::blob_dir(&path),
            &self.state.messages,
            &attachments,
            unix_style_paths,
        )?;
        let json = serde_json::to_string(&self.body(created, attachments))
            .context("serializing session")?;
        // Only a session a user drives has `/compact`; a sub-agent's state goes
        // through `save_to_path`.
        ensure_loadable(
            &json,
            &path,
            unix_style_paths,
            "; run `/compact` to shrink it",
        )?;
        crate::write_atomic(&path, json.as_bytes()).with_context(|| {
            format!(
                "writing {}",
                hrdr_tools::display_path(&path, unix_style_paths)
            )
        })?;
        // If retention had compressed this session, the plaintext we just wrote
        // is now the live copy — drop the stale `<id>.json.zst` so the two don't
        // coexist (and so a listing/load never picks the outdated compressed one).
        let compressed = path.with_extension("json.zst");
        if compressed.exists() {
            let _ = std::fs::remove_file(&compressed);
        }
        // The journal this save supersedes. Failing to remove it is harmless —
        // its head no longer matches the history just written, so a load never
        // replays it — and the next fresh journal truncates it.
        let _ = std::fs::remove_file(journal_file(&dir, id));
        // The reservation lock (`.{id}.lock`) is NOT released here — that is
        // [`Reservation::drop`]'s job, and it is pid-guarded. Removing it here
        // by path would defeat the guard: a lock reaped as stale on a misjudged
        // (recycled) pid and reclaimed, then deleted by this unconditional
        // `remove_file`, would let two instances overwrite one another — the
        // two-window lost-update the reservation exists to prevent.
        // Two writes can land within the filesystem's mtime granularity
        // (Windows timestamps tick coarsely), and `meta_cache` trusts an
        // unchanged mtime — so a listing right after e.g. a rename could
        // serve the pre-rename entry. This process just changed the file:
        // drop its cached meta so the next listing re-reads it.
        if let Ok(mut cache) = meta_cache().lock() {
            cache.remove(&path);
        }
        Ok(path)
    }

    /// Write this session's state atomically to an explicit path (used for a
    /// sub-agent's own state file, a child artifact of its parent session — so
    /// no cwd-slug id scheme and no open-lock, unlike [`Self::save`]). Creates
    /// parent dirs. Preserves `created` across rewrites via the same
    /// created-cache [`Self::save`] uses.
    ///
    /// # Errors
    ///
    /// When the file or its attachment blobs cannot be written, or when the
    /// state is larger than [`MAX_SESSION_FILE_BYTES`]: such a file could never
    /// be loaded, so writing it is a failed save.
    pub fn save_to_path(&self, path: &Path, unix_style_paths: bool) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "creating {}",
                    hrdr_tools::display_path(parent, unix_style_paths)
                )
            })?;
        }
        // Keep the original creation time from any file being overwritten — from
        // the in-process cache when known (see `created_cache`), else one fallback
        // read. Mirrors `save`'s created-time preservation exactly.
        let cached = created_cache()
            .lock()
            .ok()
            .and_then(|c| c.get(path).copied());
        let created = match cached {
            Some(c) => c,
            None => {
                let c = Self::load_path(path, unix_style_paths)
                    .map_or(self.created, |prev| prev.created);
                if let Ok(mut cache) = created_cache().lock() {
                    cache.entry(path.to_path_buf()).or_insert(c);
                }
                c
            }
        };
        // Attachment blobs first, exactly as `save` does — a sub-agent's snapshot
        // gets its own `blobs/` beside it, and it really is reached from either
        // direction: a user typing into a focused sub-agent pane sends attachments
        // through `send_to_subagent`, and the main agent's own `task` /
        // `session_message` take an `attachments` argument, so a sub-agent's history
        // can hold them whoever sent them.
        let attachments = crate::attachment_store::attachment_refs(&self.state.messages);
        // Under the blob store's lock across both writes, on the same terms as
        // `save` — see the note there and on `lock_blob_store`.
        let _blob_lock = (!attachments.is_empty())
            .then(|| {
                crate::attachment_store::lock_blob_store(
                    path.parent().unwrap_or_else(|| Path::new(".")),
                )
                .ok()
            })
            .flatten();
        crate::attachment_store::write_blobs(
            &crate::attachment_store::blob_dir(path),
            &self.state.messages,
            &attachments,
            unix_style_paths,
        )?;
        // Compact, not pretty — see the note in `save`.
        let json = serde_json::to_string(&self.body(created, attachments))
            .context("serializing session")?;
        ensure_loadable(&json, path, unix_style_paths, "")?;
        crate::write_atomic(path, json.as_bytes()).with_context(|| {
            format!(
                "writing {}",
                hrdr_tools::display_path(path, unix_style_paths)
            )
        })?;
        Ok(())
    }

    /// Load `<cwd-slug>/<id>.json`; if that doesn't exist, try the compressed
    /// `<cwd-slug>/<id>.json.zst` (retention may have compressed an idle session).
    pub fn load(cwd: &str, id: &str, unix_style_paths: bool) -> Result<Session> {
        Self::load_in(&SessionStore::at_default(), cwd, id, unix_style_paths)
    }

    /// [`Self::load`] in `store`'s layout.
    pub fn load_in(
        store: &SessionStore,
        cwd: &str,
        id: &str,
        unix_style_paths: bool,
    ) -> Result<Session> {
        let stem = sanitize_name(id);
        let dir = store.cwd_dir(cwd);
        let json = dir.join(format!("{}.json", stem));
        let zst = dir.join(format!("{}.json.zst", stem));
        if json.exists() {
            Self::load_path(&json, unix_style_paths)
        } else {
            Self::load_path(&zst, unix_style_paths)
        }
    }

    /// Load a session directly from a file path. The file id isn't stored in the
    /// file — it *is* the file name — so it's filled in here.
    ///
    /// Returns an error when the file exceeds [`MAX_SESSION_FILE_BYTES`].
    ///
    /// Safety: opens the file once and reads through the opened handle to
    /// eliminate the TOCTOU race between stat and open. The limit is enforced
    /// on the metadata length *and* on the bytes actually read (in case the
    /// file grew between the checks).
    pub fn load_path(path: &Path, unix_style_paths: bool) -> Result<Session> {
        let (session, _) = Self::load_path_inner(path, unix_style_paths, None)?;
        Ok(session)
    }

    /// Load a session tail-first: when an uncompressed sibling `<id>.jsonl`
    /// exists, decode only the newest `target_turns` turns synchronously and
    /// return a [`BackfillSpec`] for the skipped older prefix (`None` when the
    /// whole transcript was loaded, or when reading a `.jsonl.zst`).
    pub fn load_path_tail_first(
        path: &Path,
        unix_style_paths: bool,
        target_turns: usize,
    ) -> Result<(Session, Option<BackfillSpec>)> {
        Self::load_path_inner(path, unix_style_paths, Some(target_turns))
    }

    fn load_path_inner(
        path: &Path,
        unix_style_paths: bool,
        tail_turns: Option<usize>,
    ) -> Result<(Session, Option<BackfillSpec>)> {
        let mut session = Self::parse_path(path, unix_style_paths)?;
        let mut backfill = None;
        // The transcript is not in the `.json` (see `SessionState::transcript`):
        // it is rebuilt from the sibling `<id>.jsonl` — the append-only fold of
        // the agent's event stream — through the SAME reducer the live path uses,
        // so a resumed transcript renders identically. `with_file_name` gives the
        // sibling regardless of `.json` vs `.json.zst`.
        //
        // The jsonl also carries the session's spend (`Record::Cost`), written at
        // every call rather than at a save, so a total the snapshot missed — a
        // process that died between saves — comes back with the history.
        if let Some(stem) = session.state.id.as_deref() {
            let jsonl = path.with_file_name(format!("{stem}.jsonl"));
            if let Some(resolved) = crate::transcript_log::resolve_transcript_path(&jsonl) {
                let cost = if let Some(target_turns) = tail_turns
                    && resolved == jsonl
                    && let Ok(tail) =
                        crate::transcript_log::read_transcript_tail(&resolved, target_turns)
                {
                    session.state.transcript = tail.entries;
                    if tail.prefix_end_offset > 0 {
                        backfill = Some(BackfillSpec {
                            path: resolved,
                            end_offset: tail.prefix_end_offset,
                        });
                    }
                    tail.cost
                } else {
                    let (transcript, cost) =
                        crate::transcript_log::read_transcript_with_cost(&resolved);
                    session.state.transcript = transcript;
                    cost
                };
                if let Some(cost) = cost {
                    crate::transcript_log::apply_to(cost, &mut session.state.usage);
                }
            }
            // The rounds committed since the last full save (see
            // `append_journal`), when the journal extends exactly this file.
            replay_journal(
                &path.with_file_name(format!("{stem}.rounds")),
                &mut session.state.messages,
            );
        }
        // Put the attachment bytes back on the messages that reference them,
        // verifying each blob against the digest the file recorded. Anything that
        // does not come back is dropped and REPORTED — never silently — because
        // the message text still names it (see `resolve_attachments`).
        let refs = std::mem::take(&mut session.state.attachment_refs);
        if !refs.is_empty() {
            session.state.attachment_losses = crate::attachment_store::resolve_attachments(
                &crate::attachment_store::blob_dir(path),
                &refs,
                &mut session.state.messages,
            );
        }
        // A load always knows the true `created` for this path — remember it,
        // so a later `save` (an autosave, a rename, …) doesn't have to re-read
        // the file just to preserve it.
        if let Ok(mut cache) = created_cache().lock() {
            cache.insert(path.to_path_buf(), session.created);
        }
        Ok((session, backfill))
    }

    /// Read and parse a session file, and nothing more: no transcript fold, and
    /// attachment references left AS references, in
    /// [`SessionState::attachment_refs`].
    ///
    /// [`Self::load_path`] is this plus the resolution steps. The blob GC
    /// (`sweep_dir`) wants the unresolved form on its own — its mark phase only
    /// needs to know which digests are still spoken for, and resolving would pull
    /// every attachment in every surviving session into memory to learn it.
    fn parse_path(path: &Path, unix_style_paths: bool) -> Result<Session> {
        let data = read_session_file_text(path, unix_style_paths)?;
        let mut session: Session = serde_json::from_str(&data).with_context(|| {
            format!(
                "parsing {}",
                hrdr_tools::display_path(path, unix_style_paths)
            )
        })?;
        session.state.id = session_id_from_path(path);
        // A session file written before runs stored session-relative paths
        // carries them absolutely: migrate here, where the session's own
        // directory is known.
        let session_dir = path.parent().unwrap_or_else(|| Path::new("."));
        session.state.migrate_legacy_run_paths(session_dir);
        Ok(session)
    }

    /// Open a session for **exclusive** editing: acquire its open-lock *first*
    /// (so we never read a session another live window owns), then load it.
    ///
    /// On success returns the session paired with the [`SessionLock`] the caller
    /// must hold for as long as the session stays active — dropping the guard
    /// releases the lock. On [`OpenError::Busy`] the file is **not** loaded. A
    /// load error after the lock was taken releases it before returning.
    ///
    /// This is the ownership-taking counterpart to [`Self::load_path`], which
    /// stays lock-free for listing, preview and tests.
    pub fn open_path(
        path: &Path,
        unix_style_paths: bool,
    ) -> Result<(Session, SessionLock), OpenError> {
        Self::open_path_in(&SessionStore::at_default(), path, unix_style_paths)
    }

    /// [`Self::open_path`] in `store`'s layout.
    ///
    /// # Errors
    ///
    /// As [`Self::open_path`]: [`OpenError::Busy`] when the open-lock is held,
    /// [`OpenError::Load`] when the file cannot be loaded or sits in a stale
    /// folder for its cwd.
    pub fn open_path_in(
        store: &SessionStore,
        path: &Path,
        unix_style_paths: bool,
    ) -> Result<(Session, SessionLock), OpenError> {
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let id = session_id_from_path(path).unwrap_or_else(|| "session".to_string());
        let lock = acquire_existing_open_lock(dir, &id)
            .map_err(|SessionBusy { pid, started }| OpenError::Busy { pid, started })?;
        match Self::load_path(path, unix_style_paths)
            .and_then(|session| refuse_stale_folder(store, session, path, unix_style_paths))
        {
            Ok(session) => Ok((session, lock)),
            Err(e) => {
                drop(lock); // release the lock we just took before surfacing the error
                Err(OpenError::Load(e))
            }
        }
    }

    /// Tail-first counterpart to [`Self::open_path`]: acquires the session's
    /// open-lock first, then loads the session via [`Self::load_path_tail_first`].
    pub fn open_path_tail_first(
        path: &Path,
        unix_style_paths: bool,
        target_turns: usize,
    ) -> Result<(Session, SessionLock, Option<BackfillSpec>), OpenError> {
        Self::open_path_tail_first_in(
            &SessionStore::at_default(),
            path,
            unix_style_paths,
            target_turns,
        )
    }

    /// [`Self::open_path_tail_first`] in `store`'s layout.
    ///
    /// # Errors
    ///
    /// As [`Self::open_path_in`].
    pub fn open_path_tail_first_in(
        store: &SessionStore,
        path: &Path,
        unix_style_paths: bool,
        target_turns: usize,
    ) -> Result<(Session, SessionLock, Option<BackfillSpec>), OpenError> {
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let id = session_id_from_path(path).unwrap_or_else(|| "session".to_string());
        let lock = acquire_existing_open_lock(dir, &id)
            .map_err(|SessionBusy { pid, started }| OpenError::Busy { pid, started })?;
        match Self::load_path_tail_first(path, unix_style_paths, target_turns).and_then(
            |(session, backfill)| {
                Ok((
                    refuse_stale_folder(store, session, path, unix_style_paths)?,
                    backfill,
                ))
            },
        ) {
            Ok((session, backfill)) => Ok((session, lock, backfill)),
            Err(e) => {
                drop(lock);
                Err(OpenError::Load(e))
            }
        }
    }

    /// [`Self::open_path`] keyed by `cwd` + `id` (the locked counterpart to
    /// [`Self::load`]).
    pub fn open(
        cwd: &str,
        id: &str,
        unix_style_paths: bool,
    ) -> Result<(Session, SessionLock), OpenError> {
        Self::open_in(&SessionStore::at_default(), cwd, id, unix_style_paths)
    }

    /// [`Self::open`] in `store`'s layout.
    ///
    /// # Errors
    ///
    /// As [`Self::open_path_in`].
    pub fn open_in(
        store: &SessionStore,
        cwd: &str,
        id: &str,
        unix_style_paths: bool,
    ) -> Result<(Session, SessionLock), OpenError> {
        Self::open_path_in(store, &store.session_json(cwd, id), unix_style_paths)
    }

    /// Open a **copy** of the session at `source_path` as a fresh, independently
    /// owned session under `cwd` — the escape hatch when the source is held open
    /// by another live instance (an [`OpenError::Busy`]) and can't be resumed
    /// directly.
    ///
    /// The source is read with the **unlocked** [`Self::load_path`]: reading is
    /// safe because writes are atomic (a whole old-or-new file is always seen),
    /// and deliberately *not* taking the source's open-lock is the whole point —
    /// the other instance holds it, and the fork must not disturb it. The source
    /// file and its `.{id}.open.lock` are left entirely untouched.
    ///
    /// The copy is renamed `"{orig} (fork)"` (falling back to a plain base when
    /// the source has no name), its `named_by_user` pin is cleared so the fork
    /// starts auto-named, it is given a fresh collision-free id, and it is
    /// persisted via the ordinary new-session save path ([`crate::save_session`])
    /// — so it lands with BOTH its file written AND its own `.{id}.open.lock`
    /// held. The returned [`SessionLock`] is exactly the guard a first save mints;
    /// the caller holds it for as long as the fork stays active.
    ///
    /// The source's display transcript (its sibling `<id>.jsonl`) is copied to the
    /// fork's jsonl too, so the copy opens with the same conversation on screen.
    ///
    /// Returns `(new_id, forked_session, fork_lock)`.
    pub fn fork(
        cwd: &str,
        source_path: &Path,
        unix_style_paths: bool,
    ) -> Result<(String, Session, SessionLock)> {
        Self::fork_in(
            &SessionStore::at_default(),
            cwd,
            source_path,
            unix_style_paths,
        )
    }

    /// [`Self::fork`] in `store`'s layout: the copy is filed under `cwd` in
    /// `store`.
    ///
    /// # Errors
    ///
    /// Returns an error when the source cannot be read, has no user message to
    /// persist, cannot be saved, or its open-lock cannot be taken.
    pub fn fork_in(
        store: &SessionStore,
        cwd: &str,
        source_path: &Path,
        unix_style_paths: bool,
    ) -> Result<(String, Session, SessionLock)> {
        // Read the source's current on-disk snapshot WITHOUT taking its lock.
        let mut state = Self::load_path(source_path, unix_style_paths)
            .with_context(|| {
                format!(
                    "reading {}",
                    hrdr_tools::display_path(source_path, unix_style_paths)
                )
            })?
            .state;
        // Derive a fork name from the source's, falling back to a sensible base.
        let base = state.name.trim();
        let base = if base.is_empty() {
            crate::session_name_from(&state.messages)
                .unwrap_or_else(|| crate::default_session_name(cwd))
        } else {
            base.to_string()
        };
        // Force the new-session save path to mint a fresh id + open-lock, and file
        // the copy under this window's cwd.
        state.name = format!("{base} (fork)");
        // A fork starts auto-named (owner decision): it does not inherit the
        // source's `named_by_user` pin, so `session_rename` can rename it.
        state.named_by_user = false;
        state.id = None;
        // A fork is a new conversation on the hub too: its own id from here on.
        state.hub_id = None;
        state.cwd = cwd.to_string();
        // A fork copies a live busy session's snapshot; it is a fresh copy, not
        // a crashed/restarted process, so clear in-flight restart markers before
        // saving. A repeating watch stays listed: the copied history says that it
        // listens, and the copy is told that it does not listen here.
        state.turn_in_progress = false;
        state.failed_turn = None;
        state.active_background_tasks.retain(|t| t.repeat.is_some());
        // A fork is a live session of its own: whatever the source's last exit
        // looked like, the copy has not shut down.
        state.clean_shutdown = false;
        // The fork gets a NEW session id, and with it a new sub-agent dir: the
        // pointers copied from the source name transcripts under the source's
        // dir, and the fork's own runs live in a dir of their own. Copying them
        // would leave the fork holding pointers to runs that are not its own.
        state.subagent_runs.clear();
        // A fork must never reattach to the parent's remote ACP session.
        state.acp_session = None;
        let outcome = save_session_in(store, &state, unix_style_paths)?
            .context("forked session had no user message to persist")?;
        let lock = outcome
            .open_lock
            .context("could not acquire the forked session's open-lock")?;
        // Carry the source's display transcript over: the fork keeps the
        // conversation's display fold, without which the copy opens with an
        // empty pane. Best-effort — a failed copy must not fail the fork, and a
        // source with no jsonl keeps an empty fork transcript as before.
        if let Some(source_id) = session_id_from_path(source_path) {
            let source_jsonl = source_path.with_file_name(format!("{source_id}.jsonl"));
            if let Some(resolved) = crate::transcript_log::resolve_transcript_path(&source_jsonl) {
                let is_zst = resolved.extension().and_then(|e| e.to_str()) == Some("zst");
                let fork_name = if is_zst {
                    format!("{}.jsonl.zst", outcome.id)
                } else {
                    format!("{}.jsonl", outcome.id)
                };
                let fork_jsonl = store
                    .session_json(cwd, &outcome.id)
                    .with_file_name(fork_name);
                let _ = std::fs::copy(&resolved, &fork_jsonl);
            }
        }
        // Reload so the returned session reflects exactly what was written
        // (persisted transcript, id stamped from the filename).
        let session = Self::load_path(&store.session_json(cwd, &outcome.id), unix_style_paths)
            .with_context(|| format!("reloading forked session {}", outcome.id))?;
        Ok((outcome.id, session, lock))
    }
}

/// Resolve a `/resume` argument to `(id, Session)`. Looks in `cwd`'s directory
/// first (by file id), then scans every directory — preferring the current
/// `cwd` — matching the file id or the display `name` (case-insensitive, e.g.
/// after `/rename`).
pub fn resolve_session(cwd: &str, arg: &str, unix_style_paths: bool) -> Option<(String, Session)> {
    resolve_session_in(&SessionStore::at_default(), cwd, arg, unix_style_paths)
}

/// [`resolve_session`] in `store`'s layout.
pub fn resolve_session_in(
    store: &SessionStore,
    cwd: &str,
    arg: &str,
    unix_style_paths: bool,
) -> Option<(String, Session)> {
    let id = sanitize_name(arg);
    if let Ok(s) = Session::load_in(store, cwd, &id, unix_style_paths) {
        return Some((id, s));
    }
    let cur = normalize_cwd(cwd, cfg!(windows));
    let mut metas = list_sessions_in(store, unix_style_paths);
    // Stable sort keeps newest-first ordering within each group; current cwd
    // (key `false`) sorts ahead of the rest.
    metas.sort_by_key(|m| normalize_cwd(&m.cwd, cfg!(windows)) != cur);
    let arg = arg.trim();
    metas
        .into_iter()
        .find(|m| m.name.eq_ignore_ascii_case(arg) || m.id.eq_ignore_ascii_case(arg))
        .and_then(|m| {
            Session::load_path(&m.path, unix_style_paths)
                .ok()
                .map(|s| (m.id, s))
        })
}

/// In-process cache of each session file's [`SessionMeta`], keyed by its
/// absolute path and guarded by the file's mtime.
///
/// [`list_sessions`] is called from `arg_completions` for `/resume`, which
/// runs on every keystroke while that argument is being typed — and a full
/// [`Session::load_path`] deserializes the WHOLE session (message history and
/// transcript included) just to read three metadata fields. Checking a file's
/// mtime is a cheap stat; a file whose mtime hasn't moved since it was last
/// read need not be re-read (or re-parsed) at all.
fn meta_cache() -> &'static Mutex<HashMap<PathBuf, (SystemTime, SessionMeta)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (SystemTime, SessionMeta)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Collect session files from one directory into `out`.
fn collect_sessions(dir: &Path, out: &mut Vec<SessionMeta>, unix_style_paths: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // A session lives as `<id>.json` or, once retention compressed it, as
        // `<id>.json.zst`. Skip anything else (lock files, the `subagents/` dir).
        let is_session = path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.ends_with(".json") || n.ends_with(".json.zst"));
        if !is_session {
            continue;
        }
        let mtime = entry.metadata().ok().and_then(|m| m.modified().ok());
        if let Some(mtime) = mtime {
            let cached = meta_cache()
                .lock()
                .ok()
                .and_then(|c| c.get(&path).cloned())
                .filter(|(cached_mtime, _)| *cached_mtime == mtime);
            if let Some((_, meta)) = cached {
                out.push(meta);
                continue;
            }
        }
        // Listing metadata must not resolve transcript sidecars or attachment blobs.
        match SessionMeta::read_path(&path, unix_style_paths) {
            Ok(meta) => {
                if let (Some(mtime), Ok(mut cache)) = (mtime, meta_cache().lock()) {
                    cache.insert(path, (mtime, meta.clone()));
                }
                out.push(meta);
            }
            Err(err) => {
                // A session file that could not be parsed is still listed
                // (as an error row) so the `/resume` picker and `/doctor`
                // can report it, rather than silently disappearing.
                let ts = mtime
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                out.push(SessionMeta {
                    id: session_id_from_path(&path).unwrap_or_default(),
                    name: String::new(),
                    cwd: String::new(),
                    updated: ts,
                    model: None,
                    path: path.clone(),
                    error: Some(format!("{err:#}")),
                });
            }
        }
    }
}

/// List saved sessions across every working directory, newest first. A session
/// outside the folder its cwd keys to (`in_its_session_dir`) is left out; a
/// file that could not be parsed has no cwd to check and is still listed, as an
/// error row.
pub fn list_sessions(unix_style_paths: bool) -> Vec<SessionMeta> {
    list_sessions_in(&SessionStore::at_default(), unix_style_paths)
}

/// [`list_sessions`] in `store`'s layout: every saved session under `store`'s
/// root, newest first.
pub fn list_sessions_in(store: &SessionStore, unix_style_paths: bool) -> Vec<SessionMeta> {
    let base = store.root();
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_sessions(&path, &mut out, unix_style_paths);
            }
        }
    }
    // One lookup per distinct cwd (the `/resume` picker lists on every
    // keystroke; the lookup reads a folder and its marker).
    let mut expected_dirs: HashMap<String, PathBuf> = HashMap::new();
    out.retain(|m| {
        if m.error.is_some() {
            return true;
        }
        let expected = expected_dirs
            .entry(m.cwd.clone())
            .or_insert_with(|| store.cwd_dir_lookup(&m.cwd));
        m.path.parent() == Some(expected.as_path())
    });
    out.sort_by_key(|m| std::cmp::Reverse(m.updated));
    out
}

// ── save_session: persistence shared by the frontends ─────────────────────────

/// The result of a session-id mint: the session's file id, whether this call was
/// the one that first assigned it (so the frontend can notify once), the
/// open-lock the frontend must hold for the session's lifetime, and — on a
/// first mint — the reservation that must stay alive until the first write
/// lands (its drop removes the `.id.lock` that keeps a second instance from
/// minting the same id).
pub struct SaveOutcome {
    pub id: String,
    pub first_save: bool,
    /// The freshly-minted session's open-lock, present only on `first_save`. The
    /// frontend must hold it for as long as the session is active (see
    /// [`crate::SessionLock`]) so another instance's auto-resume can't adopt this
    /// brand-new session and collide. `None` on every subsequent save, and on the
    /// (near-impossible) case that the minted id's open-lock was already held.
    pub open_lock: Option<crate::SessionLock>,
    /// The id-reservation guard, present only on a first mint. The caller must
    /// hold it until the first write attempt ends: its drop removes the
    /// `.id.lock` a failed first write would otherwise leave behind until it
    /// aged out as stale.
    pub reservation: Option<crate::Reservation>,
}

/// Claim a session's file id without writing anything: derive a collision-free
/// id from the state's cwd+name (see [`crate::unique_session_id`]), take its
/// open-lock, and reserve it against a second instance minting the same id
/// before the first write lands. `Ok(None)` when there's nothing worth saving
/// yet (no user message).
///
/// This is the synchronous, cheap half of [`save_session`] — the part a
/// frontend needs *before* the write can go off-thread: the id, the open-lock
/// to hold, and the reservation to keep alive until the write completes. The
/// write itself (`Session::save`) can then run on a background task without the
/// UI thread waiting on the disk.
pub fn mint_session(state: &SessionState) -> anyhow::Result<Option<SaveOutcome>> {
    mint_session_in(&SessionStore::at_default(), state)
}

/// [`mint_session`] in `store`'s layout: the id is minted and reserved under
/// `store`'s root.
///
/// # Errors
///
/// Returns an error when the id reservation cannot be claimed.
pub fn mint_session_in(
    store: &SessionStore,
    state: &SessionState,
) -> anyhow::Result<Option<SaveOutcome>> {
    if !state.is_saveable() {
        return Ok(None);
    }
    if let Some(id) = &state.id {
        return Ok(Some(SaveOutcome {
            id: id.clone(),
            first_save: false,
            open_lock: None,
            reservation: None,
        }));
    }
    let (id, reservation) = unique_session_id_in(store, &state.cwd, &state.name);
    // Take the per-session open-lock for the freshly-minted id, keyed by the
    // same directory the file lands in. `.ok()` degrades gracefully: the
    // brand-new id is unique, so a live open-lock for it is near-impossible;
    // if the acquire somehow can't take it we still save (just without the
    // extra guard) rather than erroring the user's first turn.
    let lock = acquire_session_lock_in(store, &state.cwd, &id).ok();
    Ok(Some(SaveOutcome {
        id,
        first_save: true,
        open_lock: lock,
        reservation: Some(reservation),
    }))
}

/// Persist a conversation as a session. Returns `Ok(None)` when there's nothing
/// worth saving yet (no user message); filesystem failures are returned so a
/// frontend never claims an unsaved conversation is durable.
///
/// `state` is the frontend's whole session state, written as-is apart from the
/// ephemeral session-chrome notices ([`SessionState::persisted`]). The file id
/// comes from `state.id` when the session already has one, otherwise a fresh
/// collision-free id is derived from its name (see [`crate::unique_session_id`])
/// and reported back as `first_save`.
pub fn save_session(
    state: &SessionState,
    unix_style_paths: bool,
) -> anyhow::Result<Option<SaveOutcome>> {
    save_session_in(&SessionStore::at_default(), state, unix_style_paths)
}

/// [`save_session`] in `store`'s layout.
///
/// # Errors
///
/// Returns an error when the id cannot be minted or the session file cannot be
/// written.
pub fn save_session_in(
    store: &SessionStore,
    state: &SessionState,
    unix_style_paths: bool,
) -> anyhow::Result<Option<SaveOutcome>> {
    let Some(outcome) = mint_session_in(store, state)? else {
        return Ok(None);
    };
    // `persisted` consumes the state; `save_session` only holds a reference
    // (this is the once-per-session first-save path, not the per-round one), so
    // clone here.
    Session::new(state.clone().persisted()).save_in(store, &outcome.id, unix_style_paths)?;
    // The reservation is dropped here, and its Drop is the SOLE release of the
    // reservation lock (`.{id}.lock`, distinct from the open-lock): it removes
    // the lock only while the file still names this process's pid. That
    // pid-guard is what keeps a lock reclaimed by a second instance alive past
    // the original holder's Drop — `Session::save` must NOT also delete it by
    // path. `open_lock` is NOT dropped — it is handed to the caller to hold.
    Ok(Some(SaveOutcome {
        reservation: None,
        ..outcome
    }))
}

#[cfg(test)]
mod tests;
