use std::collections::HashSet;
use std::path::{
    Path,
    PathBuf,
};
use std::time::SystemTime;

use crate::{
    DEFAULT_MODEL_REF,
    Entry,
    Message,
    ModelRef,
    ModelSpec,
};
use anyhow::Result;
use hrdr_tools::{
    Goal,
    RepeatSpec,
    TodoItem,
};
use serde::{
    Deserialize,
    Serialize,
};

use super::{
    Session,
    SessionNaming,
    SessionRelativePath,
};

/// Tool result text recorded for a tool call that was in flight when the
/// harness restarted, matching [`crate::AgentRegistry::open_tool_ends`]'s
/// `(this call never returned — …)` shape.
pub const RESTART_TOOL_RESULT: &str =
    "(this call never returned — the harness was restarted while it was running)";

/// How much of a dead background task's last log line the restart notice
/// carries: enough to say where the command got to, short enough that several
/// dead tasks do not bury the notice.
pub const LAST_LOG_MAX_CHARS: usize = 200;

/// How much of a waiting TODO's text the restart notice quotes, so a long item
/// does not bury the tasks it was waiting on.
const TODO_CONTENT_MAX_CHARS: usize = 80;

/// How many characters of a repeating watch's command a session file keeps,
/// before the cut marker.
const REPEATING_COMMAND_MAX_CHARS: usize = 2000;

/// Appended to a saved repeating watch command longer than
/// [`REPEATING_COMMAND_MAX_CHARS`]: both a visible mark in the text and what
/// the resume notice checks to warn against starting the cut text.
const REPEATING_COMMAND_CUT_MARKER: &str = "… [command shortened]";

/// Cap `command` for the session file without collapsing its line breaks
/// (`hrdr_tools::truncate_inline` would flatten them), marking a cut with
/// [`REPEATING_COMMAND_CUT_MARKER`].
fn cap_repeating_watch_command(command: &str) -> String {
    let mut chars = command.chars();
    let head: String = chars.by_ref().take(REPEATING_COMMAND_MAX_CHARS).collect();
    if chars.next().is_none() {
        head
    } else {
        format!("{head}{REPEATING_COMMAND_CUT_MARKER}")
    }
}

/// Cap the command a repeating watch is saved with for the session file, and
/// leave a native watch's id as it is.
fn cap_repeat(repeat: &RepeatSpec) -> RepeatSpec {
    match repeat {
        RepeatSpec::Command(command) => RepeatSpec::Command(cap_repeating_watch_command(command)),
        RepeatSpec::Watch(id) => RepeatSpec::Watch(id.clone()),
    }
}

/// Snapshot of an in-flight background task (a background command, sub-agent
/// task or detached tool call) captured when a session is saved, so a resume
/// after a harness restart can tell both the user and the model which background
/// work died with the old process and will never report back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedBackgroundTask {
    pub id: u64,
    pub kind: String,
    pub label: String,
    /// A background `shell` command's UX type
    /// ([`ShellCommandType`](hrdr_tools::ShellCommandType) spelling — `normal`,
    /// `watch`, `verify`). `None` for sub-agent entries, which have no
    /// command type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_type: Option<String>,
    /// The last non-empty line the task had logged at save time, capped at
    /// [`LAST_LOG_MAX_CHARS`] plus the truncator's ellipsis. `None` when it had
    /// logged nothing yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_log: Option<String>,
    /// What repeating watch the entry was, with a command capped at
    /// `REPEATING_COMMAND_MAX_CHARS` characters plus
    /// `REPEATING_COMMAND_CUT_MARKER` when longer, `None` for everything else.
    /// Such an entry is kept through a clean exit and always reported on
    /// resume: the conversation says that the watch is still listening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<RepeatSpec>,
}

impl PersistedBackgroundTask {
    /// Snapshot one live registry entry for the session file.
    pub fn from_task(task: &hrdr_tools::BackgroundTask) -> Self {
        use hrdr_tools::BackgroundKind;
        Self {
            id: task.id,
            kind: match task.kind {
                BackgroundKind::Task => "task",
                BackgroundKind::Command => "command",
                BackgroundKind::Tool => "tool",
                BackgroundKind::WatchRun { .. } => "watch_run",
            }
            .to_string(),
            label: task.label.clone(),
            command_type: matches!(task.kind, BackgroundKind::Command)
                .then(|| task.command_type.as_str().to_string()),
            last_log: task
                .log
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(|line| hrdr_tools::truncate_inline(line.trim(), LAST_LOG_MAX_CHARS)),
            repeat: task.repeat.as_ref().map(cap_repeat),
        }
    }
}

/// The durable pointer to one delegated sub-agent run: enough to find its
/// transcript again after the process is gone.
///
/// `(transcript_dir, transcript_stem)` is the identity on disk. The run's
/// `task#N`, its registry key and its `NNN-` transcript number are one id from
/// the session's counter ([`hrdr_tools::SessionIds`]), which a resume seeds above
/// every id the file carries, so a resumed session never reuses an old `task#N`
/// for a different run. The dir is half of the identity because the stem alone
/// is not unique: every session's runs live in a dir of their own, so two
/// sessions' first runs can share a stem and only the dir tells them apart.
///
/// Both stored locations are **session-relative**
/// ([`SessionRelativePath`]), never paths of the writing machine, so the same
/// session tree reads the same under another root (a hub's per-node state
/// directory): `transcript_dir` is relative to the owning session's directory
/// (the folder holding the session's file — `subagents/<session-id>`), and
/// `cwd` is relative to the owning session's [`SessionState::cwd`] (empty for
/// the session's own tree). Reading validates them again and resolves them
/// through the owning session, so a record cannot name a place outside it. A
/// file written before runs stored them this way carries them as absolute paths
/// and is migrated at the read by `SessionState::migrate_legacy_run_paths`.
///
/// The run's settled [`Session`] snapshot is the sibling `<transcript_stem>.json`
/// in [`Self::transcript_dir`]; the `.jsonl` beside it is the event trail
/// either way, so a run that crashed before settling still shows everything it
/// had emitted — see [`Self::load`], which folds the jsonl when there is no
/// snapshot. The snapshot is best-effort, not authoritative: retention may
/// compress or purge it, so a restore resolves the transcript from
/// `transcript_dir`/`transcript_stem` (`<stem>.json`, or `<stem>.json.zst` when
/// compressed) and reports it gone when nothing survives.
///
/// `effort`, `max_steps` and `context_window` are deliberately absent: they are
/// limits and display, not scope. A restored run re-derives them (or runs without
/// them) — none of them widens what the run may touch, unlike `read_only`,
/// `allowed_tools` and `sandbox`, which are its scope (see
/// `rebuild_restored_agent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSubagentRun {
    /// The `task#N` minted from the session's counter at spawn — also the
    /// run's `NNN-` transcript number. A resumed session mints above it, so it
    /// never names a different run there; a restored run is still addressed by
    /// the fresh id its restore mints, never by this one.
    pub spawn_bg_id: u64,
    pub label: String,
    /// The agent profile the run was spawned as, when its `task` call named
    /// one. Absent in files written before the field, and reads as `None` (the
    /// plain sub-agent).
    pub profile: Option<String>,
    /// The session's sub-agent dir the transcript lives in, relative to the
    /// owning session's directory — half of the run's durable identity, beside
    /// the stem.
    pub transcript_dir: SessionRelativePath,
    /// File stem of the run's transcript in [`Self::transcript_dir`]
    /// (`NNN-<slug>`).
    pub transcript_stem: String,
    /// The model the run was spawned on.
    pub model: ModelRef,
    /// The endpoint that model was resolved against.
    pub base_url: String,
    /// The working directory the run was scoped to, relative to the owning
    /// session's working directory (empty when it is the session's own tree).
    pub cwd: SessionRelativePath,
    /// Whether the run was spawned with the read-only tool set. Persisted as
    /// part of what the run was; a restore re-derives the rebuilt agent's
    /// capability from the active parent config and recorded sandbox as well,
    /// so a tampered `false` cannot widen past a read-only or jailed parent.
    pub read_only: bool,
    /// The exact allow-list the run was spawned with, when it had one —
    /// recorded so a resume can rebuild the run's scope or refuse to.
    pub allowed_tools: Option<Vec<String>>,
    /// The filesystem confinement its tools enforced, which a restore without a
    /// command-line sandbox flag rebuilds.
    pub sandbox: hrdr_tools::SandboxMode,
    /// Whether this is a run of the unmodified built-in `prisoner`, which stays
    /// jailed under every sandbox flag. Written at every spawn. Absent means the
    /// record predates the field, and a jailed one then counts as the built-in
    /// `prisoner`.
    pub builtin_prisoner: Option<bool>,
    /// The path style the run was spawned with, which a rebuilt run renders its
    /// paths in.
    pub unix_style_paths: bool,
    /// When the run finished (settled or cancelled). `None` while it is running
    /// or after a crash, which is what tells a resumed session the run was
    /// interrupted.
    pub finished_at: Option<SystemTime>,
    /// Whether `agent_release` explicitly released this run, ending its live
    /// state while leaving its transcript on disk. A resume skips a released
    /// run rather than restoring it into the panel; the transcript remains on
    /// disk. Absent in files written before the field, and reads as `false`.
    pub released: bool,
    /// Legacy absolute paths awaiting `SessionState::migrate_legacy_run_paths`;
    /// empty for anything read from a file written today. Never serialized as a
    /// field of its own: an unmigrated one is written back through
    /// `transcript_dir`/`cwd`, so a record that is read and saved without ever
    /// being migrated keeps the location it came with.
    pub legacy_paths: LegacyRunPaths,
}

/// The absolute locations a run record carried in a session file written
/// before runs stored them session-relative (the fields were `PathBuf`).
///
/// Set only by [`PersistedSubagentRun`]'s `Deserialize`; consumed by
/// `SessionState::migrate_legacy_run_paths`, which the session loader calls
/// where the session's directory is known. A file written today never sets
/// either field, and an unmigrated one is written back through the record's
/// `transcript_dir`/`cwd` rather than as a field of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyRunPaths {
    transcript_dir: Option<PathBuf>,
    cwd: Option<PathBuf>,
}

impl Default for PersistedSubagentRun {
    fn default() -> Self {
        Self {
            spawn_bg_id: 0,
            label: String::new(),
            profile: None,
            transcript_dir: SessionRelativePath::default(),
            transcript_stem: String::new(),
            model: DEFAULT_MODEL_REF.parse().expect("a valid default identity"),
            base_url: String::new(),
            cwd: SessionRelativePath::default(),
            read_only: false,
            allowed_tools: None,
            sandbox: hrdr_tools::SandboxMode::None,
            builtin_prisoner: None,
            unix_style_paths: true,
            finished_at: None,
            released: false,
            legacy_paths: LegacyRunPaths::default(),
        }
    }
}

impl PersistedSubagentRun {
    /// Whether [`Self::transcript_stem`] has the shape the writer mints
    /// (`child_transcript_id`): a zero-padded run number, a dash, then the
    /// non-empty label slug. The stem names one file in
    /// [`Self::transcript_dir`] — never a path — so a stored value that is not
    /// one plain component is refused before it is ever joined.
    pub fn has_valid_stem(&self) -> bool {
        transcript_stem_is_valid(&self.transcript_stem)
    }

    /// The directory this run's transcript lives in on this machine, under the
    /// owning session's directory `session_dir`.
    pub fn transcript_dir_in(&self, session_dir: &Path) -> PathBuf {
        self.transcript_dir.resolve(session_dir)
    }

    /// The working directory this run was scoped to, under the owning
    /// session's working directory `session_cwd`.
    pub fn resolve_cwd(&self, session_cwd: &Path) -> PathBuf {
        self.cwd.resolve(session_cwd)
    }

    /// Resolve this run's saved state file: `<transcript_dir>/<transcript_stem>.json`,
    /// or the `<…>.json.zst` retention compresses an idle one to, under the
    /// owning session's directory `session_dir`.
    ///
    /// Resolved from the dir + stem, never from anywhere else: a run whose
    /// snapshot was compressed (or whose jsonl outlived it) still resolves here
    /// as long as anything of it survives. A `transcript_stem` that is not one
    /// writer-minted file name (see [`Self::has_valid_stem`]) resolves to `None`
    /// without ever being joined into a path, and so does an empty
    /// `transcript_dir` — which would otherwise name the session's own
    /// directory, never a run's.
    pub fn resolve_transcript(&self, session_dir: &Path) -> Option<PathBuf> {
        if !self.has_valid_stem() || self.transcript_dir.is_empty() {
            return None;
        }
        let json = self
            .transcript_dir_in(session_dir)
            .join(format!("{}.json", self.transcript_stem));
        crate::transcript_log::resolve_transcript_path(&json)
    }

    /// Load the run's saved state — its messages and the jsonl-folded display
    /// transcript — through the same reader a resumed session uses, resolving
    /// `transcript_dir` under the owning session's directory `session_dir`.
    ///
    /// A run that crashed mid-run never wrote its `.json` (`RunSnapshot::save` in
    /// this crate saves only when the run settles), but its `.jsonl` is appended
    /// as the run goes. With no snapshot the transcript is folded straight from
    /// that, on default usage: nothing settled, so there are no counters to show.
    ///
    /// `Ok(None)` means the run's history is gone: no snapshot and no `.jsonl`
    /// (never written, or purged by retention), a snapshot whose folded
    /// transcript is empty with no `.jsonl` beside it, a `transcript_dir` that
    /// is empty (a run whose recorded locations could not be migrated, and
    /// whose stem would otherwise be joined into the session's own directory),
    /// or a `transcript_stem` that is not one writer-minted file name
    /// ([`Self::has_valid_stem`]), which is never joined into a path. An `Err`
    /// means a file is there and cannot be read. A restore treats gone and
    /// unreadable the same way: the row survives, its history does not.
    pub fn load(&self, session_dir: &Path, unix_style_paths: bool) -> Result<Option<Session>> {
        // A stem that is not one writer-shaped component names no run — never
        // join it into a path. An empty `transcript_dir` names no dir either:
        // joining there would look in the session's own directory.
        if !self.has_valid_stem() || self.transcript_dir.is_empty() {
            return Ok(None);
        }
        let jsonl = self
            .transcript_dir_in(session_dir)
            .join(format!("{}.jsonl", self.transcript_stem));
        if let Some(path) = self.resolve_transcript(session_dir) {
            let session = Session::load_path(&path, unix_style_paths)?;
            // The snapshot carries the counters; the history is the sibling jsonl
            // `load_path` folds. A snapshot with neither is a row that would open
            // onto an empty pane claiming a history — say it is gone instead.
            if session.state.transcript.is_empty()
                && crate::transcript_log::resolve_transcript_path(&jsonl).is_none()
            {
                return Ok(None);
            }
            return Ok(Some(session));
        }
        match crate::transcript_log::resolve_transcript_path(&jsonl) {
            Some(path) => {
                let transcript = crate::transcript_log::read_transcript(&path);
                if transcript.is_empty() {
                    return Ok(None);
                }
                Ok(Some(Session::new(SessionState {
                    transcript,
                    ..Default::default()
                })))
            }
            None => Ok(None),
        }
    }

    /// Consume [`Self::legacy_paths`] (see
    /// [`SessionState::migrate_legacy_run_paths`]).
    fn migrate_legacy_paths(
        &mut self,
        session_dir: &Path,
        session_cwd: &Path,
        session_id: Option<&str>,
    ) {
        let legacy = std::mem::take(&mut self.legacy_paths);
        if let Some(stored) = legacy.transcript_dir {
            self.transcript_dir = SessionRelativePath::relative_to(session_dir, &stored)
                .ok()
                .or_else(|| session_id.map(SessionRelativePath::subagent_dir))
                .unwrap_or_default();
        }
        if let Some(stored) = legacy.cwd {
            match SessionRelativePath::relative_to(session_cwd, &stored) {
                Ok(relative) => self.cwd = relative,
                Err(_) => {
                    // Cannot be named inside this session's tree: the run is
                    // not restorable here, and its recorded folder must not
                    // widen to the session's own tree.
                    self.transcript_dir = SessionRelativePath::default();
                    self.cwd = SessionRelativePath::default();
                }
            }
        }
    }
}

/// Reading a run record off disk, including the files written before the run's
/// locations were stored session-relative.
///
/// A session file is DATA (see [`SessionState`]'s `Deserialize`): a stored
/// location that is a plain relative path is validated as one, and an absolute
/// spelling — what every file written before the change carries — is held in
/// [`LegacyRunPaths`] for `SessionState::migrate_legacy_run_paths`, which
/// runs once the owning session's directory is known. Only a value that is
/// neither is refused.
impl<'de> Deserialize<'de> for PersistedSubagentRun {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        /// The on-disk shape, exactly as it appears in a session file, with the
        /// two locations as the strings they are stored as.
        #[derive(Deserialize)]
        struct Raw {
            spawn_bg_id: u64,
            label: String,
            #[serde(default)]
            profile: Option<String>,
            transcript_dir: String,
            transcript_stem: String,
            model: ModelRef,
            base_url: String,
            cwd: String,
            read_only: bool,
            allowed_tools: Option<Vec<String>>,
            sandbox: hrdr_tools::SandboxMode,
            #[serde(default)]
            builtin_prisoner: Option<bool>,
            unix_style_paths: bool,
            finished_at: Option<SystemTime>,
            #[serde(default)]
            released: bool,
        }

        let raw = Raw::deserialize(d)?;
        let (transcript_dir, legacy_transcript_dir) = stored_location(&raw.transcript_dir)?;
        let (cwd, legacy_cwd) = stored_location(&raw.cwd)?;
        Ok(PersistedSubagentRun {
            spawn_bg_id: raw.spawn_bg_id,
            label: raw.label,
            profile: raw.profile,
            transcript_dir,
            transcript_stem: raw.transcript_stem,
            model: raw.model,
            base_url: raw.base_url,
            cwd,
            read_only: raw.read_only,
            allowed_tools: raw.allowed_tools,
            sandbox: raw.sandbox,
            builtin_prisoner: raw.builtin_prisoner,
            unix_style_paths: raw.unix_style_paths,
            finished_at: raw.finished_at,
            released: raw.released,
            legacy_paths: LegacyRunPaths {
                transcript_dir: legacy_transcript_dir,
                cwd: legacy_cwd,
            },
        })
    }
}

/// Writing a run record back to a session file, in the field order the struct
/// declares.
///
/// A record read from a legacy file and saved without ever being migrated
/// (`SessionState::migrate_legacy_run_paths` not called) still writes its
/// location out: the legacy absolute string while one is held, the
/// session-relative form otherwise. Writing empty location strings instead
/// would drop the run's transcript on a rewrite.
impl Serialize for PersistedSubagentRun {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        /// The on-disk shape, exactly as it appears in a session file.
        #[derive(Serialize)]
        struct OnDisk<'a> {
            spawn_bg_id: u64,
            label: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            profile: &'a Option<String>,
            transcript_dir: StoredLocation<'a>,
            transcript_stem: &'a str,
            model: &'a ModelRef,
            base_url: &'a str,
            cwd: StoredLocation<'a>,
            read_only: bool,
            allowed_tools: &'a Option<Vec<String>>,
            sandbox: &'a hrdr_tools::SandboxMode,
            #[serde(skip_serializing_if = "Option::is_none")]
            builtin_prisoner: Option<bool>,
            unix_style_paths: bool,
            finished_at: &'a Option<SystemTime>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            released: bool,
        }

        OnDisk {
            spawn_bg_id: self.spawn_bg_id,
            label: &self.label,
            profile: &self.profile,
            transcript_dir: StoredLocation {
                relative: &self.transcript_dir,
                legacy: self.legacy_paths.transcript_dir.as_deref(),
            },
            transcript_stem: &self.transcript_stem,
            model: &self.model,
            base_url: &self.base_url,
            cwd: StoredLocation {
                relative: &self.cwd,
                legacy: self.legacy_paths.cwd.as_deref(),
            },
            read_only: self.read_only,
            allowed_tools: &self.allowed_tools,
            sandbox: &self.sandbox,
            builtin_prisoner: self.builtin_prisoner,
            unix_style_paths: self.unix_style_paths,
            finished_at: &self.finished_at,
            released: self.released,
        }
        .serialize(s)
    }
}

/// One run location as it goes into a session file: the legacy absolute string
/// while [`LegacyRunPaths`] still holds one, the session-relative form
/// otherwise.
struct StoredLocation<'a> {
    relative: &'a SessionRelativePath,
    legacy: Option<&'a Path>,
}

impl Serialize for StoredLocation<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.legacy {
            // Written back byte for byte: a legacy value was read from a
            // string, so it is one.
            Some(legacy) => match legacy.to_str() {
                Some(raw) => s.serialize_str(raw),
                None => Err(serde::ser::Error::custom(
                    "a legacy run location is the string it was read from",
                )),
            },
            None => self.relative.serialize(s),
        }
    }
}

/// One stored run location as a session file carries it: the session-relative
/// form written today, or the absolute path a file written before runs stored
/// them session-relative carries, held for the migration.
fn stored_location<E: serde::de::Error>(
    raw: &str,
) -> Result<(SessionRelativePath, Option<PathBuf>), E> {
    match SessionRelativePath::parse(raw) {
        Ok(relative) => Ok((relative, None)),
        Err(_) if is_legacy_absolute_path(raw) => {
            Ok((SessionRelativePath::default(), Some(PathBuf::from(raw))))
        }
        Err(e) => Err(E::custom(e)),
    }
}

/// Whether `raw` is an absolute path in the POSIX or Windows spelling —
/// `Path::is_absolute` is platform-specific, and a hub reads files written on
/// other platforms too.
fn is_legacy_absolute_path(raw: &str) -> bool {
    raw.starts_with('/')
        || raw.starts_with('\\')
        || (raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':')
}

/// Whether `stem` is a stem the writer mints (`child_transcript_id`): at least
/// three ASCII digits of the run number, a dash, then a non-empty label slug of
/// letters, digits or dashes. Anything else is refused rather than used as a
/// file name.
fn transcript_stem_is_valid(stem: &str) -> bool {
    let Some((id, slug)) = stem.split_once('-') else {
        return false;
    };
    id.len() >= 3
        && id.bytes().all(|b| b.is_ascii_digit())
        && !slug.is_empty()
        && slug.chars().all(|c| c.is_alphanumeric() || c == '-')
}

/// Persisted remote ACP session binding so a resumed `hrdr` session can
/// reattach to the same ACP server-side session via `session/resume` or
/// `session/load`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedAcpSession {
    pub provider: String,
    pub session_id: String,
    /// The session's last reported cumulative cost per currency
    /// (`usage_update.cost`), so a reattached session's first report charges
    /// only what it adds, not the spend already counted before the save.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub reported_cost: std::collections::BTreeMap<String, f64>,
}

/// The token counters the status bar shows, persisted so a resumed conversation
/// picks up where it left off instead of restarting from zero.
///
/// These belong to the **agent**, not to the session — every agent makes its own
/// calls, fills its own window, and costs its own money — so the type lives in
/// `hrdr-agent` ([`crate::AgentUsage`]) where a sub-agent's counters are
/// kept with no frontend attached. This alias is the name the session file and
/// the status bar know it by.
pub use crate::AgentUsage as SessionUsage;

/// Everything about **one agent's** conversation that outlives the process: what
/// the user saw, what the model saw, which endpoint/model it ran on, and the
/// counters its status bar reads.
///
/// This is the single in-memory state a frontend keeps *per agent* and the exact
/// payload a state file stores — [`Session`] wraps it with file metadata and
/// nothing else. Loading is an assignment; saving is a serialize. There is no
/// lossy rebuild step, and no parallel vectors to keep in sync.
///
/// Every Pane owns one, main and sub-agent alike: a delegated
/// sub-agent has a name, a model, a provider, a history and a token bill exactly
/// as the main agent does, and the only thing that made the main one special was
/// that it was the one the frontend happened to store.
///
/// `messages` and `todos` mirror state whose runtime owners are the `Agent` and
/// the todo tools respectively; [`SessionState::sync_from`] refreshes them
/// before a save.
#[derive(Debug, Clone, Serialize)]
pub struct SessionState {
    /// Human-friendly session name (the working directory's basename by
    /// default, or the first user turn under [`SessionNaming::Msg`]).
    #[serde(default)]
    pub name: String,
    /// Whether the user explicitly named this session (`/rename` or `/new <name>`)
    /// rather than letting it auto-derive from the directory or the first
    /// message. Retention's purge phase spares user-named sessions and only ever
    /// deletes auto-named ones. A pre-feature file has no key → `false` → treated
    /// as auto-named.
    #[serde(default)]
    pub named_by_user: bool,
    /// The run this state records was scoped to the read-only tool set. A
    /// resume re-applies a saved `true` (a session started read-only stays so,
    /// even when the resume omits the flag or passes `false`), and passing
    /// `read_only: true` on resume confines a previously writable session and
    /// persists that; a saved `false` never widens a resume whose config,
    /// profile or sandbox makes it read-only.
    #[serde(default)]
    pub read_only: bool,
    /// Whether this conversation was held in jail (read-only, no shell, confined
    /// reads). Sticky once true: a conversation that ever read untrusted content
    /// in jail needs the resume confirmation even after a later save.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub jailed: bool,
    /// The session's file id (stem). Derived from the filename, not stored in it.
    #[serde(skip)]
    pub id: Option<String>,
    /// The agent profile the session ran as, when one was chosen. A resume
    /// re-applies it only when that profile narrows the active config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The id under which this conversation is known to the hub. Set before the
    /// first registration when the conversation has no file id yet, so the id
    /// its first prompt mints does not change the id the hub knows it by;
    /// dropped with `id` when `/clear`, `/new` or a fork starts a new
    /// conversation, and kept by a resume of the saved file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_id: Option<String>,
    /// What this agent runs on: the provider AND the model, as ONE value, written
    /// as the single string `provider://model`.
    ///
    /// A v1 file's `model` + `provider` pair is folded into it on read (see the
    /// hand-written `Deserialize`), so an old conversation opens without a word.
    pub model: ModelRef,
    /// The v1 file named a model but no provider — so its provider half above is a
    /// placeholder, and the identity means "this model, on the provider currently in
    /// effect". Derived at load; never persisted (a written file always names both).
    #[serde(skip)]
    pub provider_unset: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub cwd: String,
    /// The chat history the model sees (the `Agent` is its runtime owner).
    ///
    /// Serialized through `persisted_messages`, not `Message`'s own impl —
    /// that one is the OpenAI wire format and drops the model's thinking.
    #[serde(default, with = "persisted_messages")]
    pub messages: Vec<Message>,
    /// TODO items from the todo tools (the shared list is their runtime owner).
    #[serde(default)]
    pub todos: Vec<TodoItem>,
    /// The goal from the goal tools (the shared slot is its runtime owner) —
    /// restored on resume so the turn-end nudge and the mid-turn reminder keep
    /// the standing intention.
    pub goal: Option<Goal>,
    /// The display transcript: every entry the user saw, each with its own
    /// timestamp. This — not `messages` — is what a resume renders.
    ///
    /// **Not serialized into the `.json`.** It is written incrementally to a
    /// sibling append-only `<id>.jsonl` (the fold of the agent's `AgentEvent`
    /// stream — the same durable record a delegated sub-agent keeps) and rebuilt
    /// from it on load ([`Session::load_path`]). Embedding it here meant the whole
    /// multi-MB transcript was re-serialized on every mid-turn save — O(n²) in the
    /// length of the conversation. It still *deserializes* (via the hand-written
    /// `Deserialize`), so an older file that embeds one loads it as a fallback when
    /// no sibling jsonl exists.
    #[serde(default, skip_serializing)]
    pub transcript: Vec<Entry>,
    /// Token counters for the status bar (see [`SessionUsage`]).
    #[serde(default)]
    pub usage: SessionUsage,
    /// Whether a turn was actively running when this snapshot was saved.
    /// `false` when idle or after clean shutdown/cancellation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turn_in_progress: bool,
    /// The last turn, while it stands as failed ([`FailedTurn`]). For a reader of
    /// the file; nothing is restored from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_turn: Option<FailedTurn>,
    /// Snapshot of background tasks (`!done && !cancelled`) that were running
    /// in the previous process at save time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_background_tasks: Vec<PersistedBackgroundTask>,
    /// Whether the previous process shut this session down deliberately (a TUI
    /// `/exit`, double Ctrl+C, Ctrl+Q) after aborting its background work.
    ///
    /// `false` means the process died without saying so — a crash, a kill — and
    /// only then is the dead background work worth a restart notice: a clean
    /// exit stopped that work on purpose, so telling the agent it "died" would
    /// be false. A repeating watch is the exception, reported either way
    /// ([`PersistedBackgroundTask::repeat`]). Cleared at start-up
    /// (see [`Self::restored`]) and on every live save, so a crash always leaves
    /// `false` behind; a file written before the field existed reads as `false`,
    /// i.e. as a crash.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clean_shutdown: bool,
    /// The one-shot continuation prompt a `rebirth` leaves for the restarted
    /// process: set on the graceful-exit save and consumed once when the resumed
    /// session is adopted, so a normal save writes no key and it can never
    /// replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
    /// The delegated runs this session has spawned, each with the pointer that
    /// outlives the process ([`PersistedSubagentRun`]).
    ///
    /// Durable history, not a live list: a run stays here after it finishes, so
    /// a resume can still find its transcript and (once one was written) its
    /// snapshot. A run this process left no transcript for is not recorded —
    /// the [`Self::active_background_tasks`] notice above is what covers it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagent_runs: Vec<PersistedSubagentRun>,
    /// The highest id the session's counter ([`hrdr_tools::SessionIds`]) had
    /// handed out at save time. Persisted because not every id it minted
    /// leaves a record in the file (a finished command), yet the conversation
    /// may still name it; a resume seeds the counter above this and every
    /// persisted id ([`Self::highest_persisted_id`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_id: u64,
    /// Persisted remote ACP session binding for this conversation, when it ran
    /// on an ACP-backed provider. Cleared on session fork so a fork never
    /// reattaches to the parent's remote ACP session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session: Option<PersistedAcpSession>,
    /// Attachment references read out of the file, one entry per message that
    /// had any — the bytes themselves live in the blob store beside it
    /// (`crate::attachment_store`).
    ///
    /// Transient, and never serialized from here: [`Session::load_path`] takes
    /// this the moment it has a path to resolve against, turns each reference
    /// back into a real `Attachment` on `messages`, and leaves it empty. The
    /// *write* side never reads it either — a save describes the attachments
    /// actually on the messages (see `SessionBody`), so a message whose
    /// attachment was dropped stops being described.
    #[serde(skip)]
    pub attachment_refs: Vec<crate::MessageAttachments>,
    /// Attachments this load could NOT restore. Empty in the normal case.
    ///
    /// Also transient — it is a fact about one read, not about the conversation.
    /// The frontend prints one line per entry when it adopts the state, which is
    /// the only reason a resume can be trusted: the message text says a file was
    /// attached, so a resume that quietly dropped it would leave the model
    /// looking at a label with nothing behind it.
    #[serde(skip)]
    pub attachment_losses: Vec<crate::AttachmentLoss>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            name: String::new(),
            named_by_user: false,
            read_only: false,
            jailed: false,
            id: None,
            profile: None,
            hub_id: None,
            model: DEFAULT_MODEL_REF.parse().expect("a valid default identity"),
            provider_unset: false,
            base_url: String::new(),
            cwd: String::new(),
            messages: Vec::new(),
            todos: Vec::new(),
            goal: None,
            transcript: Vec::new(),
            usage: SessionUsage::default(),
            turn_in_progress: false,
            failed_turn: None,
            active_background_tasks: Vec::new(),
            clean_shutdown: false,
            continuation: None,
            subagent_runs: Vec::new(),
            last_id: 0,
            acp_session: None,
            attachment_refs: Vec::new(),
            attachment_losses: Vec::new(),
        }
    }
}

/// A turn that failed and has not been followed by one that succeeded, as the
/// session file tells it to a watcher outside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedTurn {
    /// What went wrong, as the user was told.
    pub error: String,
    /// When it failed, in unix milliseconds.
    pub failed_at_ms: u64,
    /// How many turns in a row have failed, this one included.
    pub attempts: u32,
    /// When the turn is started again by itself, in unix milliseconds; absent when
    /// nothing will start it. A time that has passed means that the process died,
    /// that it went on to another session, that the machine slept, or that a
    /// compaction, a queued command or a choice that the user has open holds the turn
    /// back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_try_at_ms: Option<u64>,
}

/// `skip_serializing_if` for [`SessionState::last_id`]: a session that minted
/// no id writes no key.
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A fresh hub id for a conversation that has no id of its own yet: `new-` plus
/// 16 random bytes in hex. Random rather than `new-<pid>` because a pid comes
/// again — another process would inherit the record the first one left.
fn fresh_hub_id() -> String {
    use rand::RngExt;
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    let mut out = String::with_capacity(4 + 2 * bytes.len());
    out.push_str("new-");
    for byte in bytes {
        use std::fmt::Write;
        // Infallible: writing to a String never errors.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Reading a session file, v1 and v2 alike.
///
/// A session is DATA — the record of a conversation someone had. It is not a
/// statement of intent that can be *stale*, the way a config file is, so an old one
/// is migrated in place and never refused:
///
/// * v2 (`model: "zen://kimi-k2"`) parses as the identity it is;
/// * v1 with both halves (`model: "kimi-k2"`, `provider: "zen"`) is folded into one
///   [`ModelRef`] here, at the read;
/// * v1 with a model but no provider means "this model, on the provider currently in
///   effect" — which the file cannot know, so the identity is flagged
///   [`provider_unset`](SessionState::provider_unset) and the *resume* supplies the
///   provider in force (see the TUI's `adopt_state`);
/// * a file naming nothing at all falls back to the default identity.
impl<'de> Deserialize<'de> for SessionState {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        /// The union of the v1 and v2 shapes, exactly as they appear on disk.
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            name: String,
            #[serde(default)]
            named_by_user: bool,
            #[serde(default)]
            read_only: bool,
            #[serde(default)]
            jailed: bool,
            /// The agent profile the session ran as, when one was chosen.
            #[serde(default)]
            profile: Option<String>,
            /// The id this conversation is known to the hub by, when it had one.
            #[serde(default)]
            hub_id: Option<String>,
            /// v2: `provider://model`. v1: a bare model id.
            #[serde(default)]
            model: Option<String>,
            /// v1 only.
            #[serde(default)]
            provider: Option<String>,
            #[serde(default)]
            base_url: String,
            #[serde(default)]
            cwd: String,
            #[serde(default, with = "persisted_messages")]
            messages: Vec<Message>,
            #[serde(default)]
            todos: Vec<TodoItem>,
            goal: Option<Goal>,
            #[serde(default)]
            transcript: Vec<Entry>,
            #[serde(default)]
            usage: SessionUsage,
            #[serde(default)]
            turn_in_progress: bool,
            #[serde(default)]
            failed_turn: Option<FailedTurn>,
            #[serde(default)]
            active_background_tasks: Vec<PersistedBackgroundTask>,
            #[serde(default)]
            clean_shutdown: bool,
            /// The one-shot rebirth continuation note, absent on normal saves.
            #[serde(default)]
            continuation: Option<String>,
            /// The sub-agent runs recorded when the session was saved — absent
            /// on any file written before runs were persisted.
            #[serde(default)]
            subagent_runs: Vec<PersistedSubagentRun>,
            #[serde(default)]
            last_id: u64,
            /// Remote ACP session binding, if this session ran on an ACP
            /// provider.
            #[serde(default)]
            acp_session: Option<PersistedAcpSession>,
            /// Attachment references, one entry per message that has any.
            /// Absent on any file whose conversation had no attachments — which
            /// is every file written before the blob store existed.
            #[serde(default)]
            attachments: Vec<crate::MessageAttachments>,
        }

        let raw = Raw::deserialize(d)?;
        let spec = raw
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| m.parse::<ModelSpec>())
            .transpose()
            .map_err(serde::de::Error::custom)?;
        let provider = raw
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        let default: ModelRef = DEFAULT_MODEL_REF.parse().expect("a valid default identity");
        let (model, provider_unset) = match (spec, provider) {
            // v2, or a v1 file whose provider half we already have.
            (Some(ModelSpec::Full(r)), _) => (r, false),
            // A session file never names a provider with no model: it records what an
            // agent RAN on, which is always complete. Treat it as naming nothing.
            (Some(ModelSpec::ProviderOnly(p)), _) => (
                ModelRef::new(p, crate::DEFAULT_MODEL).unwrap_or(default),
                false,
            ),
            (Some(ModelSpec::ModelOnly(m)), Some(p)) => (
                ModelRef::new(crate::ProviderName::new(p), &m).unwrap_or(default),
                false,
            ),
            // v1, model only: the provider is whatever this process is on.
            (Some(spec @ ModelSpec::ModelOnly(_)), None) => (
                spec.apply(&default)
                    .expect("a bare model id always resolves"),
                true,
            ),
            (None, Some(p)) => (
                ModelRef::new(crate::ProviderName::new(p), crate::DEFAULT_MODEL).unwrap_or(default),
                false,
            ),
            (None, None) => (default, true),
        };
        Ok(SessionState {
            name: raw.name,
            named_by_user: raw.named_by_user,
            read_only: raw.read_only,
            jailed: raw.jailed,
            id: None,
            profile: raw.profile,
            hub_id: raw.hub_id,
            model,
            provider_unset,
            base_url: raw.base_url,
            cwd: raw.cwd,
            messages: raw.messages,
            todos: raw.todos,
            goal: raw.goal,
            transcript: raw.transcript,
            usage: raw.usage,
            turn_in_progress: raw.turn_in_progress,
            failed_turn: raw.failed_turn,
            active_background_tasks: raw.active_background_tasks,
            clean_shutdown: raw.clean_shutdown,
            continuation: raw.continuation,
            subagent_runs: raw.subagent_runs,
            last_id: raw.last_id,
            acp_session: raw.acp_session,
            attachment_refs: raw.attachments,
            attachment_losses: Vec::new(),
        })
    }
}

/// Serialize chat messages *for the session file*, which is not the OpenAI wire.
///
/// `Message`'s own `Serialize` is the wire format: it drops `reasoning_content`,
/// `anthropic_thinking_blocks` and `responses_reasoning_items` via
/// `skip_serializing`, because replaying a prior turn's plaintext thinking
/// degrades reasoning models, and because the latter two are each one
/// provider's native objects that the others reject. `ChatRequest` serializes
/// `Vec<Message>` straight onto the wire, so that invariant has to live on the
/// type.
///
/// A session file has the opposite requirement: it must preserve them. Losing
/// `anthropic_thinking_blocks` breaks a resumed Anthropic conversation whose
/// last assistant turn has a pending `tool_use` — the API requires the signed
/// thinking block on the follow-up turn. Losing `responses_reasoning_items`
/// silently costs a resumed Codex/Responses conversation its whole reasoning
/// chain: the model re-derives its plan from scratch, and pays output tokens to
/// do it, on every tool round after the resume.
///
/// Encoding therefore round-trips each message through its wire form and adds
/// the dropped fields back. Decoding needs no help: `skip_serializing` only
/// affects the encode side, and every one of them is `#[serde(default)]`.
pub(super) mod persisted_messages {
    use super::Message;
    use crate::MessageOrigin;
    use serde::{
        Deserialize,
        Deserializer,
        Serialize,
        Serializer,
    };

    pub fn serialize<S: Serializer>(messages: &[Message], s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let mut out = Vec::with_capacity(messages.len());
        for m in messages {
            let mut v = serde_json::to_value(m).map_err(S::Error::custom)?;
            let Some(obj) = v.as_object_mut() else {
                return Err(S::Error::custom("message did not serialize to an object"));
            };
            if let Some(r) = &m.reasoning_content {
                obj.insert(
                    "reasoning_content".into(),
                    serde_json::Value::from(r.clone()),
                );
            }
            if !m.anthropic_thinking_blocks.is_empty() {
                obj.insert(
                    "anthropic_thinking_blocks".into(),
                    serde_json::Value::Array(m.anthropic_thinking_blocks.clone()),
                );
            }
            if !m.responses_reasoning_items.is_empty() {
                obj.insert(
                    "responses_reasoning_items".into(),
                    serde_json::Value::Array(m.responses_reasoning_items.clone()),
                );
            }
            // Preserve internal origin marker so real user turns stay
            // distinguishable from injected context after a session resume.
            if m.origin != MessageOrigin::User {
                obj.insert(
                    "origin".into(),
                    serde_json::to_value(m.origin).map_err(S::Error::custom)?,
                );
            }
            out.push(v);
        }
        out.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Message>, D::Error> {
        Vec::<Message>::deserialize(d)
    }
}

impl SessionState {
    /// Migrate the run records of a session file written before runs stored
    /// session-relative paths: `transcript_dir` and `cwd` were absolute paths
    /// of the machine that wrote it.
    ///
    /// `session_dir` is the directory the session's file sits in. A legacy
    /// `transcript_dir` under it keeps its suffix; one outside it (a session
    /// tree read under another root, as a hub does) falls back to the session's
    /// own sub-agent directory, the one directory every writer puts a
    /// session's runs in. A legacy `transcript_dir` naming `session_dir` itself
    /// keeps an empty suffix, which names no run: the record reads as gone
    /// rather than as a transcript in the session's own directory. A legacy
    /// `cwd` outside the session's working directory cannot be named inside
    /// this session's tree — the session was moved with `/cwd`, or the folder
    /// was respelled — so the run is not restorable here: both fields become
    /// empty and the row survives with its history gone, which is what
    /// `resolve_transcript`/`load` and `restore_subagent_run` already make of
    /// an empty `transcript_dir`.
    pub(super) fn migrate_legacy_run_paths(&mut self, session_dir: &Path) {
        let SessionState {
            cwd,
            id,
            subagent_runs,
            ..
        } = self;
        let session_cwd = Path::new(cwd.as_str());
        for run in subagent_runs {
            run.migrate_legacy_paths(session_dir, session_cwd, id.as_deref());
        }
    }

    /// The id to register this conversation with the hub: its saved
    /// [`Self::hub_id`], else its session [`Self::id`]. A conversation with
    /// neither — fresh, never saved — mints and keeps a random one here, so the
    /// session id its first prompt mints does not change the id the hub knows
    /// it by. A conversation with an id but no `hub_id` (a file written before
    /// this field) keeps registering under that id.
    pub fn hub_registration_id(&mut self) -> String {
        if let Some(hub_id) = &self.hub_id {
            return hub_id.clone();
        }
        if let Some(id) = &self.id {
            return id.clone();
        }
        let hub_id = fresh_hub_id();
        self.hub_id = Some(hub_id.clone());
        hub_id
    }

    /// The highest id this file carries, of every kind: the saved counter
    /// ([`Self::last_id`]), todos, sub-agent runs and the background tasks that
    /// were running. A resume seeds the session's id counter above it so no new
    /// id names something already on record.
    pub fn highest_persisted_id(&self) -> u64 {
        let todos = self.todos.iter().map(|t| t.id);
        let runs = self.subagent_runs.iter().map(|r| r.spawn_bg_id);
        let tasks = self.active_background_tasks.iter().map(|t| t.id);
        todos.chain(runs).chain(tasks).fold(self.last_id, u64::max)
    }

    /// Refresh the fields whose runtime owners live elsewhere, immediately
    /// before a save. `naming` chooses how an empty `name` is derived.
    pub fn sync_from(
        &mut self,
        messages: Vec<Message>,
        todos: Vec<TodoItem>,
        goal: Option<Goal>,
        cwd: String,
        naming: SessionNaming,
        acp_session: Option<PersistedAcpSession>,
    ) {
        self.messages = messages;
        self.todos = todos;
        self.goal = goal;
        self.cwd = cwd;
        self.acp_session = acp_session;
        if self.name.is_empty() {
            self.name = match naming {
                SessionNaming::Cwd => crate::default_session_name(&self.cwd),
                SessionNaming::Msg => crate::session_name_from(&self.messages)
                    .unwrap_or_else(|| crate::default_session_name(&self.cwd)),
            };
        }
    }

    /// This state as it should be written to disk: the session-chrome notices
    /// are dropped.
    ///
    /// Every launch prints its own welcome, and every resume prints its own
    /// "resumed session …" line. Persisting them means the next resume restores
    /// the old ones *and* appends a fresh one, so they accrete one copy per
    /// resume, forever.
    ///
    /// Consumes `self` so the save pipeline never clones the whole state just to
    /// filter the transcript: every caller already owns the snapshot it is about
    /// to write.
    pub fn persisted(mut self) -> SessionState {
        self.transcript
            .retain(|e| !matches!(e.kind, crate::EntryKind::Notice(_)));
        self
    }

    /// Whether this conversation is worth persisting: it has at least one user
    /// message.
    pub fn is_saveable(&self) -> bool {
        self.messages
            .iter()
            .any(|m| m.role == crate::MessageRole::User)
    }

    /// Adopt a loaded session, settling any tool call or thought that was
    /// mid-run when it was saved (nothing can finish it now, and a running
    /// block would spin its spinner forever).
    ///
    /// When the snapshot was saved while a turn or background work was in
    /// flight, this also makes the harness restart explicit to both the user
    /// (in `transcript`) and the model (in `messages`) — **unless** the previous
    /// process recorded a clean shutdown ([`SessionState::clean_shutdown`]): it
    /// stopped that work on purpose, so there is no "restart" to report, and the
    /// dead task list is dropped silently. Only a repeating watch is reported
    /// after a clean exit too, since the history says that it still listens.
    pub fn restored(mut self) -> Self {
        let was_in_progress = std::mem::take(&mut self.turn_in_progress);
        // The process that would have tried the turn again is gone.
        self.failed_turn = None;
        // Taking the marker also clears it for this process: a resumed session
        // is live again, so its next save must not claim a clean shutdown.
        let clean_shutdown = std::mem::take(&mut self.clean_shutdown);
        // A rebirth continuation is one-shot: the caller reads it from the
        // loaded file before adopting, and adopting consumes it so the marker
        // cannot survive into this process or replay on a later resume.
        self.continuation = None;
        let (watches, dead_tasks): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.active_background_tasks)
                .into_iter()
                .partition(|t| t.repeat.is_some());

        let repaired_tools = if was_in_progress {
            let repaired = crate::turn_loop::repair_dangling_tool_calls_with_reason(
                &mut self.messages,
                RESTART_TOOL_RESULT,
                // A restored snapshot has no live background registry: nothing
                // was parked in this process, so the generic reason is all it
                // can say.
                None,
            );
            crate::settle_restored_entries_with_reason(
                &mut self.transcript,
                Some(RESTART_TOOL_RESULT),
            );
            repaired
        } else {
            crate::settle_restored_entries(&mut self.transcript);
            0
        };

        let notice = if clean_shutdown {
            // Deliberate exit: nothing died, so nothing to report.
            None
        } else if !dead_tasks.is_empty() {
            let items: Vec<String> = dead_tasks.iter().map(describe_dead_task).collect();
            let waiting = waiting_todos(&self.todos, &dead_tasks);
            let mut summary = if was_in_progress && repaired_tools == 0 {
                format!(
                    "The previous turn was interrupted because the harness was restarted, and these background tasks stopped and will not report back: {}.",
                    items.join("; ")
                )
            } else {
                format!(
                    "Harness restarted while background work was running — these stopped and will not report back: {}.",
                    items.join("; ")
                )
            };
            if !waiting.is_empty() {
                summary.push_str(&format!(" {}.", waiting.join("; ")));
                summary.push_str(
                    " Re-run a task whose result you still need, or drop it, and clear or re-point those TODOs.",
                );
            } else {
                summary.push_str(" Re-run a task whose result you still need, or drop it.");
            }
            Some(summary)
        } else if was_in_progress && repaired_tools == 0 {
            Some("The previous turn was interrupted because the harness was restarted.".to_string())
        } else {
            None
        };
        for summary in notice.into_iter().chain(stopped_watches_notice(&watches)) {
            self.transcript.push(Entry::notice(summary.clone()));
            self.messages.push(Message {
                origin: crate::MessageOrigin::Nudge,
                ..Message::user(format!("[Notice: {summary}]"))
            });
        }

        // `Entry::content_hash` is not persisted (it is derived), so every restored
        // entry arrives with a zeroed one. Rebuild them.
        //
        // The renderer caches a laid-out entry under `(index, content_hash, …)`. Left
        // at zero, the content half of that key is a constant across the whole restored
        // transcript, and entries are told apart only by their index — so the cache is
        // correct exactly as long as nothing ever shifts an index without clearing it.
        // That invariant holds today (every prune/truncate/clear does), but it is not
        // one worth resting on: the failure it buys is one restored message rendering
        // as another.
        for e in &mut self.transcript {
            e.refresh_hash();
        }
        self
    }
}

/// What a resumed session is told about the repeating watches it had, whether
/// hrdr exited, crashed or moved to another session. A fork is told the same,
/// though its source may still run them in another process: what counts is that
/// nothing listens here. `None` when it had none.
fn stopped_watches_notice(watches: &[PersistedBackgroundTask]) -> Option<String> {
    let items: Vec<String> = watches
        .iter()
        .filter_map(|t| {
            let repeat = t.repeat.as_ref()?;
            Some(match repeat {
                RepeatSpec::Command(command) => {
                    if command.ends_with(REPEATING_COMMAND_CUT_MARKER)
                        && command.chars().count() > REPEATING_COMMAND_MAX_CHARS
                    {
                        format!(
                            "#{} `{command}` (command shortened at save — do not start this cut \
                             text; take the full command from the earlier tool call if it is \
                             still in the history, otherwise ask the user)",
                            t.id
                        )
                    } else {
                        format!("#{} `{command}`", t.id)
                    }
                }
                RepeatSpec::Watch(id) => format!("#{} (native watch {id})", t.id),
            })
        })
        .collect();
    (!items.is_empty()).then(|| {
        format!(
            "These repeating watches are not listening in this session, whatever an earlier \
             message says: {}. The report of a last run may not have reached you, so check the \
             source for what you missed. Start a watch again if you still need it.",
            items.join("; ")
        )
    })
}

/// One dead background task as the restart notice names it: its id, kind, the
/// command type when it was a `shell` command, its label, and where its log got
/// to — enough for the agent to decide whether the run is worth repeating.
fn describe_dead_task(task: &PersistedBackgroundTask) -> String {
    let kind = match &task.command_type {
        Some(command_type) => format!("{}, {command_type}", task.kind),
        None => task.kind.clone(),
    };
    let mut line = format!("#{} ({kind}): {}", task.id, task.label);
    if let Some(last_log) = &task.last_log {
        line.push_str(&format!(" — last log: {last_log}"));
    }
    line
}

/// The TODO items whose `waits_on` pointed at one of the dead tasks. Their
/// link can never fire now, so the restart notice names them for the agent to
/// clear or re-point.
fn waiting_todos(todos: &[TodoItem], dead: &[PersistedBackgroundTask]) -> Vec<String> {
    let dead_ids: HashSet<u64> = dead.iter().map(|t| t.id).collect();
    todos
        .iter()
        .filter_map(|todo| {
            let waited_on = todo.waits_on.filter(|id| dead_ids.contains(id))?;
            Some(format!(
                "TODO #{} \"{}\" waited on task #{waited_on}",
                todo.id,
                hrdr_tools::truncate_inline(todo.content.trim(), TODO_CONTENT_MAX_CHARS)
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests;
