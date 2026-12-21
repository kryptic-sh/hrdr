//! On-disk session persistence.
//!
//! A session is the conversation (`ChatMessage` history) plus light metadata,
//! stored as JSON under `$XDG_DATA_HOME/hrdr/sessions` (default
//! `~/.local/share/hrdr/sessions`). Sessions are partitioned by working
//! directory: each lives at `sessions/<cwd-slug>/<name-slug>.json`, so the
//! files are easy to manage by hand and startup auto-resume scopes to a project.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::Entry;
use crate::{DEFAULT_MODEL_REF, Message, ModelRef, ModelSpec, cwd_slug};
use anyhow::{Context, Result};
use hrdr_tools::{CronItem, GoalItem, TodoItem};
use serde::{Deserialize, Serialize};

/// How long (in seconds) a reservation lock must exist before it may be
/// considered stale. A process that crashes after reserving an id but before
/// saving will leave a lock behind; this threshold prevents a permanent
/// deadlock while avoiding false reaping of a lock that a slow filesystem or
/// a concurrent process legitimately holds.
const STALE_LOCK_AGE_SECS: u64 = 60;

/// Where the session open-lock and id-reservation files record their owner's
/// process-lease creation time: after the pid and the timestamp.
const SESSION_LOCK_LEASE_FIELD: usize = 2;

/// Retry a coordinator-attested source lock while Windows drains a delete-pending
/// handle. The bounded window leaves room for delayed handle cleanup (including
/// security scanners) without turning an access failure into permission to claim
/// an unknown lock.
const OPEN_LOCK_ACQUIRE_ATTEMPTS: u32 = 600;

/// v2: the identity is ONE key — `model: "provider://model"` — where v1 wrote
/// `model` and `provider` side by side. A v1 file still loads (see
/// [`SessionState`]'s `Deserialize`): sessions are DATA, and refusing to open a
/// conversation because it predates a refactor would be hostile. Config is the
/// opposite case, and is refused.
const SESSION_VERSION: u32 = 2;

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

/// Snapshot of an in-flight background task (background command, sub-agent task,
/// or cron) captured when a session is saved, so a resume after a harness
/// restart can tell both the user and the model which background work died with
/// the old process and will never report back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedBackgroundTask {
    pub id: u64,
    pub kind: String,
    pub label: String,
    /// A background `shell` command's UX type
    /// ([`ShellCommandType`](hrdr_tools::ShellCommandType) spelling — `normal`,
    /// `watch`, `verify`). `None` for sub-agent and cron entries, which have no
    /// command type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_type: Option<String>,
    /// The last non-empty line the task had logged at save time, capped at
    /// [`LAST_LOG_MAX_CHARS`] plus the truncator's ellipsis. `None` when it had
    /// logged nothing yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_log: Option<String>,
}

impl PersistedBackgroundTask {
    /// Snapshot one live registry entry for the session file.
    pub fn from_task(task: &hrdr_tools::BackgroundTask) -> Self {
        use hrdr_tools::BackgroundKind;
        Self {
            id: task.id,
            kind: match task.kind {
                BackgroundKind::Task => "task",
                BackgroundKind::Cron => "cron",
                BackgroundKind::Command => "command",
                BackgroundKind::Tool => "tool",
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
/// The snapshot is the run's settled [`Session`] (written once, when it
/// finishes); the `.jsonl` beside it is the event trail either way, so a run
/// that crashed before settling still shows everything it had emitted — see
/// [`Self::load`], which folds the jsonl when there is no snapshot.
/// `snapshot` is best-effort, not authoritative: retention may compress or purge
/// it, so a restore resolves the transcript at `transcript_dir`/`transcript_stem`
/// (`<stem>.json`, or `<stem>.json.zst` when compressed) and reports it gone
/// rather than trusting the recorded path.
///
/// `effort`, `max_steps` and `context_window` are deliberately absent: they are
/// limits and display, not scope. A restored run re-derives them (or runs without
/// them) — none of them widens what the run may touch, unlike `read_only`,
/// `allowed_tools` and `sandbox`, which are recorded exactly and must match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSubagentRun {
    /// The `task#N` minted from the session's counter at spawn — also the
    /// run's `NNN-` transcript number. A resumed session mints above it, so it
    /// never names a different run there; a restored run is still addressed by
    /// the fresh id its restore mints, never by this one.
    pub spawn_bg_id: u64,
    pub label: String,
    /// The session's sub-agent dir the transcript lives in — half of the run's
    /// durable identity, beside the stem.
    pub transcript_dir: PathBuf,
    /// File stem of the run's transcript in [`Self::transcript_dir`]
    /// (`NNN-<slug>`).
    pub transcript_stem: String,
    /// Path to the settled state snapshot, when one was written. A hint: see the
    /// type doc for why a restore must resolve the transcript instead.
    pub snapshot: Option<PathBuf>,
    /// The model the run was spawned on.
    pub model: ModelRef,
    /// The endpoint that model was resolved against.
    pub base_url: String,
    /// The working directory the run was scoped to.
    pub cwd: PathBuf,
    /// Whether the run was spawned with the read-only tool set.
    pub read_only: bool,
    /// The exact allow-list the run was spawned with, when it had one —
    /// recorded so a resume can rebuild the run's scope or refuse to.
    pub allowed_tools: Option<Vec<String>>,
    /// The filesystem confinement its tools enforced.
    pub sandbox: hrdr_tools::SandboxMode,
    /// The path style the run was spawned with, which a rebuilt run renders its
    /// paths in.
    pub unix_style_paths: bool,
    /// When the run finished (settled or cancelled). `None` while it is running
    /// or after a crash, which is what tells a resumed session the run was
    /// interrupted.
    pub finished_at: Option<SystemTime>,
}

impl Default for PersistedSubagentRun {
    fn default() -> Self {
        Self {
            spawn_bg_id: 0,
            label: String::new(),
            transcript_dir: PathBuf::new(),
            transcript_stem: String::new(),
            snapshot: None,
            model: DEFAULT_MODEL_REF.parse().expect("a valid default identity"),
            base_url: String::new(),
            cwd: PathBuf::new(),
            read_only: false,
            allowed_tools: None,
            sandbox: hrdr_tools::SandboxMode::None,
            unix_style_paths: true,
            finished_at: None,
        }
    }
}

impl PersistedSubagentRun {
    /// Resolve this run's saved state file: `<transcript_dir>/<transcript_stem>.json`,
    /// or the `<…>.json.zst` retention compresses an idle one to.
    ///
    /// Resolved from the dir + stem, **never** from [`Self::snapshot`]: that path is
    /// a hint, and a run whose snapshot was purged or recompressed still resolves
    /// here as long as anything of it survives.
    pub fn resolve_transcript(&self) -> Option<PathBuf> {
        let json = self
            .transcript_dir
            .join(format!("{}.json", self.transcript_stem));
        crate::transcript_log::resolve_transcript_path(&json)
    }

    /// Load the run's saved state — its messages and the jsonl-folded display
    /// transcript — through the same reader a resumed session uses.
    ///
    /// A run that crashed mid-run never wrote its `.json` (`RunSnapshot::save` in
    /// this crate saves only when the run settles), but its `.jsonl` is appended
    /// as the run goes. With no snapshot the transcript is folded straight from
    /// that, on default usage: nothing settled, so there are no counters to show.
    ///
    /// `Ok(None)` means the run's history is gone: no snapshot and no `.jsonl`
    /// (never written, or purged by retention), or a snapshot whose folded
    /// transcript is empty with no `.jsonl` beside it. An `Err` means a file is
    /// there and cannot be read. A restore treats gone and unreadable the same
    /// way: the row survives, its history does not.
    pub fn load(&self, unix_style_paths: bool) -> Result<Option<Session>> {
        let jsonl = self
            .transcript_dir
            .join(format!("{}.jsonl", self.transcript_stem));
        if let Some(path) = self.resolve_transcript() {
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
    /// The run this state records was scoped to the read-only tool set
    /// ([`AgentConfig::read_only`](crate::AgentConfig::read_only)) — an
    /// `explore`/`review`/`plan`-style sub-agent. Persisted because capability is
    /// part of *what this run was*, and a record that dropped it would describe a
    /// read-only run as write-capable. (It was written for `task_revive`, which is
    /// gone; nothing restores a run from it today.)
    ///
    /// A snapshot written before the field existed has no key → `false` →
    /// write-capable. That is the truth for the main session and for every write
    /// sub-agent; a read-only run persisted earlier reads as write-capable.
    #[serde(default)]
    pub read_only: bool,
    /// The session's file id (stem). Derived from the filename, not stored in it.
    #[serde(skip)]
    pub id: Option<String>,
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
    /// Goals from the `goal` tool (the shared list is its runtime owner) —
    /// restored on resume so the turn-end nudge and the mid-turn reminder keep
    /// their standing intentions.
    #[serde(default)]
    pub goals: Vec<GoalItem>,
    /// Recurring reminders from `cron_create` (the shared list is its runtime
    /// owner) — restored on resume so each cron's scheduler can be re-armed.
    #[serde(default)]
    pub crons: Vec<CronItem>,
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
    /// be false. Cleared at start-up (see [`Self::restored`]) and on every live
    /// save, so a crash always leaves `false` behind; a file written before the
    /// field existed reads as `false`, i.e. as a crash.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clean_shutdown: bool,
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
    /// leaves a record in the file (a finished command, a delivered cron fire),
    /// yet the conversation may still name it; a resume seeds the counter above
    /// this and every persisted id ([`Self::highest_persisted_id`]).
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
            id: None,
            model: DEFAULT_MODEL_REF.parse().expect("a valid default identity"),
            provider_unset: false,
            base_url: String::new(),
            cwd: String::new(),
            messages: Vec::new(),
            todos: Vec::new(),
            goals: Vec::new(),
            crons: Vec::new(),
            transcript: Vec::new(),
            usage: SessionUsage::default(),
            turn_in_progress: false,
            active_background_tasks: Vec::new(),
            clean_shutdown: false,
            subagent_runs: Vec::new(),
            last_id: 0,
            acp_session: None,
            attachment_refs: Vec::new(),
            attachment_losses: Vec::new(),
        }
    }
}

/// `skip_serializing_if` for [`SessionState::last_id`]: a session that minted
/// no id writes no key.
fn is_zero(n: &u64) -> bool {
    *n == 0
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
            #[serde(default)]
            goals: Vec<GoalItem>,
            #[serde(default)]
            crons: Vec<CronItem>,
            #[serde(default)]
            transcript: Vec<Entry>,
            #[serde(default)]
            usage: SessionUsage,
            #[serde(default)]
            turn_in_progress: bool,
            #[serde(default)]
            active_background_tasks: Vec<PersistedBackgroundTask>,
            #[serde(default)]
            clean_shutdown: bool,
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
            id: None,
            model,
            provider_unset,
            base_url: raw.base_url,
            cwd: raw.cwd,
            messages: raw.messages,
            todos: raw.todos,
            goals: raw.goals,
            crons: raw.crons,
            transcript: raw.transcript,
            usage: raw.usage,
            turn_in_progress: raw.turn_in_progress,
            active_background_tasks: raw.active_background_tasks,
            clean_shutdown: raw.clean_shutdown,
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
mod persisted_messages {
    use super::Message;
    use crate::MessageOrigin;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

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
    /// The highest id this file carries, of every kind: the saved counter
    /// ([`Self::last_id`]), todos, goals, crons, sub-agent runs and the
    /// background tasks that were running. A resume seeds the session's id
    /// counter above it so no new id names something already on record.
    pub fn highest_persisted_id(&self) -> u64 {
        let todos = self.todos.iter().map(|t| t.id);
        let goals = self.goals.iter().map(|g| g.id);
        let crons = self.crons.iter().map(|c| c.id);
        let runs = self.subagent_runs.iter().map(|r| r.spawn_bg_id);
        let tasks = self.active_background_tasks.iter().map(|t| t.id);
        todos
            .chain(goals)
            .chain(crons)
            .chain(runs)
            .chain(tasks)
            .fold(self.last_id, u64::max)
    }

    /// Refresh the fields whose runtime owners live elsewhere, immediately
    /// before a save. `naming` chooses how an empty `name` is derived.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_from(
        &mut self,
        messages: Vec<Message>,
        todos: Vec<TodoItem>,
        goals: Vec<GoalItem>,
        crons: Vec<CronItem>,
        cwd: String,
        naming: SessionNaming,
        acp_session: Option<PersistedAcpSession>,
    ) {
        self.messages = messages;
        self.todos = todos;
        self.goals = goals;
        self.crons = crons;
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
    /// dead task list is dropped silently.
    pub fn restored(mut self) -> Self {
        let was_in_progress = std::mem::take(&mut self.turn_in_progress);
        // Taking the marker also clears it for this process: a resumed session
        // is live again, so its next save must not claim a clean shutdown.
        let clean_shutdown = std::mem::take(&mut self.clean_shutdown);
        let dead_tasks = std::mem::take(&mut self.active_background_tasks);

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
        if let Some(summary) = notice {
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
            path: path.to_path_buf(),
            error: None,
        })
    }
}

// ── Reservation guard ─────────────────────────────────────────────────────────

/// An owned reservation guard that prevents two processes from claiming the
/// same session id.
///
/// Holds an exclusive lock file (`.{id}.lock`) in the session directory. The
/// lock is released when the guard is dropped — either through normal cleanup
/// (the save completed) or on early return / error propagation (a crash or
/// failed save leaves no permanent lock).
///
/// Each lock file carries the owner's PID and a timestamp so that a stale lock
/// (an old or orphaned one) can be detected and reaped rather than blocking
/// the candidate forever.
#[derive(Debug)]
pub struct Reservation {
    lock_path: PathBuf,
    /// PID written into the lock file at acquire — the only identity that may
    /// release this lock.
    pid: u32,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Remove the lock only if we still own it: a lock this process was
        // reaped from and another reclaimed must survive its original holder's
        // Drop (see `store_lock::remove_lock_file_if_owned` for the race).
        crate::store_lock::remove_lock_file_if_owned(&self.lock_path, self.pid);
    }
}

/// Atomically claim `cand` via `O_EXCL` lock file (after reaping any stale
/// lock for the same candidate).
fn try_reserve(dir: &Path, cand: &str) -> Result<Reservation, ()> {
    let lock_path = dir.join(format!(".{cand}.lock"));
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(f) => {
                // Write owner PID + creation timestamp into the lock so
                // a concurrent (or future) process can detect staleness.
                let mut content = format!("{} {}", std::process::id(), hrdr_tools::unix_now());
                // The owner's process lease, at `SESSION_LOCK_LEASE_FIELD`.
                if let Some(lease) = hrdr_tools::current_process_lease() {
                    content.push_str(&format!(" {}", lease.created));
                }
                let mut f = f;
                let _ = f.write_all(content.as_bytes());
                let _ = f.flush();
                drop(f);
                return Ok(Reservation {
                    lock_path,
                    pid: std::process::id(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if crate::store_lock::is_stale_lock(
                    &lock_path,
                    STALE_LOCK_AGE_SECS,
                    SESSION_LOCK_LEASE_FIELD,
                ) {
                    // Reap the stale lock and retry O_EXCL.
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return Err(());
            }
            Err(_) => return Err(()),
        }
    }
}

// ── Open lock (per-session ownership) ──────────────────────────────────────────

/// An owned guard proving this process has a session **open** for editing.
///
/// Only one hrdr instance may hold a given session open at a time: without it,
/// two windows resuming the same session both autosave, and the last write wins
/// — silently discarding the other window's turns. The guard holds an exclusive
/// lock file `.{id}.open.lock` in the session directory, released on drop
/// (a clean swap, `/new`, or process exit). A crash can't run `Drop`, so the
/// dead-PID lock it leaves behind is reaped on the next open (see
/// [`acquire_open_lock`]).
///
/// This is a **distinct** file from the brief `.{id}.lock` id-reservation that
/// [`unique_session_id`] takes and the [`Reservation`] guard releases: the
/// reservation's cleanup removes only `.{id}.lock`, so it never disturbs a live
/// open-lock, and the two mechanisms don't interfere.
#[derive(Debug)]
pub struct SessionLock {
    lock_path: PathBuf,
    session_id: String,
    backed: bool,
    /// PID written into the lock file at acquire — the only identity that may
    /// release this lock.
    pid: u32,
    /// Windows process creation time, when available. Together with `pid` this
    /// prevents a recycled PID from authorizing removal of a later holder's lock.
    created: Option<u64>,
}

impl SessionLock {
    /// Whether acquiring this lock created its on-disk open-lock file.
    pub fn is_backed(&self) -> bool {
        self.backed
    }

    /// Whether this guard belongs to exactly `id` after normalizing its file stem.
    pub fn guards(&self, id: &str) -> bool {
        self.session_id == sanitize_name(id)
    }

    /// Whether this guard owns the exact derived open-lock for `session_path`.
    pub fn guards_path(&self, session_path: &Path) -> bool {
        let id = session_id_from_path(session_path);
        let dir = session_path.parent();
        matches!((id, dir), (Some(id), Some(dir)) if self.lock_path == open_lock_path(dir, &id))
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        remove_open_lock_file_if_owned(&self.lock_path, self.pid, self.created);
    }
}

fn remove_open_lock_file_if_owned(lock_path: &Path, pid: u32, created: Option<u64>) {
    let owned = std::fs::read_to_string(lock_path)
        .ok()
        .and_then(|content| {
            let mut parts = content.split_whitespace();
            let lock_pid: u32 = parts.next()?.parse().ok()?;
            let _started: u64 = parts.next()?.parse().ok()?;
            let lock_created = parts.next().and_then(|value| value.parse().ok());
            Some(lock_pid == pid && lock_created == created)
        })
        .unwrap_or(false);
    if owned {
        let _ = std::fs::remove_file(lock_path);
    }
}

/// Write `PID TIMESTAMP [LEASE]` into a newly created lock file and return
/// `(pid, lease_created)` for ownership-checked release on drop.
fn write_leased_lock_content(f: &mut std::fs::File) -> (u32, Option<u64>) {
    let lease = hrdr_tools::current_process_lease();
    let pid = std::process::id();
    let content = match lease {
        Some(lease) => format!("{pid} {} {}", hrdr_tools::unix_now(), lease.created),
        None => format!("{pid} {}", hrdr_tools::unix_now()),
    };
    let _ = f.write_all(content.as_bytes());
    let _ = f.flush();
    (pid, lease.map(|lease| lease.created))
}

/// The session is already held open by a live process. Carries the owner's PID
/// and the unix timestamp it acquired the lock, so a caller can name it in a
/// clear refusal message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionBusy {
    pub pid: u32,
    pub started: u64,
}

/// The open-lock file for `id` inside `dir` — deliberately `.{id}.open.lock`,
/// separate from the `.{id}.lock` reservation.
fn open_lock_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!(".{}.open.lock", sanitize_name(id)))
}

/// Parse the `PID TIMESTAMP` owner out of a held open-lock. Unparseable content
/// (e.g. one written by an older build) still counts as busy, just with a zero
/// owner — better to respect a lock we can't read than to steal it.
fn read_open_lock_owner(path: &Path) -> SessionBusy {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let mut parts = content.split_whitespace();
    let pid = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let started = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    SessionBusy { pid, started }
}

/// Acquire the per-session open-lock for `id` in `dir`.
///
/// `O_EXCL`-creates `.{id}.open.lock` and writes `PID TIMESTAMP` (the exact
/// format [`try_reserve`] uses). When the lock already exists this distinguishes
/// two cases via the staleness check:
///
/// * **stale** — the owner PID is gone (or the lock is older than
///   [`STALE_LOCK_AGE_SECS`] with no live owner): reap it and retry the create.
///   This is the dead-PID auto-cleanup, so a crashed instance never blocks the
///   session forever.
/// * **live** — a running owner: return [`SessionBusy`] with its PID + timestamp,
///   without touching the lock.
///
/// A create failure that is *not* `AlreadyExists` (an unwritable dir, say) can't
/// prove another owner, so rather than fabricate a `SessionBusy` or block the
/// user out of their own session it degrades to a best-effort guard whose file
/// was never created (its `Drop`'s `remove_file` is benign) — the same graceful
/// fallback [`unique_session_id`] takes.
/// Acquire the per-session open-lock for `id` in `dir`.
///
/// `allow_degraded` is reserved for a new session that has no existing snapshot.
/// Resuming an existing snapshot must never return an unbacked guard: a failure to
/// create its lock is indistinguishable from an ownership check that did not run.
fn acquire_open_lock_mode(
    dir: &Path,
    id: &str,
    allow_degraded: bool,
) -> Result<SessionLock, SessionBusy> {
    let lock_path = open_lock_path(dir, id);
    for _ in 0..OPEN_LOCK_ACQUIRE_ATTEMPTS {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                let (pid, created) = write_leased_lock_content(&mut f);
                drop(f);
                return Ok(SessionLock {
                    lock_path,
                    session_id: sanitize_name(id),
                    backed: true,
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
                    // A dead abandoned lock: reap it and retry the O_EXCL create.
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return Err(read_open_lock_owner(&lock_path));
            }
            // New-session creation may retain the documented best-effort mode.
            // Existing sessions fail closed: an unbacked guard cannot prove exclusive
            // ownership, so report it as unavailable rather than loading the snapshot.
            Err(_) if allow_degraded => {
                return Ok(SessionLock {
                    lock_path,
                    session_id: sanitize_name(id),
                    backed: false,
                    pid: std::process::id(),
                    created: hrdr_tools::current_process_lease().map(|lease| lease.created),
                });
            }
            Err(_) => return Err(SessionBusy { pid: 0, started: 0 }),
        }
    }
    Err(SessionBusy { pid: 0, started: 0 })
}

/// Acquire the open-lock for an already-saved session. Lock creation failures are
/// refusals because returning an unbacked guard would permit concurrent writers.
fn acquire_existing_open_lock(dir: &Path, id: &str) -> Result<SessionLock, SessionBusy> {
    acquire_open_lock_mode(dir, id, false)
}

/// Acquire the per-session lock while creating a new snapshot.
pub fn acquire_open_lock(dir: &Path, id: &str) -> Result<SessionLock, SessionBusy> {
    acquire_open_lock_mode(dir, id, true)
}

/// Acquire the open-lock for session `id` living under `cwd`'s directory.
pub fn acquire_session_lock(cwd: &str, id: &str) -> Result<SessionLock, SessionBusy> {
    acquire_open_lock(&session_dir(cwd), id)
}

/// The on-disk path of session `id` under `cwd` — `<cwd-slug>/<id>.json`.
pub fn session_file_path(cwd: &str, id: &str) -> PathBuf {
    session_dir(cwd).join(format!("{}.json", sanitize_name(id)))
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
    // The fallback must be absolute: a relative path would scatter session
    // JSON into whatever directory the agent happens to run in.
    hjkl_xdg::data_dir("hrdr")
        .unwrap_or_else(|_| std::env::temp_dir().join("hrdr"))
        .join("sessions")
}

/// The per-cwd directory a session lives in.
fn session_dir(cwd: &str) -> PathBuf {
    sessions_dir().join(cwd_slug(cwd))
}

/// Whether the session file at `path`, which records `cwd`, sits in the folder
/// this version keys `cwd` to. One that does not was written under another
/// slug (an earlier hrdr's `cwd_slug`, or the flat layout directly under
/// `sessions/`): it is not listed ([`list_sessions`]) and not opened
/// ([`Session::open_path`]), since saving it would write to `session_dir(cwd)`
/// and split the session across two folders.
fn in_its_session_dir(path: &Path, cwd: &str) -> bool {
    path.parent() == Some(session_dir(cwd).as_path())
}

/// `session`, loaded from `path`, unless [`in_its_session_dir`] rejects it: then
/// an error naming the folder it is in and the one it belongs in.
fn refuse_stale_folder(session: Session, path: &Path, unix_style_paths: bool) -> Result<Session> {
    if in_its_session_dir(path, &session.state.cwd) {
        return Ok(session);
    }
    let shown = |p: &Path| hrdr_tools::display_path(p, unix_style_paths);
    let folder = path.parent().unwrap_or(path);
    anyhow::bail!(
        "{} is in {}, which this version of hrdr no longer reads; move its files into {} to resume it",
        shown(path),
        shown(folder),
        shown(&session_dir(&session.state.cwd))
    )
}

/// `sessions/<cwd-slug>/subagents/<session-id>/` — where a session's sub-agent
/// transcripts live (one `.jsonl` per delegated `task`).
pub fn child_transcript_dir(cwd: &str, id: &str) -> PathBuf {
    session_dir(cwd).join("subagents").join(sanitize_name(id))
}

/// `sessions/<cwd-slug>/<session-id>.jsonl` — the MAIN agent's durable transcript,
/// a sibling of its `<session-id>.json` snapshot. The append-only fold of its
/// `AgentEvent` stream, rebuilt on resume; the same shape as a sub-agent's, so
/// both agents share one on-disk transcript format.
pub fn session_transcript_path(cwd: &str, id: &str) -> PathBuf {
    session_dir(cwd).join(format!("{}.jsonl", sanitize_name(id)))
}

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

/// Read a `.json` or `.json.zst` session file into a string, enforcing
/// [`MAX_SESSION_FILE_BYTES`] on both metadata length and decoded bytes.
fn read_session_file_text(path: &Path, unix_style_paths: bool) -> Result<String> {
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
        let path = journal_file(&session_dir(cwd), id);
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
        let dir = session_dir(&self.state.cwd);
        std::fs::create_dir_all(&dir).with_context(|| {
            format!(
                "creating {}",
                hrdr_tools::display_path(&dir, unix_style_paths)
            )
        })?;
        let path = dir.join(format!("{}.json", sanitize_name(id)));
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
        let stem = sanitize_name(id);
        let json = session_dir(cwd).join(format!("{}.json", stem));
        let zst = session_dir(cwd).join(format!("{}.json.zst", stem));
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
    /// whole transcript was loaded, or when reading a `.jsonl.zst` or legacy
    /// embedded transcript).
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
        // The transcript is no longer embedded in the `.json` (see
        // `SessionState::transcript`). Rebuild it from the sibling `<id>.jsonl` —
        // the append-only fold of the agent's event stream — through the SAME
        // reducer the live path uses, so a resumed transcript renders identically.
        // `with_file_name` gives the sibling regardless of `.json` vs `.json.zst`.
        // An older file that still carries an embedded transcript and has no jsonl
        // keeps the one it deserialized (the fallback branch does nothing).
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
                    cost.apply_to(&mut session.state.usage);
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
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let id = session_id_from_path(path).unwrap_or_else(|| "session".to_string());
        let lock = acquire_existing_open_lock(dir, &id)
            .map_err(|SessionBusy { pid, started }| OpenError::Busy { pid, started })?;
        match Self::load_path(path, unix_style_paths)
            .and_then(|session| refuse_stale_folder(session, path, unix_style_paths))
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
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let id = session_id_from_path(path).unwrap_or_else(|| "session".to_string());
        let lock = acquire_existing_open_lock(dir, &id)
            .map_err(|SessionBusy { pid, started }| OpenError::Busy { pid, started })?;
        match Self::load_path_tail_first(path, unix_style_paths, target_turns).and_then(
            |(session, backfill)| {
                Ok((
                    refuse_stale_folder(session, path, unix_style_paths)?,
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
        Self::open_path(&session_file_path(cwd, id), unix_style_paths)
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
    /// the source has no name), given a fresh collision-free id, and persisted via
    /// the ordinary new-session save path ([`crate::save_session`]) — so it lands
    /// with BOTH its file written AND its own `.{id}.open.lock` held. The returned
    /// [`SessionLock`] is exactly the guard a first save mints; the caller holds it
    /// for as long as the fork stays active.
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
        state.id = None;
        state.cwd = cwd.to_string();
        // A fork copies a live busy session's snapshot; it is a fresh copy, not
        // a crashed/restarted process, so clear in-flight restart markers before
        // saving.
        state.turn_in_progress = false;
        state.active_background_tasks.clear();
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
        let outcome = crate::save_session(&state, unix_style_paths)?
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
                let fork_jsonl = session_file_path(cwd, &outcome.id).with_file_name(fork_name);
                let _ = std::fs::copy(&resolved, &fork_jsonl);
            }
        }
        // Reload so the returned session reflects exactly what was written
        // (persisted transcript, id stamped from the filename).
        let session = Self::load_path(&session_file_path(cwd, &outcome.id), unix_style_paths)
            .with_context(|| format!("reloading forked session {}", outcome.id))?;
        Ok((outcome.id, session, lock))
    }
}

/// Resolve a `/resume` argument to `(id, Session)`. Looks in `cwd`'s directory
/// first (by file id), then scans every directory — preferring the current
/// `cwd` — matching the file id or the display `name` (case-insensitive, e.g.
/// after `/rename`).
pub fn resolve_session(cwd: &str, arg: &str, unix_style_paths: bool) -> Option<(String, Session)> {
    let id = sanitize_name(arg);
    if let Ok(s) = Session::load(cwd, &id, unix_style_paths) {
        return Some((id, s));
    }
    let cur = cwd_slug(cwd);
    let mut metas = list_sessions(unix_style_paths);
    // Stable sort keeps newest-first ordering within each group; current cwd
    // (key `false`) sorts ahead of the rest.
    metas.sort_by_key(|m| cwd_slug(&m.cwd) != cur);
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

/// A collision-free file id (within `cwd`'s directory) derived from `name`:
/// the slug, then `slug-2`, `slug-3`, … if files already exist.
///
/// The id is **reserved atomically** via a hidden lock file created with
/// `O_EXCL` that carries the caller's PID and a timestamp, so two concurrent
/// processes in the same cwd never race on the existence check and mint the
/// same id. The returned [`Reservation`] guard releases the lock on drop (a
/// crash or error leaves no permanent lock behind).
///
/// A lock whose owner PID no longer exists (or that is older than
/// `STALE_LOCK_AGE_SECS`) is reaped automatically, so a crashed writer
/// does not block future sessions forever.
pub fn unique_session_id(cwd: &str, name: &str) -> (String, Reservation) {
    let slug = sanitize_name(name);
    let dir = session_dir(cwd);
    let _ = std::fs::create_dir_all(&dir);

    // Fail fast: if the directory is unwritable, skip the 10k probe loop.
    let dir_ok = dir.is_dir();

    for i in 1..10_000 {
        if !dir_ok {
            break;
        }
        let cand = if i == 1 {
            slug.clone()
        } else {
            format!("{slug}-{i}")
        };
        let json_path = dir.join(format!("{cand}.json"));
        let zst_path = dir.join(format!("{cand}.json.zst"));

        match try_reserve(&dir, &cand) {
            Ok(res) => {
                // The session may have appeared before this reservation.
                // Check only after owning the lock — no TOCTOU race.  Both
                // plaintext and retention-compressed forms occupy the id.
                if json_path.exists() || zst_path.exists() {
                    drop(res); // releases the lock
                    continue;
                }
                return (cand, res);
            }
            Err(()) => continue,
        }
    }
    // Fallback: nanosecond timestamp (very unlikely to collide).
    let fallback = format!(
        "{slug}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    // Last resort. Bounded: an unwritable session dir makes `try_reserve`
    // fail on EVERY attempt, and an unbounded retry loop would hard-hang the
    // app inside what looks like a pure id-picking call. After the bounded
    // tries, return the id unreserved — a `Reservation` whose lock file was
    // never created (its `Drop`'s `remove_file` is benign). That degrades to
    // the pre-reservation race behavior instead of never returning; the save
    // itself will surface the real filesystem error to the user.
    for _ in 0..8 {
        if let Ok(res) = try_reserve(&dir, &fallback) {
            return (fallback, res);
        }
    }
    let lock_path = dir.join(format!(".{fallback}.lock"));
    (
        fallback,
        Reservation {
            lock_path,
            pid: std::process::id(),
        },
    )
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
    let base = sessions_dir();
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_sessions(&path, &mut out, unix_style_paths);
            }
        }
    }
    out.retain(|m| m.error.is_some() || in_its_session_dir(&m.path, &m.cwd));
    out.sort_by_key(|m| std::cmp::Reverse(m.updated));
    out
}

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
///   timestamp. Because a live parent session can still retain and steer a
///   settled sub-agent after `Record::End`, every compression or purge acquires
///   the parent session's open-lock and re-inspects the transcript under it
///   first; if the parent session is open in any process, its sub-agent
///   transcripts are skipped. Transcripts named by `keep` are also left alone
///   entirely — see [`sweep_sessions_with_policy_keeping`].
/// - Files that cannot be parsed or carry no stored timestamp (`0` / absent)
///   are skipped rather than judged from filesystem mtime.
///
/// Best-effort throughout: acquires `sessions/.sweep.lock` for the entire pass
/// (skipping immediately if another live instance is sweeping), and any
/// per-file error (a busy open-lock, an unreadable file) skips that file while
/// the sweep continues.
pub fn sweep_sessions_with_policy(policy: &RetentionPolicy) {
    sweep_sessions_with_policy_keeping(policy, &HashSet::new());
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
    let base = sessions_dir();
    if !base.is_dir() {
        return;
    }
    let Some(_sweep_lock) = acquire_sweep_lock(&base) else {
        return;
    };
    // Legacy flat layout, then each per-cwd subdirectory. `subagents/` sits under
    // a cwd dir (not a direct child of base) and holds `.jsonl` files, so it is
    // swept by `sweep_subagents_dir` rather than as a session dir.
    let mut dirs = vec![base.clone()];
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
    sweep_sessions_with_policy(&RetentionPolicy {
        session_compress_after: compress_after,
        session_purge_after: purge_after,
        subagent_compress_after: None,
        subagent_purge_after: None,
        purge_named_sessions: false,
        keep_recent: 0,
        command_purge_after: None,
    });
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
/// based solely on their latest stored interaction timestamp (`Record::Start`,
/// `Record::Error`, `Record::End`). Legacy transcripts with no stored timestamp
/// are skipped.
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
            let Some(last_ts) = info.last_ts else {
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
            let Some(fresh_ts) = fresh.last_ts else {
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
    let (id, reservation) = crate::unique_session_id(&state.cwd, &state.name);
    // Take the per-session open-lock for the freshly-minted id, keyed by the
    // same directory the file lands in. `.ok()` degrades gracefully: the
    // brand-new id is unique, so a live open-lock for it is near-impossible;
    // if the acquire somehow can't take it we still save (just without the
    // extra guard) rather than erroring the user's first turn.
    let lock = crate::acquire_session_lock(&state.cwd, &id).ok();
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
    let Some(outcome) = mint_session(state)? else {
        return Ok(None);
    };
    // `persisted` consumes the state; `save_session` only holds a reference
    // (this is the once-per-session first-save path, not the per-round one), so
    // clone here.
    Session::new(state.clone().persisted()).save(&outcome.id, unix_style_paths)?;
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

/// Longest auto-derived session name, in characters. Long enough to stay
/// recognisable in the `/resume` picker, short enough that the name column does
/// not push the other columns off a narrow terminal.
pub const SESSION_NAME_MAX_CHARS: usize = 60;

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

/// Sanitize a session name to a single line stripped of control characters and
/// invisible/bidi formatting marks, trimmed, and capped at
/// [`SESSION_NAME_MAX_CHARS`]. Shared by sender and receiver so local and
/// peer/remote renames enforce identical rules.
pub fn sanitize_session_name(raw: &str) -> String {
    let filtered: String = raw
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{00ad}'
                        | '\u{061c}'
                        | '\u{180e}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2060}'..='\u{206f}'
                        | '\u{1bca0}'..='\u{1bca3}'
                        | '\u{1d173}'..='\u{1d17a}'
                        | '\u{fff9}'..='\u{fffb}'
                        | '\u{e0000}'..='\u{e007f}'
                        | '\u{feff}'
                )
        })
        .collect();
    // Trim before capping, so leading whitespace cannot swallow the word.
    filtered
        .trim()
        .chars()
        .take(SESSION_NAME_MAX_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EntryKind;
    use crate::MessageRole;
    use std::sync::Mutex;

    /// Global lock so env-var-dependent session tests don't race on HOME / XDG
    /// vars (std::env::set_var is not thread-safe in Rust tests).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn child_transcript_dir_nests_under_session() {
        // Both paths below are derived from $XDG_DATA_HOME, and `with_test_env`
        // swaps that process-global for other tests. Take the same lock: without
        // it a concurrent swap lands between the two calls and they disagree —
        // a latent race that only showed up once the suite grew enough to
        // reschedule around it.
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = child_transcript_dir("/home/me/proj", "My Session");
        // sessions/<cwd-slug>/subagents/<sanitized-id>
        assert!(dir.ends_with("subagents/my-session"), "got {dir:?}");
        assert!(
            dir.to_string_lossy().contains("home-me-proj"),
            "keyed by cwd slug: {dir:?}"
        );
        // Shares the session's per-cwd directory.
        assert!(dir.starts_with(session_dir("/home/me/proj")));
    }

    /// Run `f` with isolated `XDG_DATA_HOME` and `XDG_CONFIG_HOME` for its duration
    /// (via `hrdr_test_support::with_test_env`), under this module's [`ENV_LOCK`] so
    /// the path-derivation tests above never see either mid-swap.
    pub(super) fn with_test_env(f: impl FnOnce(&tempfile::TempDir)) {
        let _lock = ENV_LOCK.lock().unwrap();
        hrdr_test_support::with_test_env(f);
    }

    /// A saveable state: one user message, named, rooted at `cwd`.
    pub(super) fn state(name: &str, cwd: &str) -> SessionState {
        SessionState {
            name: name.to_string(),
            model: "local://model".parse().unwrap(),
            base_url: "http://x/v1".to_string(),
            cwd: cwd.to_string(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        }
    }

    /// A run recorded at spawn is still there after the session file is written
    /// and read back — the pointer, not just a label, so a resume can find its
    /// transcript.
    #[test]
    fn a_recorded_subagent_run_survives_a_save_and_load() {
        with_test_env(|_tmp| {
            let mut st = state("runs", "/home/me/proj");
            st.subagent_runs = vec![PersistedSubagentRun {
                spawn_bg_id: 2,
                label: "sub-task".into(),
                transcript_dir: PathBuf::from("/home/me/proj/subagents/abc"),
                transcript_stem: "003-sub-task".into(),
                cwd: PathBuf::from("/home/me/proj"),
                ..Default::default()
            }];
            Session::new(st.clone()).save("runs", true).unwrap();
            let loaded = Session::load_path(&session_dir("/home/me/proj").join("runs.json"), true)
                .expect("the session file loads");
            assert_eq!(
                loaded.state.subagent_runs, st.subagent_runs,
                "the run's pointer is in the file, not just in memory"
            );
        });
    }

    /// A run's transcript is resolved from its **dir + stem**, so a `.json` and the
    /// `.json.zst` retention may have compressed it to both resolve, and a purged
    /// one resolves to nothing rather than to a path that is not there.
    #[test]
    fn a_runs_transcript_resolves_plain_compressed_or_not_at_all() {
        with_test_env(|tmp| {
            let dir = tmp.path().join("subagents/session-id");
            std::fs::create_dir_all(&dir).unwrap();
            let run = PersistedSubagentRun {
                transcript_dir: dir.clone(),
                transcript_stem: "000-explore".into(),
                // A hint that names nothing on disk: resolution must not use it.
                snapshot: Some(dir.join("somewhere-else.json")),
                ..Default::default()
            };
            assert_eq!(run.resolve_transcript(), None, "nothing written yet");

            let json = dir.join("000-explore.json");
            std::fs::write(&json, b"{}").unwrap();
            assert_eq!(run.resolve_transcript(), Some(json.clone()));

            // Retention compressed it: the plain file is gone, the `.zst` is it.
            let zst = dir.join("000-explore.json.zst");
            std::fs::write(&zst, b"not really zstd").unwrap();
            std::fs::remove_file(&json).unwrap();
            assert_eq!(
                run.resolve_transcript(),
                Some(zst),
                "a compressed transcript is still the run's transcript"
            );

            // Both gone: purged, and the row must say so rather than point at air.
            std::fs::remove_file(dir.join("000-explore.json.zst")).unwrap();
            assert_eq!(run.resolve_transcript(), None);
            assert!(
                matches!(run.load(true), Ok(None)),
                "a purged run loads as gone, not as an error"
            );
        });
    }

    /// A run that crashed mid-run never wrote its `.json` — the snapshot is
    /// saved only when a run settles — but its `.jsonl` is appended as it goes.
    /// The restore folds that and shows what the run had emitted; "gone" is kept
    /// for a run with neither file, and for a snapshot whose jsonl is missing and
    /// whose folded transcript is empty.
    #[test]
    fn a_run_that_crashed_mid_run_restores_from_its_jsonl() {
        with_test_env(|tmp| {
            let dir = tmp.path().join("subagents/session-id");
            std::fs::create_dir_all(&dir).unwrap();
            let run = PersistedSubagentRun {
                transcript_dir: dir.clone(),
                transcript_stem: "000-explore".into(),
                ..Default::default()
            };
            assert!(
                matches!(run.load(true), Ok(None)),
                "no file at all is gone, not an error"
            );

            // The crash trail: a start frame and one text record, and no snapshot.
            let jsonl = dir.join("000-explore.jsonl");
            let mut body = String::new();
            for record in [
                crate::transcript_log::Record::Start {
                    model: "local://model".into(),
                    label: "explore".into(),
                    prompt: "audit the auth module".into(),
                    ts: 0,
                },
                crate::transcript_log::Record::Text {
                    chunk: "the token leak is in auth.rs:42".into(),
                },
            ] {
                body.push_str(&serde_json::to_string(&record).unwrap());
                body.push('\n');
            }
            std::fs::write(&jsonl, body).unwrap();

            let restored = run
                .load(true)
                .expect("the jsonl reads")
                .expect("a crashed run keeps the history it emitted");
            assert!(
                restored.state.transcript.iter().any(|e| matches!(
                    &e.kind,
                    crate::EntryKind::Assistant(t) if t.contains("auth.rs:42")
                )),
                "the run's own output is shown: {:?}",
                restored.state.transcript
            );

            // A snapshot whose jsonl is gone and whose transcript is empty shows
            // nothing: that is gone, not an empty pane claiming a history.
            std::fs::remove_file(&jsonl).unwrap();
            Session::new(SessionState {
                name: "explore".into(),
                ..Default::default()
            })
            .save_to_path(&dir.join("000-explore.json"), true)
            .unwrap();
            assert!(
                matches!(run.load(true), Ok(None)),
                "a history-less snapshot is gone"
            );
        });
    }

    /// A session first named after a compaction must not take its name from the
    /// summary — the summary is user-role but is not the user speaking, and
    /// neither is a nudge or a detached sub-agent report. Named from the first
    /// real user turn only; falls back to `"untitled"` when there is none.
    #[test]
    fn session_name_skips_compaction_summary_and_other_synthetic_user_roles() {
        let summary = Message {
            role: MessageRole::User,
            content: Some("This conversation was compacted…".to_string()),
            reasoning_content: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
            attachments: vec![],
            origin: crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        let nudge = Message {
            origin: crate::MessageOrigin::Nudge,
            ..summary.clone()
        };
        assert_eq!(
            session_name_from(&[summary.clone(), Message::user("Deploy the fix")]),
            Some("Deploy the fix".to_string()),
            "the summary does not name the session; the first real user turn does"
        );
        assert_eq!(
            session_name_from(&[nudge, summary.clone(), Message::user("Ship it")]),
            Some("Ship it".to_string())
        );
        assert_eq!(
            session_name_from(&[summary]),
            None,
            "no real user turn → no derived name; the caller supplies the default"
        );
    }

    /// The default session name is the working directory's basename, so an
    /// unnamed session reads "my-app" in the `/resume` picker instead of
    /// "untitled" — "untitled" survives only for a cwd with no basename.
    #[test]
    fn default_session_name_is_the_cwd_basename() {
        assert_eq!(default_session_name("/home/me/Projects/my-app"), "my-app");
        assert_eq!(default_session_name("/home/me/My Project"), "My Project");
        assert_eq!(default_session_name("/"), "untitled");
        assert_eq!(default_session_name(""), "untitled");
    }

    /// The default name is capped like the message-derived one: a long directory
    /// name must not push the `/resume` picker's other columns off a narrow
    /// terminal.
    #[test]
    fn default_session_name_caps_a_long_directory_name() {
        let long = "x".repeat(SESSION_NAME_MAX_CHARS + 20);
        let name = default_session_name(&format!("/home/me/{long}"));
        assert_eq!(name.chars().count(), SESSION_NAME_MAX_CHARS);
        assert_eq!(name, "x".repeat(SESSION_NAME_MAX_CHARS));
    }

    /// Async endpoint/catalog warnings are `Notice` entries, which `persisted()`
    /// strips — so they never persist and cannot accrete a fresh copy across
    /// save/resume cycles (the Task 6 diagnostics invariant).
    #[test]
    fn async_warning_notices_do_not_persist_or_accrete() {
        let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
        let mut s = state("Chat", "/tmp/p");
        s.transcript = vec![
            Entry::at(EntryKind::User("hi".into()), t),
            Entry::at(
                EntryKind::Notice("Showing built-in ChatGPT models.".into()),
                t,
            ),
        ];
        // Save strips the async-warning Notice; the User entry is kept.
        let saved = s.persisted();
        let notices = |st: &SessionState| {
            st.transcript
                .iter()
                .filter(|e| matches!(e.kind, EntryKind::Notice(_)))
                .count()
        };
        assert_eq!(notices(&saved), 0, "async warnings are not persisted");
        assert_eq!(
            saved
                .transcript
                .iter()
                .filter(|e| matches!(e.kind, EntryKind::User(_)))
                .count(),
            1
        );
        // Resume restores `saved`; a fresh warning is added at runtime and it is
        // re-saved — still no accreted warnings.
        let mut resumed = saved.clone();
        resumed.transcript.push(Entry::at(
            EntryKind::Notice("Showing built-in ChatGPT models.".into()),
            t,
        ));
        assert_eq!(
            notices(&resumed.persisted()),
            0,
            "warnings do not accrete across resume cycles"
        );
    }

    /// `save_to_path` writes to an explicit file (creating parent dirs) and the
    /// state round-trips back through `load_path` — the sub-agent snapshot
    /// primitive. It carries **messages + metadata** (the model context, which
    /// the jsonl cannot reconstruct); the sub-agent's *transcript* is its own
    /// sibling jsonl, not this snapshot, so it is deliberately absent here.
    #[test]
    fn save_to_path_round_trips_through_load_path() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("subagents").join("000-probe.json");
        let mut s = state("Sub Agent", "/tmp/proj");
        // A snapshot taken with a live in-memory transcript still writes none of it
        // to the `.json`: the transcript is not part of the snapshot's serde shape.
        s.transcript = vec![Entry::now(EntryKind::Tool {
            id: "call_1".into(),
            name: "read".into(),
            args: "{\"path\":\"x\"}".into(),
            result: "ok".into(),
            ok: true,
            done: true,
        })];
        Session::new(s.clone())
            .save_to_path(&path, true)
            .expect("save_to_path writes the file and creates parent dirs");
        assert!(path.exists(), "the explicit-path file was written");

        let loaded = Session::load_path(&path, true).expect("round-trips back");
        assert_eq!(loaded.state.name, "Sub Agent");
        assert_eq!(loaded.state.cwd, "/tmp/proj");
        // Model context — what a relaunch resumes from — survives verbatim.
        assert_eq!(loaded.state.messages.len(), 1);
        assert_eq!(loaded.state.messages[0].role, MessageRole::User);
        // The transcript is NOT in the snapshot; no sibling jsonl exists here, so
        // it loads empty. (Its own round-trip is pinned by the transcript_log
        // tests and `roundtrip_audit::transcript_rebuilds_from_the_sibling_jsonl`.)
        assert!(
            loaded.state.transcript.is_empty(),
            "the transcript is the sibling jsonl's, not the snapshot's"
        );
    }

    // ── sanitize_name ─────────────────────────────────────────────────────────

    #[test]
    fn sanitize_name_lowercases_and_slugifies() {
        assert_eq!(sanitize_name("Hello World"), "hello-world");
        assert_eq!(sanitize_name("  UPPER  "), "upper");
        assert_eq!(sanitize_name("foo/bar.baz"), "foo-bar-baz");
    }

    #[test]
    fn sanitize_name_fallback_on_empty() {
        assert_eq!(sanitize_name(""), "session");
        assert_eq!(sanitize_name("!!!"), "session");
    }

    #[test]
    fn sanitize_name_caps_at_48_chars() {
        let long = "a".repeat(100);
        assert!(
            sanitize_name(&long).len() <= 48,
            "sanitized name must be ≤48 chars"
        );
    }

    // ── save / load round-trip ────────────────────────────────────────────────

    /// A state written to disk loads back identically — transcript entries with
    /// their timestamps, usage counters, todos and all. This is the whole point
    /// of the design: save is a serialize, load is an assignment.
    #[test]
    fn a_state_round_trips_through_a_file() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let mut st = state("Round Trip", &cwd);
            // Entry times persist as whole unix seconds; use one so the
            // comparison below isn't defeated by dropped sub-second precision.
            let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
            st.transcript = vec![
                Entry::at(EntryKind::User("hi".into()), t),
                Entry::at(
                    EntryKind::Reasoning {
                        text: "hmm".into(),
                        took_ms: Some(900),
                    },
                    t,
                ),
                Entry::at(EntryKind::Assistant("hello".into()), t),
                Entry::at(EntryKind::Stats("✓ 1 tok".into()), t),
            ];
            st.usage = SessionUsage {
                tokens_in: 10,
                tokens_out: 5,
                cost_usd: 0.25,
                cost_partial: false,
                last_prompt_tokens: Some(10),
                last_completion_tokens: Some(5),
                context_window: Some(1000),
                ..Default::default()
            };
            Session::new(st.clone()).save("round-trip", true).unwrap();

            let back = Session::load(&cwd, "round-trip", true).unwrap().state;
            // The transcript lives in the sibling jsonl, not the `.json`; `save`
            // wrote no jsonl here, so it comes back empty. Its own round-trip is
            // pinned by `roundtrip_audit::transcript_rebuilds_from_the_sibling_jsonl`.
            assert!(
                back.transcript.is_empty(),
                "transcript is not embedded in the .json"
            );
            assert_eq!(back.usage, st.usage, "token counters");
            assert_eq!(back.messages.len(), 1);
            assert_eq!(
                back.id.as_deref(),
                Some("round-trip"),
                "id from the filename"
            );
        });
    }

    #[test]
    fn save_preserves_created_via_cache_without_rereading_the_file() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let st = state("Cache Created", &cwd);
            let original = Session {
                version: SESSION_VERSION,
                created: 1_700_000_000,
                updated: 1_700_000_000,
                state: st.clone(),
            };
            let path = original.save("cache-created", true).unwrap();
            assert_eq!(
                Session::load_path(&path, true).unwrap().created,
                1_700_000_000,
                "first save wrote the given created time"
            );

            // Remove the file: a save that fell back to re-reading the
            // previous file to preserve `created` would find nothing and
            // mint a fresh timestamp instead.
            std::fs::remove_file(&path).unwrap();

            // A brand-new `Session` (as every autosave builds via
            // `Session::new`) for the same state/id — its own `created` is
            // whatever `Session::new` mints; `save` must still recover the
            // ORIGINAL time from the cache, not the fresh one.
            let fresh = Session::new(st);
            assert_ne!(
                fresh.created, 1_700_000_000,
                "sanity: Session::new did not coincidentally mint the same time"
            );
            fresh.save("cache-created", true).unwrap();

            let back = Session::load_path(&path, true).unwrap();
            assert_eq!(
                back.created, 1_700_000_000,
                "the cached creation time survived even with the file gone"
            );
        });
    }

    /// A restored entry gets its render hash rebuilt. It is derived state, so it is
    /// not persisted — and a zeroed one makes the renderer's cache key
    /// `(index, content_hash, …)` degenerate: the content half becomes a constant
    /// across the whole restored transcript, leaving only the index to tell two
    /// entries apart. Any future path that shifts an index without clearing the cache
    /// would then render one restored message as another.
    #[test]
    fn restoring_rebuilds_the_render_hashes() {
        let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
        let raw = SessionState {
            transcript: vec![
                // As they arrive from serde: content present, hash zeroed.
                Entry {
                    content_hash: 0,
                    ..Entry::at(EntryKind::User("first".into()), t)
                },
                Entry {
                    content_hash: 0,
                    ..Entry::at(EntryKind::User("second".into()), t)
                },
            ],
            ..Default::default()
        };
        let st = raw.restored();
        assert!(
            st.transcript.iter().all(|e| e.content_hash != 0),
            "every restored entry carries its own hash again"
        );
        assert_ne!(
            st.transcript[0].content_hash, st.transcript[1].content_hash,
            "and different content still hashes differently — which is the whole \
             point of the cache key"
        );
        assert_eq!(
            st.transcript[0].content_hash,
            Entry::at(EntryKind::User("first".into()), t).content_hash,
            "a restored entry hashes exactly like a freshly built one"
        );
    }

    /// A tool call left running at save time is settled on restore — nothing can
    /// finish it now, and a running block would spin its spinner forever.
    #[test]
    fn restoring_settles_an_unfinished_tool_call() {
        let running = Entry::tool_running("c1", "bash", "{}");
        let st = SessionState {
            transcript: vec![running],
            ..Default::default()
        }
        .restored();
        let EntryKind::Tool { ok, done, .. } = &st.transcript[0].kind else {
            panic!("not a tool");
        };
        assert!(*done && !*ok, "settled as finished-and-failed");
    }

    /// Only conversations with a user message are worth saving.
    #[test]
    fn is_saveable_requires_a_user_message() {
        assert!(!SessionState::default().is_saveable());
        let assistant_only = SessionState {
            messages: vec![Message::assistant("hi")],
            ..Default::default()
        };
        assert!(!assistant_only.is_saveable());
        assert!(state("x", "/tmp/x").is_saveable());
    }

    /// `sync_from` pulls in the agent-owned mirrors and derives a name when the
    /// session hasn't got one yet, following the configured naming policy.
    #[test]
    fn sync_from_refreshes_the_agent_owned_mirrors() {
        // `Cwd` names after the working directory even when a user message exists.
        let mut st = SessionState::default();
        st.sync_from(
            vec![Message::user("first line")],
            vec![],
            vec![],
            vec![],
            "/tmp/p".into(),
            SessionNaming::Cwd,
            Some(PersistedAcpSession {
                provider: "agy".into(),
                session_id: "sess-1".into(),
                reported_cost: Default::default(),
            }),
        );
        assert_eq!(st.cwd, "/tmp/p");
        assert_eq!(st.messages.len(), 1);
        assert_eq!(st.name, "p", "Cwd names after the working directory");
        assert_eq!(
            st.acp_session,
            Some(PersistedAcpSession {
                provider: "agy".into(),
                session_id: "sess-1".into(),
                reported_cost: Default::default(),
            })
        );

        // `Msg` names from the first user turn.
        let mut st = SessionState::default();
        st.sync_from(
            vec![Message::user("first line")],
            vec![],
            vec![],
            vec![],
            "/tmp/p".into(),
            SessionNaming::Msg,
            None,
        );
        assert_eq!(
            st.name, "first line",
            "Msg names derived from the first user message"
        );

        // An existing name is never overwritten (a `/rename` must stick).
        st.name = "Kept".into();
        st.sync_from(
            vec![Message::user("other")],
            vec![],
            vec![],
            vec![],
            "/tmp/p".into(),
            SessionNaming::Msg,
            None,
        );
        assert_eq!(st.name, "Kept");

        // No conversation-derived name → the default is the cwd's basename.
        st.name = String::new();
        st.sync_from(
            vec![],
            vec![],
            vec![],
            vec![],
            "/tmp/my-proj".into(),
            SessionNaming::Msg,
            None,
        );
        assert_eq!(st.name, "my-proj", "default name is the cwd basename");

        // Both policies fall back to `untitled` for a bare root cwd.
        let mut st = SessionState::default();
        st.sync_from(
            vec![Message::user("first line")],
            vec![],
            vec![],
            vec![],
            "/".into(),
            SessionNaming::Cwd,
            None,
        );
        assert_eq!(st.name, "untitled", "Cwd with no basename");
        let mut st = SessionState::default();
        st.sync_from(
            vec![],
            vec![],
            vec![],
            vec![],
            "/".into(),
            SessionNaming::Msg,
            None,
        );
        assert_eq!(st.name, "untitled", "Msg with no message and no basename");
    }

    // ── unique_session_id ─────────────────────────────────────────────────────

    #[test]
    fn unique_session_id_returns_plain_slug_when_dir_absent() {
        let (id, _res) = unique_session_id("/nonexistent/hrdr/test/path/12345", "my session");
        assert_eq!(id, "my-session");
    }

    /// The round journal's whole contract: rounds appended after a full save
    /// come back on load, in order; a full save folds them in and drops the
    /// journal; a journal that does not extend the file on disk — a stale one
    /// left by a crash — is never replayed; and a torn last line ends the
    /// replay at the last whole round.
    #[test]
    fn round_journal_replays_only_onto_the_history_it_extends() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("proj").to_string_lossy().to_string();
            let mut st = state("rounds", &cwd);
            Session::new(st.clone()).save("rounds", true).unwrap();
            let base = st.messages.clone();
            let round = |text: &str| vec![Message::assistant(text)];

            Session::append_journal(
                &cwd,
                "rounds",
                base.len(),
                &journal_anchor(&base),
                true,
                &round("one"),
                true,
            )
            .unwrap();
            Session::append_journal(
                &cwd,
                "rounds",
                base.len(),
                &journal_anchor(&base),
                false,
                &round("two"),
                true,
            )
            .unwrap();
            let loaded = Session::load(&cwd, "rounds", true).unwrap();
            let texts: Vec<_> = loaded
                .state
                .messages
                .iter()
                .map(|m| m.content.clone().unwrap_or_default())
                .collect();
            assert_eq!(texts, ["hi", "one", "two"]);

            // A torn tail — a crash mid-append — ends the replay cleanly.
            let journal = journal_file(&session_dir(&cwd), "rounds");
            std::fs::OpenOptions::new()
                .append(true)
                .open(&journal)
                .unwrap()
                .write_all(b"{\"messages\":[{\"role\":\"assi")
                .unwrap();
            assert_eq!(
                Session::load(&cwd, "rounds", true)
                    .unwrap()
                    .state
                    .messages
                    .len(),
                3
            );

            // A full save folds the rounds in and drops the journal.
            st.messages = loaded.state.messages.clone();
            Session::new(st.clone()).save("rounds", true).unwrap();
            assert!(!journal.exists());

            // A stale journal for an older base is never replayed onto this one.
            Session::append_journal(
                &cwd,
                "rounds",
                base.len(),
                &journal_anchor(&base),
                true,
                &round("stale"),
                true,
            )
            .unwrap();
            assert_eq!(
                Session::load(&cwd, "rounds", true)
                    .unwrap()
                    .state
                    .messages
                    .len(),
                3
            );
        });
    }

    #[test]
    fn unique_session_id_appends_suffix_on_collision() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let (id, _res) = unique_session_id(&cwd, "chat");
            assert_eq!(id, "chat");
            Session::new(state("chat", &cwd))
                .save("chat", true)
                .unwrap();
            let (id, _res) = unique_session_id(&cwd, "chat");
            assert_eq!(id, "chat-2");
        });
    }

    /// The lock file created by `unique_session_id` is released by the
    /// [`Reservation`] guard's drop, not by `Session::save`: a save that deletes
    /// the lock by path would delete a lock a second instance had reclaimed.
    #[test]
    fn reservation_lock_survives_save_and_cleans_up_on_drop() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            let _ = std::fs::create_dir_all(&dir);

            let (id, reservation) = unique_session_id(&cwd, "cleanup test");
            assert_eq!(id, "cleanup-test");
            let lock = dir.join(".cleanup-test.lock");
            assert!(lock.exists(), "lock file exists after reservation");

            // Save leaves the lock in place; the guard releases it.
            Session::new(state("cleanup", &cwd))
                .save(&id, true)
                .unwrap();
            assert!(lock.exists(), "save must not remove the reservation lock");
            drop(reservation);
            assert!(!lock.exists(), "the reservation drop removed the lock");
        });
    }

    /// `mint_session` claims the id, the open-lock and the reservation WITHOUT
    /// writing a file — the synchronous half of `save_session` a frontend needs
    /// on the UI thread before the two-fsync write can go off-thread.
    #[test]
    fn mint_session_claims_without_writing() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let st = state("chat", &cwd);
            let Some(outcome) = mint_session(&st).unwrap() else {
                panic!("a saveable state mints");
            };
            assert_eq!(outcome.id, "chat");
            assert!(outcome.first_save, "the first mint reports first_save");
            assert!(
                outcome.open_lock.is_some(),
                "the open-lock is taken at mint time"
            );
            assert!(
                outcome.reservation.is_some(),
                "the id is reserved at mint time"
            );
            let dir = session_dir(&cwd);
            let lock = dir.join(".chat.lock");
            assert!(lock.exists(), "reservation lock written at mint");
            assert!(
                !dir.join("chat.json").exists(),
                "mint writes no session file"
            );

            // Holding the reservation blocks a second instance minting the same
            // id…
            let (second, _res2) = unique_session_id(&cwd, "chat");
            assert_eq!(second, "chat-2");
            // …and the write leaves the reservation lock in place — releasing it
            // is the Reservation guard's pid-guarded Drop, not `save`'s job
            // (a save that deleted the lock by path would delete a lock a second
            // instance had reclaimed).
            Session::new(st.persisted())
                .save(&outcome.id, true)
                .unwrap();
            assert!(lock.exists(), "save must not remove the reservation lock");
            // Dropping the outcome (with its reservation) releases it, and only
            // because the lock still names this process's pid.
            drop(outcome);
            assert!(!lock.exists(), "the reservation drop removed the lock");
        });
    }

    /// `mint_session` on a state that already has an id is a no-op write-wise:
    /// the id comes back as-is, nothing is re-reserved.
    #[test]
    fn mint_session_on_an_ided_state_is_not_a_first_save() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let mut st = state("chat", &cwd);
            st.id = Some("chat".to_string());
            let Some(outcome) = mint_session(&st).unwrap() else {
                panic!("a saveable state mints");
            };
            assert_eq!(outcome.id, "chat");
            assert!(!outcome.first_save);
            assert!(outcome.open_lock.is_none(), "nothing new to lock");
            assert!(outcome.reservation.is_none(), "nothing new to reserve");
            let dir = session_dir(&cwd);
            assert!(
                !dir.join(".chat.lock").exists(),
                "no reservation lock created for an already-ided state"
            );
        });
    }

    /// Two reservations without an intervening save produce different ids
    /// (the second process would get the next suffix).
    #[test]
    fn unique_session_id_two_reservations_get_different_ids() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let (first, _res1) = unique_session_id(&cwd, "multi");
            let (second, _res2) = unique_session_id(&cwd, "multi");
            assert_eq!(first, "multi");
            assert_eq!(second, "multi-2", "second reservation gets next suffix");
        });
    }

    #[test]
    fn read_diagnostics_style_only_the_path_operand() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(r"read\diagnostics");
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.json");
        let broken = dir.join("broken.json");
        let json = r#"{"version":"C:\\reason\\unchanged"}"#;
        std::fs::write(&broken, json).unwrap();
        let json_reason = serde_json::from_str::<Session>(json)
            .unwrap_err()
            .to_string();
        assert!(json_reason.contains(r"\\reason"), "{json_reason}");
        let compressed = dir.join("broken.json.zst");
        std::fs::write(&compressed, b"not a zstd stream").unwrap();
        let mut decoded = String::new();
        let zstd_reason =
            zstd::stream::read::Decoder::new(std::fs::File::open(&compressed).unwrap())
                .unwrap()
                .read_to_string(&mut decoded)
                .unwrap_err()
                .to_string();
        let os_reason = std::fs::File::open(&missing).unwrap_err().to_string();
        let invalid_utf8 = dir.join("invalid-utf8.json");
        std::fs::write(&invalid_utf8, [0xff]).unwrap();
        let read_reason = std::fs::read_to_string(&invalid_utf8)
            .unwrap_err()
            .to_string();
        for style in [true, false] {
            for (path, context, reason) in [
                (&missing, "opening", &os_reason),
                (&broken, "parsing", &json_reason),
                (&compressed, "decompressing", &zstd_reason),
                (&invalid_utf8, "reading", &read_reason),
            ] {
                let expected = format!(
                    "{context} {}: {reason}",
                    hrdr_tools::display_path(path, style)
                );
                assert_eq!(
                    format!("{:#}", Session::load_path(path, style).unwrap_err()),
                    expected
                );
                let Err(OpenError::Load(err)) = Session::open_path(path, style) else {
                    panic!("an invalid file must fail to load after taking its lock");
                };
                assert_eq!(format!("{err:#}"), expected);
                let id = session_id_from_path(path).unwrap();
                let lock =
                    acquire_open_lock(&dir, &id).expect("load failure releases the open-lock");
                drop(lock);
                let err = Session::fork("raw\\cwd", path, style).unwrap_err();
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "reading {}: {expected}",
                        hrdr_tools::display_path(path, style)
                    )
                );
            }
        }
    }

    // ── file size limit ────────────────────────────────────────────────────────

    /// A session file exceeding `MAX_SESSION_FILE_BYTES` is rejected with a
    /// clear error message mentioning the limit.
    #[test]
    fn load_path_rejects_oversized_file() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("p");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();
            Session::new(state("big", &cwd)).save("big", true).unwrap();
            let path = session_dir(&cwd).join("big.json");

            // Stretch the file past the limit by appending junk.
            let padding = " ".repeat(MAX_SESSION_FILE_BYTES as usize + 1);
            std::fs::write(&path, &padding).unwrap();
            let compressed = path.with_extension("json.zst");
            std::fs::write(
                &compressed,
                zstd::encode_all(padding.as_bytes(), 0).unwrap(),
            )
            .unwrap();

            for style in [true, false] {
                let err = Session::load_path(&path, style).unwrap_err();
                let msg = format!("{err:#}");
                assert!(
                    msg.contains("100.0 MiB"),
                    "error mentions size limit: {msg}"
                );
                assert!(
                    msg.contains(&hrdr_tools::display_path(&path, style)),
                    "error names the file: {msg}"
                );
                assert_eq!(
                    Session::load_path(&compressed, style)
                        .unwrap_err()
                        .to_string(),
                    format!(
                        "session file {} exceeds the {:.1} MiB limit",
                        hrdr_tools::display_path(&compressed, style),
                        MAX_SESSION_FILE_BYTES as f64 / (1024.0 * 1024.0)
                    )
                );
            }
        });
    }

    /// A normal-sized session file loads without error (the limit is generous
    /// and only blocks pathologically large files).
    #[test]
    fn load_path_accepts_small_file() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            Session::new(state("small", &cwd))
                .save("small", true)
                .unwrap();
            let loaded = Session::load(&cwd, "small", true).unwrap();
            assert_eq!(loaded.state.name, "small");
        });
    }

    // ── retention: compress / purge sweep ─────────────────────────────────────

    /// Backdate a file's mtime by `secs_old` seconds.
    fn age_file(path: &Path, secs_old: u64) {
        let ts = hrdr_tools::unix_now().saturating_sub(secs_old);
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(ts);
        std::fs::set_times(path, std::fs::FileTimes::new().set_modified(mtime)).unwrap();
    }

    /// Save a session whose stored `created`/`updated` timestamps are backdated
    /// by `secs_old` seconds (while its filesystem mtime remains fresh).
    fn save_aged_session(st: SessionState, id: &str, secs_old: u64) -> PathBuf {
        let ts = hrdr_tools::unix_now().saturating_sub(secs_old);
        Session {
            version: SESSION_VERSION,
            created: ts,
            updated: ts,
            state: st,
        }
        .save(id, true)
        .unwrap()
    }

    #[test]
    fn compress_then_load_round_trips_and_preserves_mtime() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let mut st = state("Chat", &cwd);
            st.named_by_user = true;
            Session::new(st).save("rt", true).unwrap();
            let json = session_file_path(&cwd, "rt");
            age_file(&json, 100_000);
            let before = std::fs::metadata(&json).unwrap().modified().unwrap();

            compress_session_file(&json).unwrap();

            let zst = json.with_extension("json.zst");
            assert!(!json.exists(), "plaintext removed");
            assert!(zst.exists(), "compressed written");
            let after = std::fs::metadata(&zst).unwrap().modified().unwrap();
            assert_eq!(
                before
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                after
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                "compression preserves mtime (the purge clock)"
            );
            // Decodes transparently; id is derived without the `.json.zst` tail.
            let loaded = Session::load_path(&zst, true).unwrap();
            assert_eq!(loaded.state.name, "Chat");
            assert!(loaded.state.named_by_user);
            assert_eq!(loaded.state.id.as_deref(), Some("rt"));
        });
    }

    #[test]
    fn sweep_compresses_idle_and_purges_old_auto_named() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            // (a) auto-named, older than a month → purged.
            save_aged_session(state("old-auto", &cwd), "old-auto", month + 1000);
            // (b) user-named, older than a month → kept, but compressed.
            let mut named = state("kept", &cwd);
            named.named_by_user = true;
            save_aged_session(named, "old-named", month + 1000);
            // (c) auto-named, older than a week but not a month → compressed only.
            save_aged_session(state("weekish", &cwd), "weekish", week + 1000);
            // (d) fresh → untouched.
            Session::new(state("fresh", &cwd))
                .save("fresh", true)
                .unwrap();

            sweep_sessions(Some(week), Some(month));

            let p = |id: &str| session_file_path(&cwd, id);
            let z = |id: &str| p(id).with_extension("json.zst");
            assert!(
                !p("old-auto").exists() && !z("old-auto").exists(),
                "old auto-named session purged"
            );
            assert!(
                !p("old-named").exists() && z("old-named").exists(),
                "old user-named session kept but compressed"
            );
            assert!(
                !p("weekish").exists() && z("weekish").exists(),
                "week-old session compressed, not purged"
            );
            assert!(
                p("fresh").exists() && !z("fresh").exists(),
                "fresh session untouched"
            );
            assert_eq!(
                Session::load_path(&z("old-named"), true)
                    .unwrap()
                    .state
                    .name,
                "kept"
            );
        });
    }

    #[test]
    fn sweep_policy_purge_named_sessions_controls_user_named_purge() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            let mut named_keep = state("named-keep", &cwd);
            named_keep.named_by_user = true;
            save_aged_session(named_keep, "named-keep", month + 1000);

            // purge_named_sessions: false → kept, but compressed.
            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: Some(week),
                session_purge_after: Some(month),
                subagent_compress_after: None,
                subagent_purge_after: None,
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            });

            let p = |id: &str| session_file_path(&cwd, id);
            let z = |id: &str| p(id).with_extension("json.zst");
            assert!(
                !p("named-keep").exists() && z("named-keep").exists(),
                "user-named session kept and compressed when purge_named_sessions is false"
            );

            // purge_named_sessions: true → expired user-named session is purged.
            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: Some(week),
                session_purge_after: Some(month),
                subagent_compress_after: None,
                subagent_purge_after: None,
                purge_named_sessions: true,
                keep_recent: 0,
                command_purge_after: None,
            });
            assert!(
                !p("named-keep").exists() && !z("named-keep").exists(),
                "user-named session purged when purge_named_sessions is true"
            );
        });
    }

    #[test]
    fn sweep_policy_keep_recent_protects_across_cwds_and_still_compresses() {
        with_test_env(|tmp| {
            let cwd_a = tmp.path().join("proj-a").to_string_lossy().to_string();
            let cwd_b = tmp.path().join("proj-b").to_string_lossy().to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            // Five expired sessions spread across two cwds, ordered newest to oldest:
            // s1 (month+100, cwd_a), s2 (month+200, cwd_b), s3 (month+300, cwd_a),
            // s4 (month+400, cwd_b), s5 (month+500, cwd_a).
            save_aged_session(state("s1", &cwd_a), "s1", month + 100);
            save_aged_session(state("s2", &cwd_b), "s2", month + 200);
            save_aged_session(state("s3", &cwd_a), "s3", month + 300);
            save_aged_session(state("s4", &cwd_b), "s4", month + 400);
            save_aged_session(state("s5", &cwd_a), "s5", month + 500);

            // keep_recent: 2 protects s1 and s2 globally, purges s3..s5, and
            // still compresses s1 and s2 since they are older than compress_after.
            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: Some(week),
                session_purge_after: Some(month),
                subagent_compress_after: None,
                subagent_purge_after: None,
                purge_named_sessions: false,
                keep_recent: 2,
                command_purge_after: None,
            });

            let p = |cwd: &str, id: &str| session_file_path(cwd, id);
            let z = |cwd: &str, id: &str| p(cwd, id).with_extension("json.zst");

            assert!(
                !p(&cwd_a, "s1").exists() && z(&cwd_a, "s1").exists(),
                "most recent session s1 protected from purge and compressed"
            );
            assert!(
                !p(&cwd_b, "s2").exists() && z(&cwd_b, "s2").exists(),
                "second most recent session s2 (different cwd) protected and compressed"
            );
            assert!(
                !p(&cwd_a, "s3").exists() && !z(&cwd_a, "s3").exists(),
                "s3 beyond keep_recent purged"
            );
            assert!(
                !p(&cwd_b, "s4").exists() && !z(&cwd_b, "s4").exists(),
                "s4 beyond keep_recent purged"
            );
            assert!(
                !p(&cwd_a, "s5").exists() && !z(&cwd_a, "s5").exists(),
                "s5 beyond keep_recent purged"
            );

            // keep_recent: 0 disables the floor and purges the remaining expired ones.
            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: Some(week),
                session_purge_after: Some(month),
                subagent_compress_after: None,
                subagent_purge_after: None,
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            });
            assert!(
                !p(&cwd_a, "s1").exists() && !z(&cwd_a, "s1").exists(),
                "s1 purged once keep_recent is 0"
            );
            assert!(
                !p(&cwd_b, "s2").exists() && !z(&cwd_b, "s2").exists(),
                "s2 purged once keep_recent is 0"
            );
        });
    }

    #[test]
    fn sweep_policy_keep_recent_dedups_by_session_id_and_ignores_foreign_files() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            // Three expired valid sessions: s1 (newest), s2, s3 (oldest).
            let s1_json = save_aged_session(state("s1", &cwd), "s1", month + 100);
            // Also place a stale compressed sibling for s1 so both `.json` and
            // `.json.zst` exist simultaneously — must count as ONE keep_recent slot.
            let s1_bytes = std::fs::read(&s1_json).unwrap();
            let s1_zst = s1_json.with_extension("json.zst");
            std::fs::write(&s1_zst, zstd::stream::encode_all(&s1_bytes[..], 3).unwrap()).unwrap();

            save_aged_session(state("s2", &cwd), "s2", month + 200);
            save_aged_session(state("s3", &cwd), "s3", month + 300);

            // A foreign/unsanitized `.json` file (uppercase stem fails
            // `id == sanitize_name(&id)`) with a brand-new `updated` timestamp
            // must NOT consume a `keep_recent` slot.
            let foreign = session_dir(&cwd).join("FOREIGN.json");
            let fresh_ts = hrdr_tools::unix_now();
            std::fs::write(
                &foreign,
                serde_json::to_string(&Session {
                    version: SESSION_VERSION,
                    created: fresh_ts,
                    updated: fresh_ts,
                    state: state("foreign", &cwd),
                })
                .unwrap(),
            )
            .unwrap();

            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: Some(week),
                session_purge_after: Some(month),
                subagent_compress_after: None,
                subagent_purge_after: None,
                purge_named_sessions: false,
                keep_recent: 2,
                command_purge_after: None,
            });

            let p = |id: &str| session_file_path(&cwd, id);
            let z = |id: &str| p(id).with_extension("json.zst");
            assert!(
                !p("s1").exists() && z("s1").exists(),
                "s1 protected across .json/.json.zst identity and compressed"
            );
            assert!(
                !p("s2").exists() && z("s2").exists(),
                "s2 protected (neither foreign file nor duplicate s1 files stole its slot)"
            );
            assert!(
                !p("s3").exists() && !z("s3").exists(),
                "s3 beyond keep_recent purged"
            );
            assert!(foreign.exists(), "foreign file left untouched");
        });
    }

    #[test]
    fn save_drops_a_stale_compressed_copy() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let mut st = state("Chat", &cwd);
            st.named_by_user = true;
            Session::new(st.clone()).save("resume", true).unwrap();
            let json = session_file_path(&cwd, "resume");
            compress_session_file(&json).unwrap();
            assert!(json.with_extension("json.zst").exists());
            // Resuming then autosaving rewrites plaintext and drops the stale `.zst`.
            Session::new(st).save("resume", true).unwrap();
            assert!(json.exists(), "plaintext rewritten");
            assert!(
                !json.with_extension("json.zst").exists(),
                "stale compressed copy dropped"
            );
        });
    }

    #[test]
    fn open_path_locks_a_compressed_session_under_its_real_id() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let mut st = state("Chat", &cwd);
            st.named_by_user = true;
            Session::new(st).save("resume", true).unwrap();
            let json = session_file_path(&cwd, "resume");
            compress_session_file(&json).unwrap();
            let zst = json.with_extension("json.zst");
            let dir = session_dir(&cwd);
            let (_, lock) = Session::open_path(&zst, true).unwrap();
            // The lock is keyed on the real id — the name every other actor uses —
            // not the file_stem of the compressed path.
            assert!(dir.join(".resume.open.lock").exists());
            assert!(!dir.join(".resume-json.open.lock").exists());
            // A second open of the same session now contends on the same name.
            assert!(matches!(
                Session::open_path(&zst, true),
                Err(OpenError::Busy { .. })
            ));
            drop(lock);
        });
    }

    #[test]
    fn sweep_skips_a_session_held_by_a_live_lock() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let month = 30 * 24 * 60 * 60;
            let json = save_aged_session(state("busy", &cwd), "busy", month + 1000);
            // A live instance holds the open-lock; the sweep must not touch it.
            let _lock = acquire_open_lock(&session_dir(&cwd), "busy").unwrap();
            sweep_sessions(Some(month / 4), Some(month));
            assert!(json.exists(), "a busy session is skipped");
            assert!(!json.with_extension("json.zst").exists());
        });
    }

    #[test]
    fn sweep_skips_a_session_file_whose_id_does_not_round_trip_through_sanitize() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let month = 30 * 24 * 60 * 60;
            // A fresh auto-named session sharing the directory, plus the
            // `subagents/` dir with a marker — the sibling data the escape would
            // wipe. The crafted file below is a zstd-compressed serialized aged
            // `Session` (`state("crafted", &cwd)`), so it parses as a valid
            // auto-named session past the purge threshold.
            Session::new(state("kept", &cwd))
                .save("kept", true)
                .unwrap();
            let dir = session_dir(&cwd);
            let subagents = dir.join("subagents");
            std::fs::create_dir_all(&subagents).unwrap();
            let marker = subagents.join("marker.txt");
            std::fs::write(&marker, "keep me").unwrap();

            // `..json.zst` reads back id `".."` (see `session_id_from_path`).
            // Without the round-trip guard the purge would delete derived data
            // via `subagents/..` — which resolves to the session dir itself and
            // wipes every session in this cwd. It must instead be skipped whole.
            let old_ts = hrdr_tools::unix_now().saturating_sub(month + 1000);
            let aged = Session {
                version: SESSION_VERSION,
                created: old_ts,
                updated: old_ts,
                state: state("crafted", &cwd),
            };
            let src = serde_json::to_vec(&aged).unwrap();
            let crafted = dir.join("..json.zst");
            std::fs::write(&crafted, zstd::encode_all(&src[..], 3).unwrap()).unwrap();

            sweep_sessions(Some(month / 4), Some(month));

            assert!(
                crafted.exists(),
                "the crafted file is skipped, never purged"
            );
            assert!(
                session_file_path(&cwd, "kept").exists(),
                "every real session file survives"
            );
            assert!(marker.exists(), "the subagents dir is not wiped");
        });
    }

    #[test]
    fn sweep_purges_derived_data_beside_an_old_auto_named_session() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let month = 30 * 24 * 60 * 60;
            // A genuine hrdr-written session (sanitized id) old enough to purge,
            // with the sibling transcript and the subagents dir it owns — both
            // must go with it, so the round-trip guard is not too broad.
            save_aged_session(state("gone", &cwd), "gone", month + 1000);
            let transcript = session_transcript_path(&cwd, "gone");
            std::fs::write(&transcript, "transcript").unwrap();
            let sub = child_transcript_dir(&cwd, "gone");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("sub.jsonl"), "sub").unwrap();

            sweep_sessions(Some(month / 4), Some(month));

            assert!(
                !session_file_path(&cwd, "gone").exists(),
                "old auto-named session purged"
            );
            assert!(!transcript.exists(), "sibling jsonl purged with it");
            assert!(!sub.exists(), "subagents dir purged with it");
        });
    }

    #[test]
    fn sweep_acts_on_old_stored_updated_even_with_fresh_mtime() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            // Both files are freshly written (fresh mtime), but their stored
            // `updated` timestamps are past the purge/compress thresholds.
            let doomed = save_aged_session(state("doomed", &cwd), "doomed", month + 1000);
            let idle = save_aged_session(state("idle", &cwd), "idle", week + 1000);

            sweep_sessions(Some(week), Some(month));

            assert!(
                !doomed.exists() && !doomed.with_extension("json.zst").exists(),
                "old stored `updated` is purged despite fresh mtime"
            );
            assert!(
                !idle.exists() && idle.with_extension("json.zst").exists(),
                "old stored `updated` is compressed despite fresh mtime"
            );
        });
    }

    #[test]
    fn sweep_spares_fresh_stored_updated_even_with_old_mtime() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            let path = Session::new(state("fresh-updated", &cwd))
                .save("fresh-updated", true)
                .unwrap();
            age_file(&path, month + 1000);

            sweep_sessions(Some(week), Some(month));

            assert!(
                path.exists(),
                "fresh stored `updated` is never purged despite old mtime"
            );
            assert!(
                !path.with_extension("json.zst").exists(),
                "fresh stored `updated` is never compressed despite old mtime"
            );
        });
    }

    #[test]
    fn sweep_skips_sessions_with_missing_or_zero_updated() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;
            let dir = session_dir(&cwd);
            std::fs::create_dir_all(&dir).unwrap();

            // Explicit `updated: 0`.
            let zero_path = dir.join("zero-updated.json");
            let zero_session = Session {
                version: SESSION_VERSION,
                created: 0,
                updated: 0,
                state: state("zero", &cwd),
            };
            std::fs::write(&zero_path, serde_json::to_string(&zero_session).unwrap()).unwrap();
            age_file(&zero_path, month + 1000);

            // Missing `updated` key altogether.
            let missing_path = dir.join("missing-updated.json");
            let mut val = serde_json::to_value(&zero_session).unwrap();
            val.as_object_mut().unwrap().remove("updated");
            std::fs::write(&missing_path, serde_json::to_string(&val).unwrap()).unwrap();
            age_file(&missing_path, month + 1000);

            sweep_sessions(Some(week), Some(month));

            assert!(
                zero_path.exists() && !zero_path.with_extension("json.zst").exists(),
                "zero `updated` is skipped rather than compressed or purged"
            );
            assert!(
                missing_path.exists() && !missing_path.with_extension("json.zst").exists(),
                "missing `updated` is skipped rather than compressed or purged"
            );
        });
    }

    #[test]
    fn sweep_skips_pass_when_sweep_lock_is_held_by_live_owner() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            let doomed = save_aged_session(state("doomed", &cwd), "doomed", month + 1000);
            let idle = save_aged_session(state("idle", &cwd), "idle", week + 1000);

            let base = sessions_dir();
            let held = acquire_sweep_lock(&base).expect("first sweep lock acquires");
            assert!(sweep_lock_path(&base).exists());

            // Second sweep pass skips immediately while the live lock is held.
            sweep_sessions(Some(week), Some(month));
            assert!(doomed.exists(), "held .sweep.lock skips purge");
            assert!(
                idle.exists() && !idle.with_extension("json.zst").exists(),
                "held .sweep.lock skips compression"
            );
            assert!(
                sweep_lock_path(&base).exists(),
                "skipped pass leaves live .sweep.lock intact"
            );

            // Once released, the next pass runs and cleans up its own lock.
            drop(held);
            assert!(!sweep_lock_path(&base).exists());
            sweep_sessions(Some(week), Some(month));
            assert!(!doomed.exists(), "purge runs once .sweep.lock is free");
            assert!(
                !idle.exists() && idle.with_extension("json.zst").exists(),
                "compression runs once .sweep.lock is free"
            );
            assert!(
                !sweep_lock_path(&base).exists(),
                "completed sweep removes .sweep.lock"
            );
        });
    }

    #[test]
    fn sweep_reaps_stale_sweep_lock_and_cleans_up_on_completion() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            // Dead PID + expired timestamp.
            let doomed = save_aged_session(state("doomed-dead", &cwd), "doomed-dead", month + 1000);
            let base = sessions_dir();
            let lock_path = sweep_lock_path(&base);
            let old_ts = hrdr_tools::unix_now().saturating_sub(STALE_LOCK_AGE_SECS + 60);
            std::fs::write(&lock_path, format!("4294967294 {old_ts}")).unwrap();

            sweep_sessions(Some(week), Some(month));
            assert!(!doomed.exists(), "stale dead-PID .sweep.lock was reaped");
            assert!(
                !lock_path.exists(),
                ".sweep.lock removed after sweep completion"
            );

            // Unparseable lock aged past STALE_LOCK_AGE_SECS.
            let doomed2 = save_aged_session(
                state("doomed-corrupt", &cwd),
                "doomed-corrupt",
                month + 1000,
            );
            std::fs::write(&lock_path, "corrupt").unwrap();
            age_file(&lock_path, STALE_LOCK_AGE_SECS + 60);

            sweep_sessions(Some(week), Some(month));
            assert!(
                !doomed2.exists(),
                "expired unparseable .sweep.lock was reaped"
            );
            assert!(
                !lock_path.exists(),
                ".sweep.lock removed after sweep completion"
            );
        });
    }

    #[test]
    fn sweep_compresses_loads_and_purges_main_session_jsonl() {
        use crate::transcript_log::{Record, TranscriptLog};

        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let week = 7 * 24 * 60 * 60;
            let month = 30 * 24 * 60 * 60;

            // 1. Plaintext .json + .jsonl aged past compress_after: both compress.
            let json_path = save_aged_session(state("with-log", &cwd), "with-log", week + 600);
            let jsonl_path = session_transcript_path(&cwd, "with-log");
            let jsonl_zst = jsonl_path.with_extension("jsonl.zst");
            {
                let mut w = TranscriptLog::append(&jsonl_path).unwrap();
                w.write(&Record::Steered {
                    text: "hello from jsonl".into(),
                });
                w.write(&Record::Text {
                    chunk: "reply from jsonl".into(),
                });
            }

            // 2. Pre-compressed .json.zst with an uncompressed sibling .jsonl:
            //    sweep must still compress the sibling .jsonl.
            let pre_json = save_aged_session(state("pre-zst", &cwd), "pre-zst", week + 600);
            compress_session_file(&pre_json).unwrap();
            let pre_json_zst = pre_json.with_extension("json.zst");
            assert!(pre_json_zst.exists() && !pre_json.exists());
            let pre_jsonl = session_transcript_path(&cwd, "pre-zst");
            let pre_jsonl_zst = pre_jsonl.with_extension("jsonl.zst");
            {
                let mut w = TranscriptLog::append(&pre_jsonl).unwrap();
                w.write(&Record::Steered {
                    text: "pre-compressed session".into(),
                });
            }

            sweep_sessions(Some(week), Some(month));

            let json_zst = json_path.with_extension("json.zst");
            assert!(!json_path.exists() && json_zst.exists());
            assert!(
                !jsonl_path.exists() && jsonl_zst.exists(),
                "main session .jsonl compressed alongside .json"
            );
            assert!(
                !pre_jsonl.exists() && pre_jsonl_zst.exists(),
                "uncompressed sibling .jsonl compressed even when .json.zst already existed"
            );

            // Session::load_path transparently loads the transcript from .jsonl.zst.
            let loaded = Session::load_path(&json_zst, true).unwrap();
            assert!(
                loaded.state.transcript.iter().any(
                    |e| matches!(&e.kind, crate::EntryKind::User(s) if s == "hello from jsonl")
                ),
                "load_path restores transcript from .jsonl.zst: {:?}",
                loaded.state.transcript
            );
            assert!(
                loaded.state.transcript.iter().any(
                    |e| matches!(&e.kind, crate::EntryKind::Assistant(s) if s == "reply from jsonl")
                ),
                "load_path restores assistant text from .jsonl.zst"
            );

            // Purge removes both .json.zst and .jsonl.zst.
            sweep_sessions(Some(week), Some(week));
            assert!(!json_zst.exists(), ".json.zst purged");
            assert!(!jsonl_zst.exists(), ".jsonl.zst purged alongside session");
            assert!(!pre_json_zst.exists(), "pre-zst .json.zst purged");
            assert!(!pre_jsonl_zst.exists(), "pre-zst .jsonl.zst purged");
        });
    }

    #[test]
    fn ended_subagent_transcripts_wait_for_parent_open_lock_before_sweep() {
        use crate::transcript_log::{EndStatus, Record, TranscriptLog};

        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            let _ = save_aged_session(state("parent-live", &cwd), "parent-live", 60);
            let parent_lock = acquire_open_lock(&dir, "parent-live").unwrap();

            let sub_dir = dir.join("subagents").join("parent-live");
            let now = hrdr_tools::unix_now();
            let day = 24 * 60 * 60;
            let week = 7 * day;

            // Ended 2 days ago: past 24h compress, under 7d purge.
            {
                let mut t = TranscriptLog::create(&sub_dir, "000-compress-me").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "c".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(2 * day + 100),
                });
                t.write(&Record::End {
                    status: EndStatus::Ok,
                    bytes: 0,
                    ts: now.saturating_sub(2 * day),
                });
            }
            let comp_snap = sub_dir.join("000-compress-me.json");
            std::fs::write(&comp_snap, "{}").unwrap();
            // Ended 10 days ago (plaintext): past 7d purge, with sibling .json snapshot.
            {
                let mut t = TranscriptLog::create(&sub_dir, "001-purge-plain").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "p".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(10 * day + 100),
                });
                t.write(&Record::End {
                    status: EndStatus::Ok,
                    bytes: 0,
                    ts: now.saturating_sub(10 * day),
                });
            }
            let plain_snap = sub_dir.join("001-purge-plain.json");
            std::fs::write(&plain_snap, "{}").unwrap();
            // Ended 10 days ago (already compressed .jsonl.zst): past 7d purge,
            // with sibling .json snapshot.
            let old_zst_plain = sub_dir.join("002-purge-zst.jsonl");
            {
                let mut t = TranscriptLog::create(&sub_dir, "002-purge-zst").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "z".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(10 * day + 100),
                });
                t.write(&Record::End {
                    status: EndStatus::Ok,
                    bytes: 0,
                    ts: now.saturating_sub(10 * day),
                });
            }
            let old_zst = compress_file_zst(&old_zst_plain).unwrap();
            let zst_snap = sub_dir.join("002-purge-zst.json");
            std::fs::write(&zst_snap, "{}").unwrap();
            assert!(old_zst.exists());

            let policy = RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(week),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            };

            // While the parent session's open-lock is held, ended sub-agent
            // transcripts are left untouched (a live parent may still retain
            // and steer them after Record::End).
            sweep_sessions_with_policy(&policy);

            let comp_plain = sub_dir.join("000-compress-me.jsonl");
            let comp_zst = sub_dir.join("000-compress-me.jsonl.zst");
            assert!(
                comp_plain.exists() && !comp_zst.exists() && comp_snap.exists(),
                "ended sub-agent transcript spared while parent lock is held"
            );
            assert!(
                sub_dir.join("001-purge-plain.jsonl").exists() && plain_snap.exists(),
                "ended plaintext sub-agent spared while parent lock is held"
            );
            assert!(
                old_zst.exists() && zst_snap.exists(),
                "ended .jsonl.zst sub-agent spared while parent lock is held"
            );

            // Once the parent session closes and releases its open-lock, the
            // next sweep compresses and purges expired transcripts as usual.
            drop(parent_lock);
            sweep_sessions_with_policy(&policy);

            assert!(
                !comp_plain.exists() && comp_zst.exists(),
                "ended sub-agent transcript compressed once parent lock is free"
            );
            assert!(
                comp_snap.exists(),
                "snapshot kept while transcript survives"
            );
            assert!(
                !sub_dir.join("001-purge-plain.jsonl").exists() && !plain_snap.exists(),
                "ended plaintext sub-agent and its sibling .json snapshot purged"
            );
            assert!(
                !old_zst.exists() && !zst_snap.exists(),
                "ended .jsonl.zst sub-agent and its sibling .json snapshot purged"
            );
            assert!(sub_dir.exists(), "dir kept while 000-compress-me remains");

            // Now purge the remaining compressed transcript too — its sibling
            // .json snapshot is purged and the empty dir is removed.
            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(day),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            });
            assert!(
                !comp_zst.exists() && !comp_snap.exists(),
                "remaining sub-agent transcript and sibling .json snapshot purged"
            );
            assert!(!sub_dir.exists(), "empty sub-agent dir cleaned up");
        });
    }

    /// A second hrdr process sweeping with an empty `keep` set cannot see the
    /// live parent's in-memory retained stems, so the parent's open-lock must
    /// protect ended, past-threshold sub-agent transcripts until the parent
    /// session closes.
    #[test]
    fn a_peer_sweep_with_empty_keep_set_spares_ended_transcripts_of_an_open_session() {
        use crate::transcript_log::{EndStatus, Record, TranscriptLog};

        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            let sid = "parent-peer-open";
            let _ = save_aged_session(state(sid, &cwd), sid, 60);
            let parent_lock = acquire_open_lock(&dir, sid).unwrap();

            let sub_dir = dir.join("subagents").join(sid);
            let now = hrdr_tools::unix_now();
            let day = 24 * 60 * 60;
            let week = 7 * day;

            // Ended 2 days ago: past compress threshold, under purge threshold.
            {
                let mut t = TranscriptLog::create(&sub_dir, "000-retained-compress").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "c".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(2 * day + 100),
                });
                t.write(&Record::End {
                    status: EndStatus::Ok,
                    bytes: 0,
                    ts: now.saturating_sub(2 * day),
                });
            }
            let comp_plain = sub_dir.join("000-retained-compress.jsonl");
            let comp_zst = sub_dir.join("000-retained-compress.jsonl.zst");
            let comp_snap = sub_dir.join("000-retained-compress.json");
            std::fs::write(&comp_snap, "{}").unwrap();

            // Ended 10 days ago: past purge threshold.
            {
                let mut t = TranscriptLog::create(&sub_dir, "001-retained-purge").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "p".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(10 * day + 100),
                });
                t.write(&Record::End {
                    status: EndStatus::Ok,
                    bytes: 0,
                    ts: now.saturating_sub(10 * day),
                });
            }
            let purge_plain = sub_dir.join("001-retained-purge.jsonl");
            let purge_snap = sub_dir.join("001-retained-purge.json");
            std::fs::write(&purge_snap, "{}").unwrap();

            let policy = RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(week),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            };
            let empty_keep = HashSet::new();

            // Peer sweep with empty `keep` while parent open-lock is held:
            // both ended transcripts and their snapshots must remain untouched.
            sweep_sessions_with_policy_keeping(&policy, &empty_keep);
            assert!(
                comp_plain.exists() && !comp_zst.exists() && comp_snap.exists(),
                "peer sweep leaves ended compress-eligible transcript and snapshot untouched while parent open-lock is held"
            );
            assert!(
                purge_plain.exists() && purge_snap.exists(),
                "peer sweep leaves ended purge-eligible transcript and snapshot untouched while parent open-lock is held"
            );

            // Drop the parent open-lock: the next sweep compresses/purges them.
            drop(parent_lock);
            sweep_sessions_with_policy_keeping(&policy, &empty_keep);
            assert!(
                !comp_plain.exists() && comp_zst.exists() && comp_snap.exists(),
                "compress-eligible transcript compressed once parent open-lock is released"
            );
            assert!(
                !purge_plain.exists() && !purge_snap.exists(),
                "purge-eligible transcript and sibling snapshot purged once parent open-lock is released"
            );
        });
    }

    #[test]
    fn sweep_subagents_respects_parent_open_lock_for_interrupted_transcripts() {
        use crate::transcript_log::{Record, TranscriptLog};

        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            let _ = save_aged_session(state("parent-open", &cwd), "parent-open", 60);
            let parent_lock = acquire_open_lock(&dir, "parent-open").unwrap();

            let sub_dir = dir.join("subagents").join("parent-open");
            let now = hrdr_tools::unix_now();
            let day = 24 * 60 * 60;
            let week = 7 * day;

            // Interrupted (no End), 2 days old.
            {
                let mut t = TranscriptLog::create(&sub_dir, "000-inflight").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "i".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(2 * day),
                });
            }
            let inflight = sub_dir.join("000-inflight.jsonl");
            let inflight_zst = sub_dir.join("000-inflight.jsonl.zst");

            // While parent open-lock is held, interrupted transcript must be skipped.
            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(week),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            });
            assert!(
                inflight.exists() && !inflight_zst.exists(),
                "interrupted transcript spared while parent session is open"
            );

            // Once parent open-lock is released, it is compressed and then purgeable.
            drop(parent_lock);
            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(week),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            });
            assert!(
                !inflight.exists() && inflight_zst.exists(),
                "interrupted transcript compressed once parent lock is free"
            );

            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(day),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            });
            assert!(
                !inflight_zst.exists(),
                "interrupted transcript purged once parent lock is free"
            );
            assert!(!sub_dir.exists(), "empty dir removed after purge");
        });
    }

    /// A transcript whose run this process still holds is not the sweep's, even
    /// with an `End` frame: a steered stretch appends after that frame, so
    /// compressing it would unlink the plaintext the writer still holds — and the
    /// stretch would be lost.
    #[test]
    fn a_retained_runs_transcript_is_not_compressed() {
        use crate::transcript_log::{EndStatus, Record, TranscriptLog};

        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            let sub_dir = dir.join("subagents").join("parent-retained");
            let now = hrdr_tools::unix_now();
            let day = 24 * 60 * 60;
            // Settled two days ago: past the 24 h compress threshold.
            {
                let mut t = TranscriptLog::create(&sub_dir, "000-held").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "c".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(2 * day + 100),
                });
                t.write(&Record::End {
                    status: EndStatus::Ok,
                    bytes: 0,
                    ts: now.saturating_sub(2 * day),
                });
            }
            let plain = sub_dir.join("000-held.jsonl");
            let compressed = sub_dir.join("000-held.jsonl.zst");
            let policy = RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(7 * day),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            };
            let keep = HashSet::from([sub_dir.join("000-held")]);

            sweep_sessions_with_policy_keeping(&policy, &keep);
            assert!(
                plain.exists() && !compressed.exists(),
                "a held run's transcript keeps the plaintext its writer still holds"
            );

            // The same file with nothing held behind it: the sweep acts.
            sweep_sessions_with_policy(&policy);
            assert!(
                !plain.exists() && compressed.exists(),
                "with no run behind it the same transcript is compressed"
            );
        });
    }

    /// The purge side of the same guard: past `subagent_purge_after` the file and
    /// its sibling snapshot stay while the process still holds the run, and go
    /// once nothing does.
    #[test]
    fn a_retained_runs_transcript_is_not_purged() {
        use crate::transcript_log::{EndStatus, Record, TranscriptLog};

        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            let sub_dir = dir.join("subagents").join("parent-retained");
            let now = hrdr_tools::unix_now();
            let day = 24 * 60 * 60;
            // Settled ten days ago: past the 7 d purge threshold.
            {
                let mut t = TranscriptLog::create(&sub_dir, "000-held").unwrap();
                t.write(&Record::Start {
                    model: "m".into(),
                    label: "c".into(),
                    prompt: "p".into(),
                    ts: now.saturating_sub(10 * day + 100),
                });
                t.write(&Record::End {
                    status: EndStatus::Ok,
                    bytes: 0,
                    ts: now.saturating_sub(10 * day),
                });
            }
            let plain = sub_dir.join("000-held.jsonl");
            let snapshot = sub_dir.join("000-held.json");
            std::fs::write(&snapshot, "{}").unwrap();
            let policy = RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(7 * day),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            };
            let keep = HashSet::from([sub_dir.join("000-held")]);

            sweep_sessions_with_policy_keeping(&policy, &keep);
            assert!(
                plain.exists() && snapshot.exists(),
                "a held run's transcript and its snapshot survive the purge window"
            );

            // Nothing holds it any more: the next pass purges both.
            sweep_sessions_with_policy(&policy);
            assert!(
                !plain.exists() && !snapshot.exists(),
                "with no run behind it the same transcript is purged"
            );
        });
    }

    #[test]
    fn sweep_subagents_skips_legacy_transcript_without_ts_even_with_ancient_mtime() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            let sub_dir = dir.join("subagents").join("legacy-parent");
            std::fs::create_dir_all(&sub_dir).unwrap();
            let legacy = sub_dir.join("000-legacy.jsonl");
            std::fs::write(
                &legacy,
                "{\"t\":\"start\",\"model\":\"m\",\"label\":\"l\",\"prompt\":\"p\"}\n\
                 {\"t\":\"end\",\"status\":\"ok\",\"bytes\":0}\n",
            )
            .unwrap();
            let day = 24 * 60 * 60;
            let week = 7 * day;
            age_file(&legacy, 365 * day);

            sweep_sessions_with_policy(&RetentionPolicy {
                session_compress_after: None,
                session_purge_after: None,
                subagent_compress_after: Some(day),
                subagent_purge_after: Some(week),
                purge_named_sessions: false,
                keep_recent: 0,
                command_purge_after: None,
            });

            assert!(
                legacy.exists(),
                "legacy sub-agent transcript without stored ts must never be purged from mtime"
            );
            assert!(
                !sub_dir.join("000-legacy.jsonl.zst").exists(),
                "legacy sub-agent transcript without stored ts must never be compressed from mtime"
            );
        });
    }

    // ── list_sessions ─────────────────────────────────────────────────────────

    /// A session filed under a slug this version does not compute for its cwd
    /// (here an old-style `DefaultHasher` suffix) is invisible: not listed, not
    /// resolvable by id or name, and refused when opened by path — saving it
    /// would land in `session_dir(cwd)` and split it across two folders. One in
    /// its own folder still lists, resolves and opens.
    #[test]
    fn a_session_in_a_stale_slug_folder_is_not_listed_resolved_or_opened() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("proj").to_string_lossy().into_owned();
            Session::new(state("Kept", &cwd))
                .save("kept", true)
                .unwrap();
            let saved = Session::new(state("Stale", &cwd))
                .save("stale", true)
                .unwrap();
            let stale_dir = sessions_dir().join("proj-0123456789abcdef");
            std::fs::create_dir_all(&stale_dir).unwrap();
            let stale = stale_dir.join("stale.json");
            std::fs::rename(&saved, &stale).unwrap();

            let ids: Vec<String> = list_sessions(true).into_iter().map(|m| m.id).collect();
            assert_eq!(ids, ["kept"]);

            assert!(resolve_session(&cwd, "stale", true).is_none());
            assert!(resolve_session(&cwd, "Stale", true).is_none());
            assert_eq!(resolve_session(&cwd, "Kept", true).unwrap().0, "kept");

            let shown_dir = hrdr_tools::display_path(&stale_dir, true);
            for _ in 0..2 {
                // Twice: a refusal must release the lock it took, or the
                // second open would report `Busy`.
                let Err(OpenError::Load(err)) = Session::open_path(&stale, true) else {
                    panic!("a stale-folder session must be refused");
                };
                assert!(format!("{err:#}").contains(&shown_dir), "{err:#}");
                let Err(OpenError::Load(err)) = Session::open_path_tail_first(&stale, true, 1)
                else {
                    panic!("a stale-folder session must be refused tail-first too");
                };
                assert!(format!("{err:#}").contains(&shown_dir), "{err:#}");
            }
            let kept = session_file_path(&cwd, "kept");
            assert!(Session::open_path(&kept, true).is_ok());
        });
    }

    /// `list_sessions` (via `collect_sessions`) caches parsed metadata per file
    /// path, keyed by mtime — it backs `arg_completions` for `/resume`, which
    /// runs on every keystroke, so re-parsing every session file's full
    /// message history each time would be a per-key freeze. A listing right
    /// after a rename (a fresh write, so the mtime moves) must still show the
    /// new name, not a stale cached one from before the write.
    #[test]
    fn list_sessions_reflects_a_rename_despite_the_mtime_cache() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            Session::new(state("Before Rename", &cwd))
                .save("renamed", true)
                .unwrap();

            let first = list_sessions(true);
            assert!(
                first.iter().any(|m| m.name == "Before Rename"),
                "first listing sees the session: {first:?}"
            );

            // Overwrite the same file with a different name: a fresh write,
            // so its mtime moves and the cached entry must not be reused.
            Session::new(state("After Rename", &cwd))
                .save("renamed", true)
                .unwrap();

            let second = list_sessions(true);
            assert!(
                second.iter().any(|m| m.name == "After Rename"),
                "second listing sees the rename, not a stale cached entry: {second:?}"
            );
            assert!(
                !second.iter().any(|m| m.name == "Before Rename"),
                "the stale name is gone: {second:?}"
            );
        });
    }

    // ── resolve_session ───────────────────────────────────────────────────────

    #[test]
    fn resolve_session_returns_none_for_unknown_id() {
        assert!(resolve_session("/nonexistent/path/xyz", "no-such-session", true).is_none());
    }

    #[test]
    fn resolve_session_exact_id_in_current_cwd() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("project");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();
            Session::new(state("My Chat", &cwd))
                .save("my-chat", true)
                .unwrap();
            let (id, s) = resolve_session(&cwd, "my-chat", true).unwrap();
            assert_eq!(id, "my-chat");
            assert_eq!(s.state.name, "My Chat");
            assert_eq!(s.state.cwd, cwd);
        });
    }

    #[test]
    fn resolve_session_case_insensitive_display_name_match() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("proj");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();
            Session::new(state("Work Session", &cwd))
                .save("work", true)
                .unwrap();
            let (id, s) =
                resolve_session(&cwd, "WORK SESSION", true).expect("case-insensitive match");
            assert_eq!(id, "work");
            assert_eq!(s.state.name, "Work Session");
        });
    }

    #[test]
    fn resolve_session_current_cwd_preferred_over_other_cwd() {
        with_test_env(|tmp| {
            let cwd_a = tmp.path().join("a");
            let cwd_b = tmp.path().join("b");
            std::fs::create_dir(&cwd_a).unwrap();
            std::fs::create_dir(&cwd_b).unwrap();
            let a = cwd_a.to_str().unwrap().to_string();
            let b = cwd_b.to_str().unwrap().to_string();

            Session::new(state("Alpha A", &a))
                .save("alpha", true)
                .unwrap();
            Session::new(state("Alpha B", &b))
                .save("alpha", true)
                .unwrap();

            let (_, s) = resolve_session(&a, "alpha", true).unwrap();
            assert_eq!(
                s.state.name, "Alpha A",
                "current-cwd exact match takes precedence"
            );
            let (_, s) = resolve_session(&b, "alpha", true).unwrap();
            assert_eq!(s.state.name, "Alpha B");
        });
    }

    /// A stale lock file (old timestamp, dead PID) is reaped by
    /// `unique_session_id` so the candidate can be claimed.
    #[test]
    fn stale_lock_is_reaped() {
        // Under the env lock: `session_dir` is evaluated twice (here and inside
        // `unique_session_id`) and resolves through `XDG_DATA_HOME`, which a
        // parallel `with_test_env` test mutates.
        with_test_env(|tmp| {
            let dir = tmp.path().join("p");
            std::fs::create_dir(&dir).unwrap();
            let cwd = dir.to_str().unwrap().to_string();

            let sdir = session_dir(&cwd);
            let _ = std::fs::create_dir_all(&sdir);
            let lock_path = sdir.join(".stale-cand.lock");

            // Create a lock with an old timestamp and a PID that (almost
            // certainly) does not exist.
            let old_ts = hrdr_tools::unix_now().saturating_sub(STALE_LOCK_AGE_SECS + 60);
            std::fs::write(&lock_path, format!("4294967294 {old_ts}")).unwrap();

            let (id, _res) = unique_session_id(&cwd, "stale-cand");
            assert_eq!(id, "stale-cand", "stale lock was reaped");
        });
    }

    /// The [`Reservation`] guard releases the lock on drop, so a failed
    /// save never leaves a permanent lock behind.
    #[test]
    fn reservation_cleans_up_lock_on_drop() {
        // `session_dir` resolves through `XDG_DATA_HOME`; run under the env
        // lock so a parallel `with_test_env` test can't flip the base dir
        // between the two `session_dir` evaluations here.
        with_test_env(|tmp| {
            let dir = tmp.path().join("p");
            std::fs::create_dir(&dir).unwrap();
            let cwd = dir.to_str().unwrap().to_string();
            let sdir = session_dir(&cwd);
            let _ = std::fs::create_dir_all(&sdir);
            let lock_path = sdir.join(".reservation-drop.lock");

            {
                let (id, _res) = unique_session_id(&cwd, "reservation-drop");
                assert_eq!(id, "reservation-drop");
                assert!(lock_path.exists(), "lock exists during reservation");
                // _res dropped here
            }
            assert!(!lock_path.exists(), "lock removed after Reservation::drop");
        });
    }

    /// A reservation whose lock was reaped as stale and re-claimed by a
    /// different pid must survive its original holder's `Drop` — the
    /// reap/reclaim race the pid-ownership check exists for (a recycled pid can
    /// make a live holder's lock read as abandoned).
    #[test]
    fn reservation_drop_leaves_a_reclaimed_lock_alone() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join(".reclaimed.lock");
        let _res = try_reserve(dir.path(), "reclaimed").expect("a fresh id reserves");
        // A concurrent process reaped our lock as stale and re-claimed the path
        // with its own pid.
        let other_pid = std::process::id().wrapping_add(1);
        std::fs::write(
            &lock_path,
            format!("{other_pid} {}", hrdr_tools::unix_now()),
        )
        .unwrap();
        drop(_res);
        assert!(
            lock_path.exists(),
            "the old owner's Drop must not delete the new owner's lock"
        );
    }

    /// Two concurrent reservations for the same name get different ids.
    #[test]
    fn concurrent_unique_session_ids_are_different() {
        // Under the env lock: both threads must resolve the SAME sessions base
        // dir, and a parallel `with_test_env` test mutating `XDG_DATA_HOME`
        // could otherwise flip it under one of them (giving both the plain id).
        with_test_env(|tmp| {
            let dir = tmp.path().join("con");
            std::fs::create_dir(&dir).unwrap();
            let cwd = std::sync::Arc::new(dir.to_str().unwrap().to_string());

            let cwd1 = cwd.clone();
            let cwd2 = cwd.clone();
            let t1 = std::thread::spawn(move || {
                let sdir = session_dir(&cwd1);
                let _ = std::fs::create_dir_all(&sdir);
                unique_session_id(&cwd1, "concurrent")
            });
            let t2 = std::thread::spawn(move || {
                let sdir = session_dir(&cwd2);
                let _ = std::fs::create_dir_all(&sdir);
                unique_session_id(&cwd2, "concurrent")
            });

            let (id1, _r1) = t1.join().unwrap();
            let (id2, _r2) = t2.join().unwrap();
            assert_ne!(id1, id2, "concurrent reservations get different ids");
        });
    }

    /// Both session lock files carry their owner's process lease at the field
    /// the staleness check reads, so a crashed holder's lock is not kept alive
    /// by whatever process inherits its pid.
    #[test]
    fn session_locks_record_the_owner_lease_where_it_is_read() {
        let Some(lease) = hrdr_tools::current_process_lease() else {
            return;
        };
        let lease_at = |path: &Path| {
            let content = std::fs::read_to_string(path).unwrap();
            content
                .split_whitespace()
                .nth(SESSION_LOCK_LEASE_FIELD)
                .map(str::to_owned)
        };
        let created = Some(lease.created.to_string());

        let dir = tempfile::tempdir().unwrap();
        let _open = acquire_open_lock(dir.path(), "chat").expect("fresh id acquires");
        assert_eq!(lease_at(&dir.path().join(".chat.open.lock")), created);

        let reservation = try_reserve(dir.path(), "reserved").expect("fresh id reserves");
        assert_eq!(lease_at(&reservation.lock_path), created);
    }

    // ── open lock (per-session ownership) ──────────────────────────────────────

    /// A fresh acquire writes `PID TIMESTAMP` into `.{id}.open.lock`, and the
    /// guard's `Drop` removes the file.
    #[test]
    fn open_lock_acquire_writes_owner_and_drop_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".chat.open.lock");
        {
            let _lock = acquire_open_lock(dir.path(), "chat").expect("fresh id acquires");
            assert!(path.exists(), "lock file exists while the guard is held");
            let content = std::fs::read_to_string(&path).unwrap();
            let mut parts = content.split_whitespace();
            let pid: u32 = parts.next().unwrap().parse().unwrap();
            let ts: u64 = parts.next().unwrap().parse().unwrap();
            assert_eq!(pid, std::process::id(), "records this process's PID");
            assert!(ts > 0, "records a timestamp");
            // _lock dropped here
        }
        assert!(!path.exists(), "Drop removes the lock file");
    }

    /// An open-lock reaped as stale and re-claimed by a different pid must
    /// survive its original holder's `Drop` — the same reap/reclaim race the
    /// reservation test above guards.
    #[test]
    fn open_lock_drop_leaves_a_reclaimed_lock_alone() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join(".chat.open.lock");
        let _lock = acquire_open_lock(dir.path(), "chat").expect("fresh id acquires");
        // A concurrent process reaped our lock as stale and re-claimed the path
        // with its own pid.
        let other_pid = std::process::id().wrapping_add(1);
        std::fs::write(
            &lock_path,
            format!("{other_pid} {}", hrdr_tools::unix_now()),
        )
        .unwrap();
        drop(_lock);
        assert!(
            lock_path.exists(),
            "the old owner's Drop must not delete the new owner's lock"
        );
    }

    /// The degraded un-backed guard — an acquire whose create failed for a
    /// reason other than contention, so no lock file was ever created — drops
    /// cleanly: the ownership read of an absent file fails and nothing is
    /// removed (or created).
    #[test]
    fn unbacked_guard_drop_is_benign() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join(".never-created.open.lock");
        let guard = SessionLock {
            lock_path: lock_path.clone(),
            session_id: "never-created".to_string(),
            backed: false,
            pid: std::process::id(),
            created: hrdr_tools::current_process_lease().map(|lease| lease.created),
        };
        drop(guard);
        assert!(
            !lock_path.exists(),
            "an un-backed guard leaves no lock file behind"
        );
    }

    #[test]
    fn existing_session_lock_creation_error_refuses_unbacked_guard() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_directory = dir.path().join("not-a-directory");
        std::fs::write(&not_a_directory, b"file").unwrap();
        assert!(
            acquire_existing_open_lock(&not_a_directory, "chat").is_err(),
            "the strict existing-session path must not fabricate an unbacked lock"
        );
        let degraded = acquire_open_lock(&not_a_directory, "chat").unwrap();
        assert!(
            !degraded.is_backed(),
            "new-session mode preserves degradation"
        );
    }

    #[test]
    fn open_lock_records_its_backing_and_exact_session() {
        let dir = tempfile::tempdir().unwrap();
        let lock = acquire_open_lock(dir.path(), "My Session").unwrap();
        assert!(lock.is_backed());
        assert!(lock.guards("my-session"));
        assert!(!lock.guards("other-session"));
    }

    /// A second acquire while the first guard is alive is refused with the live
    /// owner's PID.
    #[test]
    fn open_lock_second_acquire_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let _held = acquire_open_lock(dir.path(), "chat").expect("first acquire");
        let err = acquire_open_lock(dir.path(), "chat").expect_err("second is refused");
        assert_eq!(
            err.pid,
            std::process::id(),
            "SessionBusy names the live owner"
        );
    }

    /// Dead-PID reclaim: a lock left by a process that no longer exists (old
    /// timestamp, never-alive PID) is reaped so the acquire succeeds. This is the
    /// crash auto-cleanup — remove the `is_stale_lock` reap branch in
    /// `acquire_open_lock` and this test fails with `SessionBusy` instead.
    #[test]
    fn open_lock_dead_pid_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".chat.open.lock");
        let old_ts = hrdr_tools::unix_now().saturating_sub(STALE_LOCK_AGE_SECS + 60);
        // 4294967294 (u32::MAX - 1) is almost certainly not a live PID.
        std::fs::write(&path, format!("4294967294 {old_ts}")).unwrap();
        let lock = acquire_open_lock(dir.path(), "chat").expect("stale lock is reclaimed");
        assert!(path.exists(), "the reclaimed lock is now ours");
        drop(lock);
    }

    /// A live, recent lock (this process's PID, current timestamp) is NOT
    /// reclaimed — it is respected as busy.
    #[test]
    fn open_lock_live_recent_is_not_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".chat.open.lock");
        std::fs::write(
            &path,
            format!("{} {}", std::process::id(), hrdr_tools::unix_now()),
        )
        .unwrap();
        let err = acquire_open_lock(dir.path(), "chat").expect_err("live lock is not stolen");
        assert_eq!(err.pid, std::process::id());
    }

    /// `Session::open_path` refuses (without loading) when the open-lock is held,
    /// and returns the session + guard when it is free.
    #[test]
    fn open_path_refuses_when_busy_and_opens_when_free() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("p");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();
            Session::new(state("My Chat", &cwd))
                .save("my-chat", true)
                .unwrap();
            let path = session_file_path(&cwd, "my-chat");

            // Hold the open-lock, so open_path must refuse.
            let held = acquire_open_lock(&session_dir(&cwd), "my-chat").unwrap();
            match Session::open_path(&path, true) {
                Err(OpenError::Busy { pid, .. }) => assert_eq!(pid, std::process::id()),
                other => panic!("expected Busy, got {other:?}"),
            }
            drop(held);

            // Free now: open_path loads and hands back the guard.
            let (session, _lock) = Session::open_path(&path, true).expect("opens when free");
            assert_eq!(session.state.name, "My Chat");
        });
    }

    /// The open-lock file name is distinct from the `.{id}.lock` reservation, and
    /// `Session::save` (which removes the reservation) leaves the open-lock alone.
    #[test]
    fn open_lock_is_distinct_from_reservation_and_survives_save() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("p");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();
            // A first save creates the session directory (and the file).
            Session::new(state("My Chat", &cwd))
                .save("my-chat", true)
                .unwrap();
            let sdir = session_dir(&cwd);

            let _held = acquire_open_lock(&sdir, "my-chat").unwrap();
            let open_lock = sdir.join(".my-chat.open.lock");
            let reservation = sdir.join(".my-chat.lock");
            assert_ne!(open_lock, reservation, "distinct file names");
            assert!(open_lock.exists(), "open-lock file was created");

            // Simulate a stray reservation lock next to the open-lock.
            std::fs::write(&reservation, format!("{} 0", std::process::id())).unwrap();

            // A save must not remove either lock: both are released by their own
            // pid-guarded Drops (`SessionLock`/`Reservation`), never by `save`
            // deleting by path.
            Session::new(state("My Chat", &cwd))
                .save("my-chat", true)
                .unwrap();
            assert!(
                open_lock.exists(),
                "save must not remove the live open-lock"
            );
            assert!(
                reservation.exists(),
                "save must not remove the reservation lock"
            );
        });
    }

    // ── fork ──────────────────────────────────────────────────────────────────

    #[test]
    fn forking_a_busy_session_clears_restart_markers() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("busy-fork");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();

            let mut busy = state("busy-parent", &cwd);
            busy.messages = vec![Message::user("working on a build")];
            busy.turn_in_progress = true;
            busy.active_background_tasks = vec![PersistedBackgroundTask {
                id: 9,
                kind: "watch".to_string(),
                label: "ci".to_string(),
                command_type: None,
                last_log: None,
            }];
            // And a delegated run, whose pointer names a transcript under the
            // source's sub-agent dir — a dir the fork does not own.
            busy.subagent_runs = vec![PersistedSubagentRun {
                spawn_bg_id: 1,
                label: "sub-task".to_string(),
                transcript_dir: PathBuf::from("/tmp/subagents/busy"),
                transcript_stem: "000-sub-task".to_string(),
                ..Default::default()
            }];
            let saved = crate::save_session(&busy, false)
                .expect("save busy session")
                .expect("saveable");
            let source_path = session_file_path(&cwd, &saved.id);

            let (_fork_id, forked, _fork_lock) =
                Session::fork(&cwd, &source_path, false).expect("fork busy session");
            assert!(
                !forked.state.turn_in_progress,
                "fork must not inherit turn_in_progress"
            );
            assert!(
                forked.state.active_background_tasks.is_empty(),
                "fork must not inherit active_background_tasks"
            );
            assert!(
                forked.state.subagent_runs.is_empty(),
                "fork must not inherit sub-agent pointers: its dir is new, and its own \
                 first run would reuse the 000- stem of the copied one"
            );

            let restored = forked.state.restored();
            assert_eq!(
                restored.messages.len(),
                1,
                "restoring a fork must not inject a false restart notice"
            );
            assert!(
                !restored
                    .transcript
                    .iter()
                    .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
                "restoring a fork must not append a false restart notice"
            );
        });
    }

    #[test]
    fn acp_session_binding_round_trips_and_is_omitted_when_none() {
        let without = SessionState::default();
        let json_without = serde_json::to_string(&Session::new(without)).unwrap();
        assert!(
            !json_without.contains("acp_session"),
            "acp_session must be omitted when None: {json_without}"
        );
        let parsed_without = serde_json::from_str::<Session>(&json_without).unwrap();
        assert_eq!(parsed_without.state.acp_session, None);

        let binding = PersistedAcpSession {
            provider: "agy".to_string(),
            session_id: "acp-sess-42".to_string(),
            reported_cost: Default::default(),
        };
        let with = SessionState {
            acp_session: Some(binding.clone()),
            ..Default::default()
        };
        let json_with = serde_json::to_string(&Session::new(with)).unwrap();
        assert!(
            json_with.contains("acp_session"),
            "acp_session must be serialized when Some: {json_with}"
        );
        let parsed_with = serde_json::from_str::<Session>(&json_with).unwrap();
        assert_eq!(parsed_with.state.acp_session, Some(binding));
    }

    #[test]
    fn fork_clears_acp_session_binding_so_fork_never_reattaches_parent_session() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("acp-fork");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();

            let mut parent = state("acp parent", &cwd);
            parent.acp_session = Some(PersistedAcpSession {
                provider: "agy".to_string(),
                session_id: "sess-parent".to_string(),
                reported_cost: Default::default(),
            });
            let saved = crate::save_session(&parent, true)
                .expect("save parent session")
                .expect("saveable");
            let source_path = session_file_path(&cwd, &saved.id);

            let (fork_id, forked, _fork_lock) =
                Session::fork(&cwd, &source_path, true).expect("fork ACP session");
            assert_eq!(
                forked.state.acp_session, None,
                "forked session in memory must clear acp_session"
            );

            let reloaded_fork = Session::load(&cwd, &fork_id, true).expect("reload forked session");
            assert_eq!(
                reloaded_fork.state.acp_session, None,
                "forked session on disk must not carry parent's acp_session"
            );

            let reloaded_parent =
                Session::load_path(&source_path, true).expect("reload parent session");
            assert_eq!(
                reloaded_parent.state.acp_session,
                Some(PersistedAcpSession {
                    provider: "agy".to_string(),
                    session_id: "sess-parent".to_string(),
                    reported_cost: Default::default(),
                }),
                "parent session keeps its acp_session untouched"
            );
        });
    }

    /// Forking copies the source's on-disk snapshot into a NEW, independently
    /// locked session: a distinct id, a `" (fork)"` name, the content copied —
    /// while the SOURCE file and its held open-lock are left untouched.
    #[test]
    fn fork_copies_content_into_a_new_locked_session_leaving_the_source_alone() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("p");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();
            let sdir = session_dir(&cwd);

            // A source session with real content.
            let mut src = state("Orig", &cwd);
            src.messages = vec![Message::user("keep me"), Message::assistant("sure")];
            Session::new(src).save("orig", true).unwrap();
            let source_path = session_file_path(&cwd, "orig");
            // Give the source a real display transcript too, as a busy live
            // session would have: a sibling `orig.jsonl` the fork must carry.
            let mut log = crate::transcript_log::TranscriptLog::create(&sdir, "orig").unwrap();
            log.write(
                &crate::transcript_log::Record::from_event(&crate::AgentEvent::Text(
                    "the conversation so far".into(),
                ))
                .unwrap(),
            );
            log.flush();
            assert!(sdir.join("orig.jsonl").exists());

            // The other instance holds the source's open-lock.
            let _source_held = acquire_open_lock(&sdir, "orig").unwrap();
            let source_open_lock = sdir.join(".orig.open.lock");
            assert!(source_open_lock.exists());

            let (new_id, forked, fork_lock) = Session::fork(&cwd, &source_path, true).unwrap();

            // Distinct id, forked name, content copied.
            assert_ne!(new_id, "orig", "fork gets a fresh id");
            assert!(
                forked.state.name.ends_with(" (fork)"),
                "forked name ends with ' (fork)': {}",
                forked.state.name
            );
            assert_eq!(forked.state.name, "Orig (fork)");
            assert_eq!(
                forked.state.messages.len(),
                2,
                "conversation copied from the source"
            );
            // The fork's display transcript came along with the jsonl: the same
            // fold the source's pane renders, not an empty conversation.
            assert!(
                !forked.state.transcript.is_empty(),
                "fork carries the source's display transcript"
            );
            assert!(
                forked.state.transcript.iter().any(|e| matches!(
                    &e.kind,
                    EntryKind::Assistant(s) if s == "the conversation so far"
                )),
                "forked transcript folds the source's records: {:?}",
                forked.state.transcript
            );
            assert_eq!(forked.state.id.as_deref(), Some(new_id.as_str()));

            // The fork holds its OWN open-lock, and a fresh open of it is Busy.
            assert!(
                sdir.join(format!(".{new_id}.open.lock")).exists(),
                "fork's open-lock file was created"
            );
            let fork_path = session_file_path(&cwd, &new_id);
            match Session::open_path(&fork_path, true) {
                Err(OpenError::Busy { pid, .. }) => assert_eq!(pid, std::process::id()),
                other => panic!("fork lock is not real — expected Busy, got {other:?}"),
            }

            // The SOURCE file and its open-lock are untouched.
            assert!(source_open_lock.exists(), "source open-lock left intact");
            let reloaded = Session::load_path(&source_path, true).unwrap();
            assert_eq!(reloaded.state.name, "Orig", "source file not renamed");
            assert_eq!(reloaded.state.messages.len(), 2, "source content unchanged");

            drop(fork_lock);
            // Once the fork lock is released, the fork opens cleanly.
            Session::open_path(&fork_path, true).expect("fork opens once its lock is freed");
        });
    }

    /// Two forks of the same source get different ids (no collision) and each
    /// holds its own lock.
    #[test]
    fn forking_twice_yields_distinct_ids() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("p");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();
            Session::new(state("Orig", &cwd))
                .save("orig", true)
                .unwrap();
            let source_path = session_file_path(&cwd, "orig");

            let (id1, _s1, _l1) = Session::fork(&cwd, &source_path, true).unwrap();
            let (id2, _s2, _l2) = Session::fork(&cwd, &source_path, true).unwrap();
            assert_ne!(id1, id2, "a second fork does not collide with the first");
        });
    }

    // ── corrupt session listing ───────────────────────────────────────────────

    /// A session file that cannot be parsed is still listed (with an error
    /// message) rather than silently skipped.
    #[test]
    fn corrupt_session_file_is_listed_with_error() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join("p");
            std::fs::create_dir(&cwd).unwrap();
            let cwd = cwd.to_str().unwrap().to_string();

            // Write a valid session.
            Session::new(state("good", &cwd))
                .save("good", true)
                .unwrap();

            // Write an unparseable file next to it.
            let dir = session_dir(&cwd);
            std::fs::write(dir.join("corrupt.json"), "not valid json").unwrap();

            let all = list_sessions(true);
            assert_eq!(all.len(), 2, "both valid and corrupt are listed");
            let good = all.iter().find(|m| m.id == "good").unwrap();
            assert!(good.error.is_none(), "valid session has no error");
            let bad = all.iter().find(|m| m.id == "corrupt").unwrap();
            assert!(
                bad.error.is_some(),
                "corrupt session carries an error message"
            );
            assert!(bad.name.is_empty(), "corrupt entry has no name");
            assert!(bad.cwd.is_empty(), "corrupt entry has no cwd");
        });
    }

    // ── attachments: blobs beside the session ─────────────────────────────────

    use hrdr_llm::media::{Attachment, MediaType};

    /// A PNG whose bytes are decided by `tag`, so two calls with different tags
    /// are genuinely different content (and different digests).
    fn png_bytes(tag: u8, pad: usize) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.extend(std::iter::repeat_n(tag, pad));
        v
    }

    fn png(tag: u8, name: &str) -> Attachment {
        Attachment::new(png_bytes(tag, 64), MediaType::Png, name).expect("a valid png")
    }

    /// The state `state()` builds, with `attachments` on its one user message.
    fn state_with(name: &str, cwd: &str, attachments: Vec<Attachment>) -> SessionState {
        let mut st = state(name, cwd);
        st.messages[0].attachments = attachments;
        st
    }

    fn blobs_in(cwd: &str) -> Vec<String> {
        let dir = crate::attachment_store::blob_dir_in(&session_dir(cwd));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    /// How every dialect renders one message's attachments — the thing that
    /// actually goes on the wire, and so the thing a resume has to reproduce.
    /// Asserting on this rather than on the struct is the point: a resumed
    /// attachment that is "equal" but renders differently is still a regression.
    fn rendered(m: &Message) -> Vec<serde_json::Value> {
        m.attachments
            .iter()
            .map(|a| {
                serde_json::json!({
                    "anthropic": a.anthropic_block(),
                    "responses": a.responses_item(),
                    "openai": a.openai_part(),
                })
            })
            .collect()
    }

    #[test]
    fn session_write_path_style_errors() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join(r"raw\cwd").display().to_string();
            let session = Session::new(state("write diagnostics", &cwd));
            let dir = session_dir(&cwd);
            std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
            std::fs::write(&dir, "blocked").unwrap();
            let blocked = tmp.path().join(r"blocked\parent");
            std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
            std::fs::write(&blocked, "blocked").unwrap();
            let explicit = blocked.join("child/session.json");
            for style in [true, false] {
                assert_eq!(
                    session.save("write", style).unwrap_err().to_string(),
                    format!("creating {}", hrdr_tools::display_path(&dir, style))
                );
                assert_eq!(
                    session
                        .save_to_path(&explicit, style)
                        .unwrap_err()
                        .to_string(),
                    format!(
                        "creating {}",
                        hrdr_tools::display_path(explicit.parent().unwrap(), style)
                    )
                );
            }
            let cwd = tmp.path().join(r"target\cwd").display().to_string();
            let mut st = state("target", &cwd);
            st.id = Some("write".into());
            let path = session_file_path(&cwd, "write");
            std::fs::create_dir_all(&path).unwrap();
            let session = Session::new(st.clone());
            for style in [true, false] {
                let expected = format!("writing {}", hrdr_tools::display_path(&path, style));
                assert_eq!(
                    session.save("write", style).unwrap_err().to_string(),
                    expected
                );
                assert_eq!(
                    session.save_to_path(&path, style).unwrap_err().to_string(),
                    expected
                );
                assert_eq!(
                    save_session(&st, style)
                        .err()
                        .expect("save must fail")
                        .to_string(),
                    expected
                );
                assert!(path.is_dir());
            }
            st.messages[0].attachments = vec![png(2, "blocked.png")];
            let blobs = crate::attachment_store::blob_dir(&path);
            std::fs::write(&blobs, "blocked").unwrap();
            let session = Session::new(st.clone());
            for style in [true, false] {
                let expected = format!("creating {}", hrdr_tools::display_path(&blobs, style));
                assert_eq!(
                    session.save("write", style).unwrap_err().to_string(),
                    expected
                );
                assert_eq!(
                    session.save_to_path(&path, style).unwrap_err().to_string(),
                    expected
                );
                assert_eq!(
                    save_session(&st, style)
                        .err()
                        .expect("blob save must fail")
                        .to_string(),
                    expected
                );
                assert_eq!(std::fs::read_to_string(&blobs).unwrap(), "blocked");
            }
        });
    }

    #[test]
    fn session_write_path_style_preserves_payload_and_target() {
        with_test_env(|tmp| {
            let cwd = tmp.path().join(r"raw\cwd").display().to_string();
            let st = state_with("identity", &cwd, vec![png(9, r"raw\image.png")]);
            let session = Session::new(st.clone());
            let refs = crate::attachment_store::attachment_refs(&st.messages);
            let expected =
                serde_json::to_value(session.body(session.created, refs.clone())).unwrap();
            let path = session_file_path(&cwd, "identity");
            let explicit = tmp.path().join(r"raw\child").join("snapshot.json");
            for style in [true, false] {
                assert_eq!(session.save("identity", style).unwrap(), path);
                session.save_to_path(&explicit, style).unwrap();
                for target in [&path, &explicit] {
                    let actual: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(target).unwrap()).unwrap();
                    assert_eq!(actual, expected);
                    let loaded = Session::load_path(target, style).unwrap();
                    assert_eq!(loaded.state.cwd, cwd);
                    assert_eq!(
                        serde_json::to_value(&loaded.state.messages).unwrap(),
                        serde_json::to_value(&st.messages).unwrap()
                    );
                    assert_eq!(
                        rendered(&loaded.state.messages[0]),
                        rendered(&st.messages[0])
                    );
                    assert_eq!(
                        crate::attachment_store::attachment_refs(&loaded.state.messages),
                        refs
                    );
                }
            }
        });
    }

    /// The whole point of the slice: bytes attached before a save are the same
    /// bytes, rendering the same blocks, after a resume.
    #[test]
    fn attachments_survive_a_save_and_resume() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let pdf =
                Attachment::new(b"%PDF-1.7 body".to_vec(), MediaType::Pdf, "report.pdf").unwrap();
            let st = state_with("Chat", &cwd, vec![png(1, "shot.png"), pdf]);
            let before = rendered(&st.messages[0]);
            let raw: Vec<Vec<u8>> = st.messages[0]
                .attachments
                .iter()
                .map(|a| a.bytes().to_vec())
                .collect();

            Session::new(st).save("att", true).unwrap();
            let back = Session::load(&cwd, "att", true).unwrap();

            let m = &back.state.messages[0];
            assert!(back.state.attachment_losses.is_empty(), "nothing was lost");
            assert_eq!(m.attachments.len(), 2);
            assert_eq!(
                m.attachments
                    .iter()
                    .map(|a| a.bytes().to_vec())
                    .collect::<Vec<_>>(),
                raw,
                "the bytes come back identical"
            );
            assert_eq!(
                m.attachments
                    .iter()
                    .map(|a| a.media_type())
                    .collect::<Vec<_>>(),
                vec![MediaType::Png, MediaType::Pdf],
            );
            assert_eq!(
                m.attachments
                    .iter()
                    .map(|a| a.filename())
                    .collect::<Vec<_>>(),
                vec!["shot.png", "report.pdf"],
            );
            assert_eq!(rendered(m), before, "every dialect renders it as before");
            // And the text is untouched — nothing was lost, so nothing is annotated.
            assert_eq!(m.content.as_deref(), Some("hi"));
            assert_eq!(blobs_in(&cwd).len(), 2, "one blob per distinct attachment");
        });
    }

    /// Content addressing: the same image on two messages is one file, and both
    /// messages get it back.
    #[test]
    fn one_image_on_two_messages_is_stored_once() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let mut st = state_with("Chat", &cwd, vec![png(7, "first.png")]);
            // A second user turn attaching byte-identical content under another name.
            let mut second = Message::user("again");
            second.attachments = vec![png(7, "second.png")];
            st.messages.push(second);

            Session::new(st).save("dup", true).unwrap();
            assert_eq!(blobs_in(&cwd).len(), 1, "identical bytes → one blob");

            let back = Session::load(&cwd, "dup", true).unwrap();
            assert!(back.state.attachment_losses.is_empty());
            let names: Vec<&str> = back
                .state
                .messages
                .iter()
                .flat_map(|m| m.attachments.iter().map(|a| a.filename()))
                .collect();
            assert_eq!(
                names,
                vec!["first.png", "second.png"],
                "both messages resolve the shared blob, each keeping its own name"
            );
            for m in &back.state.messages {
                assert_eq!(m.attachments[0].bytes(), &png_bytes(7, 64)[..]);
            }
        });
    }

    /// The regression that matters: a conversation with no attachments writes
    /// exactly the file it wrote before the blob store existed — no extra key,
    /// and no `blobs/` directory.
    #[test]
    fn a_session_without_attachments_writes_the_same_file() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let path = Session::new(state("Chat", &cwd))
                .save("plain", true)
                .unwrap();

            let json = std::fs::read_to_string(&path).unwrap();
            assert!(
                !json.contains("attachments"),
                "no attachment key is written: {json}"
            );
            let v: serde_json::Value = serde_json::from_str(&json).unwrap();
            let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                vec![
                    "base_url",
                    "created",
                    "crons",
                    "cwd",
                    "goals",
                    "messages",
                    "model",
                    "name",
                    "named_by_user",
                    "read_only",
                    "todos",
                    "updated",
                    "usage",
                    "version",
                ],
                "the on-disk shape is unchanged"
            );
            assert!(
                !crate::attachment_store::blob_dir(&path).exists(),
                "no blob directory is created for a session with nothing to store"
            );
        });
    }

    /// A blob deleted behind the session's back. The attachment is dropped — and
    /// BOTH readers are told: the user, through the returned loss list (the TUI
    /// prints one line per entry), and the model, through the message text, which
    /// still carries the "--- Attached files ---" block naming the file.
    #[test]
    fn a_missing_blob_is_reported_not_swallowed() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let mut st = state_with("Chat", &cwd, vec![png(3, "gone.png")]);
            st.messages[0].content =
                Some("what is this\n\n--- Attached files ---\nImage 1: gone.png\n".into());
            let path = Session::new(st).save("lost", true).unwrap();

            // Delete the one blob, by name, exactly as a `rm` on the store would.
            let blobs = blobs_in(&cwd);
            assert_eq!(blobs.len(), 1);
            std::fs::remove_file(crate::attachment_store::blob_dir(&path).join(&blobs[0])).unwrap();

            let back = Session::load(&cwd, "lost", true).unwrap();
            let m = &back.state.messages[0];
            assert!(
                m.attachments.is_empty(),
                "the attachment is dropped, not resurrected empty"
            );
            assert_eq!(
                back.state.attachment_losses,
                vec![crate::AttachmentLoss {
                    filename: "gone.png".into(),
                    reason: crate::AttachmentLossReason::Missing,
                }],
                "the loss is surfaced for the user"
            );
            let text = m.content.as_deref().unwrap();
            assert!(
                text.contains("--- Attachments unavailable ---")
                    && text.contains("gone.png: its stored copy is missing"),
                "the message itself stops claiming an image it no longer has: {text}"
            );

            // Saving again records no reference for it, so a second resume has
            // nothing left to lose and does not annotate the text twice.
            Session::new(back.state.clone()).save("lost", true).unwrap();
            let again = Session::load(&cwd, "lost", true).unwrap();
            assert!(again.state.attachment_losses.is_empty());
            assert_eq!(again.state.messages[0].content.as_deref(), Some(text));
        });
    }

    /// A blob whose bytes were corrupted is never handed to a model as an image:
    /// the digest check catches it and it is reported like any other loss.
    #[test]
    fn a_corrupt_blob_is_never_rendered() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let path = Session::new(state_with("Chat", &cwd, vec![png(5, "bad.png")]))
                .save("corrupt", true)
                .unwrap();
            let name = blobs_in(&cwd).remove(0);
            // Still a valid PNG header, still the right length — only the checksum
            // can tell. Overwritten in place, as filesystem damage would.
            std::fs::write(
                crate::attachment_store::blob_dir(&path).join(&name),
                png_bytes(6, 64),
            )
            .unwrap();

            let back = Session::load(&cwd, "corrupt", true).unwrap();
            assert_eq!(
                back.state.attachment_losses,
                vec![crate::AttachmentLoss {
                    filename: "bad.png".into(),
                    reason: crate::AttachmentLossReason::Corrupt,
                }]
            );
            assert!(
                back.state.messages[0].attachments.is_empty(),
                "nothing to render, so nothing reaches a request body"
            );
            assert!(rendered(&back.state.messages[0]).is_empty());
        });
    }

    /// Retention's purge takes the purged session's blobs with it — but a blob
    /// the surviving session also references is not the purged session's to
    /// delete, and stays.
    #[test]
    fn purging_a_session_collects_only_its_own_blobs() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let month = 30 * 24 * 60 * 60;

            // Auto-named and old → purged. Holds a shared image and one of its own.
            let mut doomed = state_with("doomed", &cwd, vec![png(1, "shared.png")]);
            let mut only_mine = Message::user("mine");
            only_mine.attachments = vec![png(2, "only-mine.png")];
            doomed.messages.push(only_mine);
            save_aged_session(doomed, "doomed", month + 1000);

            // User-named → survives the purge (it is compressed instead), and
            // references the same image bytes as the doomed one.
            let mut keeper = state_with("keeper", &cwd, vec![png(1, "shared.png")]);
            keeper.named_by_user = true;
            save_aged_session(keeper, "keeper", month + 1000);

            let shared = crate::AttachmentRef::of(&png(1, "x.png")).sha256;
            let orphan = crate::AttachmentRef::of(&png(2, "x.png")).sha256;
            assert_eq!(blobs_in(&cwd), {
                let mut v = vec![shared.clone(), orphan.clone()];
                v.sort();
                v
            });

            // Age the blobs past the GC's grace window so the orphan is collected.
            let blob_dir = crate::attachment_store::blob_dir_in(&session_dir(&cwd));
            age_file(&blob_dir.join(&shared), month + 1000);
            age_file(&blob_dir.join(&orphan), month + 1000);

            sweep_sessions(Some(7 * 24 * 60 * 60), Some(month));

            assert!(
                !session_file_path(&cwd, "doomed").exists(),
                "the auto-named session was purged"
            );
            assert_eq!(
                blobs_in(&cwd),
                vec![shared.clone()],
                "the purged session's own blob is collected; the shared one is not"
            );
            // And the survivor still resolves it.
            let kept = Session::load(&cwd, "keeper", true).unwrap();
            assert!(kept.state.attachment_losses.is_empty());
            assert_eq!(
                kept.state.messages[0].attachments[0].bytes(),
                &png_bytes(1, 64)[..],
                "the shared blob still serves the session that survived"
            );
        });
    }

    // ── attachments: the blob store's cross-process lock ──────────────────────

    /// The GC is exclusive. While a peer holds the store lock it may be mid-save
    /// — writing a blob, not yet the session file that names it — so a mark set
    /// built now can miss a live digest. The collection is skipped whole.
    #[test]
    fn the_blob_gc_skips_a_locked_store() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let blobs = crate::attachment_store::blob_dir_in(dir);
        std::fs::create_dir_all(&blobs).unwrap();
        let orphan = "a".repeat(64);
        std::fs::write(blobs.join(&orphan), b"x").unwrap();
        // Far past the sweep's grace window, so the lock is the only thing that
        // can spare it — and a lock is what a live peer holds.
        age_file(&blobs.join(&orphan), 30 * 24 * 60 * 60);

        let held = crate::attachment_store::lock_blob_store(dir).unwrap();
        collect_blob_garbage(dir);
        assert!(
            blobs.join(&orphan).exists(),
            "no sweeping while the store is locked"
        );

        // …and the same call collects it once the store is free, so the test
        // above is passing on the lock and not on a sweep that never works.
        drop(held);
        collect_blob_garbage(dir);
        assert!(
            !blobs.join(&orphan).exists(),
            "an unlocked store is collected as before"
        );
    }

    /// A contended lock must degrade, never abort: losing the user's attachment
    /// (or their whole session file) would be far worse than the race the lock
    /// closes. The save waits out its acquire budget, gives up, and writes.
    #[test]
    fn a_save_with_attachments_waits_for_the_lock_then_writes_anyway() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            std::fs::create_dir_all(&dir).unwrap();
            let _held = crate::attachment_store::lock_blob_store(&dir).unwrap();

            let started = std::time::Instant::now();
            Session::new(state_with("Chat", &cwd, vec![png(1, "shot.png")]))
                .save("att", true)
                .unwrap();
            let elapsed = started.elapsed();

            // A timing assertion, and deliberately a loose one: an acquire that
            // never succeeds sleeps `LOCK_ACQUIRE_ATTEMPTS` × `LOCK_RETRY_DELAY`
            // (≈5s in `store_lock`) before giving up, while a save that never
            // tried for the lock returns in milliseconds. Two seconds sits far
            // from both ends, so neither a loaded runner (which only ever makes
            // the contended case slower) nor a fast one can cross it.
            assert!(
                elapsed >= std::time::Duration::from_secs(2),
                "the save contended for the blob lock, taking {elapsed:?}"
            );
            assert!(
                session_file_path(&cwd, "att").exists(),
                "the session file still landed"
            );
            assert_eq!(
                blobs_in(&cwd),
                vec![crate::AttachmentRef::of(&png(1, "shot.png")).sha256],
                "and so did its blob"
            );
        });
    }

    /// The overwhelmingly common save — no attachments at all, once per tool
    /// round — contributes nothing to the GC's mark set and must not pay for the
    /// lock. Nothing in the filesystem can show a lock that was never taken, so
    /// the observable is time: this save cannot have waited on the held lock.
    #[test]
    fn a_save_without_attachments_does_not_take_the_lock() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let dir = session_dir(&cwd);
            std::fs::create_dir_all(&dir).unwrap();
            let _held = crate::attachment_store::lock_blob_store(&dir).unwrap();

            let started = std::time::Instant::now();
            Session::new(state("Chat", &cwd))
                .save("plain", true)
                .unwrap();
            let elapsed = started.elapsed();

            // The same timing assertion from the other side (see the note there):
            // one second is a fifth of the ≈5s a contended acquire would burn, and
            // twenty times what writing a one-message session costs.
            assert!(
                elapsed < std::time::Duration::from_secs(1),
                "no lock was waited on, taking {elapsed:?}"
            );
            assert!(session_file_path(&cwd, "plain").exists());
        });
    }

    /// A sub-agent's snapshot goes through `save_to_path`, which owns a second
    /// copy of the guard — and locks the store beside the file it is writing, not
    /// the file itself. Same contract as `save`: it waits, then writes regardless.
    #[test]
    fn save_to_path_locks_the_blob_store_beside_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("subagents").join("child");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let _held = crate::attachment_store::lock_blob_store(&dir).unwrap();

        let started = std::time::Instant::now();
        Session::new(state_with("Child", "/tmp", vec![png(3, "shot.png")]))
            .save_to_path(&path, true)
            .unwrap();
        let elapsed = started.elapsed();

        // Timing again, and for the same reason (see the note in
        // `a_save_with_attachments_waits_for_the_lock_then_writes_anyway`): it is
        // the only way to tell a lock that was taken from one that was not.
        assert!(
            elapsed >= std::time::Duration::from_secs(2),
            "it contended for the store beside the file, taking {elapsed:?}"
        );
        assert!(path.exists(), "the snapshot still landed");
        assert!(
            crate::attachment_store::blob_dir(&path)
                .join(crate::AttachmentRef::of(&png(3, "shot.png")).sha256)
                .exists(),
            "and so did its blob"
        );
    }

    /// A session file the sweep cannot parse may reference anything, so the GC
    /// refuses to run at all rather than guess.
    #[test]
    fn an_unreadable_session_stops_the_blob_gc() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let month = 30 * 24 * 60 * 60;
            save_aged_session(
                state_with("doomed", &cwd, vec![png(1, "a.png")]),
                "doomed",
                month + 1000,
            );
            let digest = crate::AttachmentRef::of(&png(1, "a.png")).sha256;
            std::fs::write(session_dir(&cwd).join("broken.json"), "not valid json").unwrap();

            age_file(
                &crate::attachment_store::blob_dir_in(&session_dir(&cwd)).join(&digest),
                month + 1000,
            );

            sweep_sessions(None, Some(month));

            assert!(!session_file_path(&cwd, "doomed").exists(), "still purged");
            assert_eq!(
                blobs_in(&cwd),
                vec![digest],
                "the blob is kept: a session we cannot read might need it"
            );
        });
    }
}

#[cfg(test)]
mod roundtrip_audit {
    use super::tests::{state, with_test_env};
    use super::*;
    use crate::EntryKind;

    /// The audit: a `SessionState` with every field populated, encoded to the
    /// session file's JSON and decoded back, must come out identical — except for
    /// the transcript, which is no longer embedded in the `.json` (it lives in the
    /// sibling `<id>.jsonl`; see `transcript_rebuilds_from_the_sibling_jsonl`).
    ///
    /// This is the load-bearing property of the design ("save is a serialize,
    /// load is an assignment"), so it gets an explicit test rather than trust.
    #[test]
    fn state_to_json_to_state_is_lossless_except_for_the_transcript() {
        let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
        let mut assistant = Message::assistant("hello");
        assistant.reasoning_content = Some("secret thoughts".into());

        let state = SessionState {
            name: "Chat".into(),
            named_by_user: true, // round-trips through the file like any other field
            read_only: true,     // ditto — a revive reads the run's scope back off it
            id: Some("chat".into()), // NOT persisted: it is the file name
            model: "go://m".parse().unwrap(),
            provider_unset: false,
            base_url: "http://x/v1".into(),
            cwd: "/tmp/p".into(),
            messages: vec![Message::user("hi"), assistant],
            todos: vec![hrdr_tools::TodoItem {
                content: "task".into(),
                id: 0,
                status: "completed".into(),
                evidence: None,
                waits_on: None,
            }],
            goals: vec![hrdr_tools::GoalItem {
                content: "a goal".into(),
                id: 1,
                status: "pending".into(),
            }],
            crons: vec![hrdr_tools::CronItem {
                id: 1,
                schedule: "*/30 * * * *".into(),
                content: "check the CI".into(),
            }],
            transcript: vec![
                Entry::at(EntryKind::Header, t),
                Entry::at(EntryKind::User("hi".into()), t),
                Entry::at(
                    EntryKind::Reasoning {
                        text: "thinking".into(),
                        took_ms: Some(900),
                    },
                    t,
                ),
                Entry::at(EntryKind::Assistant("hello".into()), t),
                Entry::at(
                    EntryKind::Tool {
                        id: "c1".into(),
                        name: "bash".into(),
                        args: "{}".into(),
                        result: "out".into(),
                        ok: true,
                        done: true, // NOT persisted: view state
                    },
                    t,
                ),
                Entry::at(EntryKind::System("note".into()), t),
                Entry::at(EntryKind::Stats("✓ 1 tok".into()), t),
                Entry::at(EntryKind::Diff("+added".into()), t),
            ],
            usage: SessionUsage {
                tokens_in: 10,
                tokens_out: 5,
                cost_usd: 0.25,
                cost_partial: false,
                last_prompt_tokens: Some(10),
                last_completion_tokens: Some(5),
                context_window: Some(1000),
                ..Default::default()
            },
            turn_in_progress: true,
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 3,
                kind: "command".into(),
                label: "ci".into(),
                command_type: Some("watch".into()),
                last_log: Some("make: *** [test] Error 1".into()),
            }],
            clean_shutdown: true,
            // The durable pointer of a finished run: what a resume finds its
            // transcript and snapshot by.
            subagent_runs: vec![PersistedSubagentRun {
                spawn_bg_id: 4,
                label: "review the diff".into(),
                transcript_dir: PathBuf::from("/tmp/p/sessions/subagents/abc"),
                transcript_stem: "007-review-the-diff".into(),
                snapshot: Some(PathBuf::from("/tmp/p/sessions/subagents/007.json")),
                model: "go://m".parse().unwrap(),
                base_url: "http://x/v1".into(),
                cwd: PathBuf::from("/tmp/p"),
                read_only: true,
                allowed_tools: Some(vec!["read".into(), "grep".into()]),
                sandbox: hrdr_tools::SandboxMode::Read,
                unix_style_paths: false,
                finished_at: Some(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
                ),
            }],
            // The id counter's high-water mark: a resume seeds above it.
            last_id: 41,
            acp_session: Some(PersistedAcpSession {
                provider: "agy".into(),
                session_id: "sess-remote-1".into(),
                reported_cost: Default::default(),
            }),
            // Both are per-load scratch, not conversation state: a save describes
            // the attachments on the messages, and a load fills these in.
            attachment_refs: Vec::new(),
            attachment_losses: Vec::new(),
        };

        let json = serde_json::to_string(&Session::new(state.clone())).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        // Everything the file carries comes back byte-identical.
        assert_eq!(back.name, state.name);
        assert_eq!(back.model, state.model);
        assert_eq!(back.base_url, state.base_url);
        assert_eq!(back.cwd, state.cwd);
        assert_eq!(back.usage, state.usage);
        assert_eq!(back.turn_in_progress, state.turn_in_progress);
        assert_eq!(back.clean_shutdown, state.clean_shutdown);
        assert_eq!(back.active_background_tasks, state.active_background_tasks);
        assert_eq!(
            back.subagent_runs, state.subagent_runs,
            "a finished run's pointer round-trips whole: stem, snapshot, scope and end time"
        );
        assert_eq!(back.last_id, state.last_id);
        assert_eq!(back.acp_session, state.acp_session);
        assert_eq!(back.todos.len(), 1);
        assert_eq!(back.todos[0].content, "task");
        assert_eq!(back.goals.len(), 1);
        assert_eq!(back.goals[0].content, "a goal");
        assert_eq!(back.goals[0].status, "pending");
        assert_eq!(back.crons.len(), 1);
        assert_eq!(back.crons[0].schedule, "*/30 * * * *");
        assert_eq!(back.crons[0].content, "check the CI");
        assert_eq!(back.messages.len(), 2);
        // The transcript is deliberately NOT in the `.json` any more — it is
        // written to the sibling jsonl and rebuilt on load. A bare `from_str`
        // (no sibling file) therefore yields an empty one.
        assert!(
            back.transcript.is_empty(),
            "transcript is not embedded in the .json"
        );
    }

    /// A resume seeds the session's id counter from this, so it must see the
    /// highest id of every kind the file carries — whichever kind holds it.
    #[test]
    fn the_highest_persisted_id_covers_every_kind_the_file_carries() {
        let todo = |id| hrdr_tools::TodoItem {
            content: "t".into(),
            id,
            status: "pending".into(),
            evidence: None,
            waits_on: None,
        };
        let base = || SessionState {
            last_id: 2,
            todos: vec![todo(3)],
            goals: vec![hrdr_tools::GoalItem {
                content: "g".into(),
                id: 4,
                status: "pending".into(),
            }],
            crons: vec![hrdr_tools::CronItem {
                id: 5,
                schedule: "*/30 * * * *".into(),
                content: "c".into(),
            }],
            subagent_runs: vec![PersistedSubagentRun {
                spawn_bg_id: 6,
                ..Default::default()
            }],
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 7,
                kind: "command".into(),
                label: "ci".into(),
                command_type: None,
                last_log: None,
            }],
            ..Default::default()
        };
        assert_eq!(base().highest_persisted_id(), 7, "a running task's id");
        let mut s = base();
        s.last_id = 90;
        assert_eq!(s.highest_persisted_id(), 90, "the saved counter");
        let mut s = base();
        s.todos.push(todo(91));
        assert_eq!(s.highest_persisted_id(), 91, "a todo's id");
        let mut s = base();
        s.goals[0].id = 92;
        assert_eq!(s.highest_persisted_id(), 92, "a goal's id");
        let mut s = base();
        s.crons[0].id = 93;
        assert_eq!(s.highest_persisted_id(), 93, "a cron's id");
        let mut s = base();
        s.subagent_runs[0].spawn_bg_id = 94;
        assert_eq!(s.highest_persisted_id(), 94, "a sub-agent run's id");
        assert_eq!(
            SessionState::default().highest_persisted_id(),
            0,
            "a file with no ids seeds nothing"
        );
    }

    /// The fields that deliberately do not survive a bare JSON round-trip, and
    /// why: the `id` (it is the file name) and the whole transcript (it lives in
    /// the sibling jsonl now).
    #[test]
    fn the_only_lossy_fields_are_the_intended_ones() {
        let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
        let state = SessionState {
            id: Some("chat".into()),
            transcript: vec![Entry::at(
                EntryKind::Tool {
                    id: "c1".into(),
                    name: "bash".into(),
                    args: "{}".into(),
                    result: String::new(),
                    ok: true,
                    done: true,
                },
                t,
            )],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        // `id` is the file's *name*, so it isn't stored inside it. `Session::load_path`
        // fills it from the path; a bare `from_str` leaves it None.
        assert_eq!(back.id, None, "id comes from the file name");
        let top: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            top.get("id").is_none(),
            "no session id key at the top level: {json}"
        );

        // The transcript key is absent from the serialized file entirely — it is
        // written incrementally to `<id>.jsonl`, not re-serialized here on every
        // save (the O(n²) this design removes).
        assert!(
            top.get("transcript").is_none(),
            "no transcript key in the .json: {json}"
        );
        assert!(back.transcript.is_empty(), "and none comes back from it");
    }

    /// The other half of the audit: the transcript round-trips through the sibling
    /// `<id>.jsonl`, folded back through the SAME reducer the live path uses, with
    /// tool args and results intact. This is what a resume actually rebuilds from.
    #[test]
    fn transcript_rebuilds_from_the_sibling_jsonl() {
        use crate::transcript_log::{Record, TranscriptLog};
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            // Save the snapshot (messages + metadata, no transcript).
            let st = state("Jsonl Rebuild", &cwd);
            Session::new(st).save("jsonl-rebuild", true).unwrap();

            // Write the sibling transcript as the live path would: a user turn, a
            // reply, and a tool call with args + result.
            let path = session_transcript_path(&cwd, "jsonl-rebuild");
            let mut w = TranscriptLog::append(&path).unwrap();
            w.write(&Record::Steered {
                text: "audit the config".into(),
            });
            w.write(&Record::Text {
                chunk: "on it".into(),
            });
            w.write(&Record::ToolStart {
                id: "c1".into(),
                name: "read".into(),
                args: r#"{"path":"config.toml"}"#.into(),
            });
            w.write(&Record::ToolEnd {
                id: "c1".into(),
                name: "read".into(),
                result: "port = 8080".into(),
                ok: true,
            });
            drop(w);

            // Load rebuilds the transcript from that jsonl.
            let back = Session::load(&cwd, "jsonl-rebuild", true).unwrap().state;
            let kinds: Vec<&EntryKind> = back.transcript.iter().map(|e| &e.kind).collect();
            assert!(
                matches!(
                    kinds.as_slice(),
                    [EntryKind::User(u), EntryKind::Assistant(_), EntryKind::Tool { .. }]
                        if u == "audit the config"
                ),
                "folded from the jsonl in order: {kinds:?}"
            );
            let tool = back
                .transcript
                .iter()
                .find_map(|e| match &e.kind {
                    EntryKind::Tool { args, result, .. } => Some((args.clone(), result.clone())),
                    _ => None,
                })
                .expect("a folded tool entry");
            assert!(tool.0.contains("config.toml"), "tool args survive");
            assert!(tool.1.contains("8080"), "tool result survives");
        });
    }

    /// A session file must preserve the model's thinking, even though
    /// `Message`'s own `Serialize` (the OpenAI wire format) drops it.
    ///
    /// Regression: the session file reused that wire impl, so `reasoning_content`
    /// and `anthropic_thinking_blocks` were silently discarded. Losing the latter
    /// breaks a resumed Anthropic conversation whose last assistant turn has a
    /// pending `tool_use`: the API requires the signed thinking block on the
    /// follow-up turn, and it was gone.
    #[test]
    fn message_thinking_survives_the_file() {
        let block = serde_json::json!({
            "type": "thinking",
            "thinking": "step by step",
            "signature": "sig-abc",
        });
        let mut assistant = Message::assistant("hello");
        assistant.reasoning_content = Some("secret thoughts".into());
        assistant.anthropic_thinking_blocks = vec![block.clone()];

        let state = SessionState {
            messages: vec![Message::user("hi"), assistant],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        assert_eq!(
            back.messages[1].reasoning_content.as_deref(),
            Some("secret thoughts"),
            "reasoning survives: {json}"
        );
        assert_eq!(
            back.messages[1].anthropic_thinking_blocks,
            vec![block],
            "the signed thinking block survives verbatim: {json}"
        );
        // Messages with no thinking don't grow empty keys.
        assert_eq!(back.messages[0].reasoning_content, None);
        assert!(back.messages[0].anthropic_thinking_blocks.is_empty());
        assert!(
            !json.contains("\"anthropic_thinking_blocks\":[]"),
            "no empty thinking arrays written: {json}"
        );
    }

    /// A resumed Codex/Responses conversation must keep its reasoning chain.
    ///
    /// The items are `skip_serializing` on the wire form (they are Responses-API
    /// objects, meaningless to every other endpoint), so the session file has to
    /// re-insert them exactly as it does the Anthropic thinking blocks. Without
    /// this the resume silently loses the chain: the model re-derives its whole
    /// plan, and pays output tokens to do it, on every tool round afterwards.
    #[test]
    fn responses_reasoning_items_survive_the_file() {
        let item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{"type": "summary_text", "text": "plan"}],
            "encrypted_content": "ENC_ABC",
        });
        let mut assistant = Message::assistant("hello");
        assistant.responses_reasoning_items = vec![item.clone()];

        let state = SessionState {
            messages: vec![Message::user("hi"), assistant],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        assert_eq!(
            back.messages[1].responses_reasoning_items,
            vec![item],
            "the encrypted reasoning item survives verbatim: {json}"
        );
        // Messages with no items don't grow empty keys.
        assert!(back.messages[0].responses_reasoning_items.is_empty());
        assert!(
            !json.contains("\"responses_reasoning_items\":[]"),
            "no empty reasoning-item arrays written: {json}"
        );
    }

    /// The same, through an actual file: save, load, and the encrypted reasoning
    /// item is still there to replay in the next Responses request.
    #[test]
    fn responses_reasoning_items_survive_a_real_save_and_load() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let item = serde_json::json!({
                "type": "reasoning", "id": "rs_1", "encrypted_content": "ENC_ABC",
            });
            let mut assistant = Message::assistant("hi");
            assistant.responses_reasoning_items = vec![item.clone()];

            let mut st = state("Reasoning", &cwd);
            st.messages.push(assistant);
            Session::new(st).save("reasoning", true).unwrap();

            let back = Session::load(&cwd, "reasoning", true).unwrap().state;
            assert_eq!(
                back.messages.last().unwrap().responses_reasoning_items,
                vec![item]
            );
        });
    }

    /// The same, through an actual file: save, load, and the signed thinking
    /// block is still there for the follow-up Anthropic turn.
    #[test]
    fn thinking_survives_a_real_save_and_load() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let block = serde_json::json!({"type": "thinking", "signature": "sig-1"});
            let mut assistant = Message::assistant("hi");
            assistant.anthropic_thinking_blocks = vec![block.clone()];

            let mut st = state("Thinking", &cwd);
            st.messages.push(assistant);
            Session::new(st).save("thinking", true).unwrap();

            let back = Session::load(&cwd, "thinking", true).unwrap().state;
            assert_eq!(
                back.messages.last().unwrap().anthropic_thinking_blocks,
                vec![block]
            );
        });
    }

    /// The wire invariant is untouched: `Message`'s own `Serialize` — what
    /// `ChatRequest` puts on the OpenAI wire — still drops every one of the
    /// reasoning fields. Only the session file's encoding adds them back.
    #[test]
    fn the_openai_wire_form_still_drops_thinking() {
        let mut assistant = Message::assistant("hello");
        assistant.reasoning_content = Some("secret thoughts".into());
        assistant.anthropic_thinking_blocks = vec![serde_json::json!({"type": "thinking"})];
        assistant.responses_reasoning_items =
            vec![serde_json::json!({"type": "reasoning", "encrypted_content": "ENC_ABC"})];

        let wire = serde_json::to_string(&assistant).unwrap();
        assert!(!wire.contains("secret thoughts"), "{wire}");
        assert!(!wire.contains("anthropic_thinking_blocks"), "{wire}");
        assert!(!wire.contains("reasoning_content"), "{wire}");
        assert!(!wire.contains("responses_reasoning_items"), "{wire}");
        assert!(!wire.contains("ENC_ABC"), "{wire}");
    }

    /// Origin markers survive a session-file round-trip, so real user turns stay
    /// distinguishable from injected context after a resume. The wire form
    /// (OpenAI request) must never carry the origin field.
    #[test]
    fn synthetic_origin_survives_session_file_and_is_absent_from_wire() {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let nudge = Message {
            origin: crate::MessageOrigin::Nudge,
            ..Message::user("nudge")
        };
        let tool = Message {
            origin: crate::MessageOrigin::Tool,
            ..Message::user("bg result")
        };
        // A resumed session must still know its summary is a summary, or the
        // next compaction summarizes it again and the tail loses a real turn.
        let summary = Message {
            origin: crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow),
            ..Message::user("summary of earlier conversation")
        };

        let st = SessionState {
            cwd: cwd.clone(),
            messages: vec![
                Message::user("real"),
                nudge.clone(),
                tool.clone(),
                summary.clone(),
            ],
            ..Default::default()
        };

        // — Wire form (Message's own Serialize) drops origin —
        for m in [&nudge, &tool, &summary] {
            let wire = serde_json::to_string(m).unwrap();
            assert!(
                !wire.contains("origin"),
                "origin must not appear on the wire: {wire}"
            );
        }

        // — Session file round-trip preserves origin —
        let json = serde_json::to_string(&Session::new(st)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        assert_eq!(back.messages.len(), 4);
        assert_eq!(
            back.messages[0].origin,
            crate::MessageOrigin::User,
            "default-origin messages retain User"
        );
        assert_eq!(
            back.messages[1].origin,
            crate::MessageOrigin::Nudge,
            "Nudge origin survives session file"
        );
        assert_eq!(
            back.messages[2].origin,
            crate::MessageOrigin::Tool,
            "Tool origin survives session file"
        );
        assert_eq!(
            back.messages[3].origin,
            crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow),
            "the Summary tag AND the reason it carries survive a session file"
        );

        // — Old session files (no origin field) default to User on read —
        let old = r#"{"version":2,"created":0,"updated":0,"cwd":"/tmp","messages":[{"role":"user","content":"legacy"}]}"#;
        let parsed: Session = serde_json::from_str(old).unwrap();
        assert_eq!(
            parsed.state.messages[0].origin,
            crate::MessageOrigin::User,
            "a message without an origin field defaults to User"
        );
    }
}

/// The on-disk migration: an old session file is DATA, and opens without a word.
#[cfg(test)]
mod migration_tests {
    use super::*;

    /// A v1 file carrying BOTH halves is folded into one identity on read.
    #[test]
    fn a_legacy_session_with_both_halves_migrates_silently() {
        let v1 = serde_json::json!({
            "version": 1,
            "created": 1_700_000_000u64,
            "updated": 1_700_000_000u64,
            "name": "old chat",
            "model": "deepseek/deepseek-chat",
            "provider": "openrouter",
            "base_url": "https://openrouter.ai/api/v1",
            "cwd": "/tmp/p",
        });
        let back: Session = serde_json::from_value(v1).expect("an old session still loads");
        assert_eq!(
            back.state.model,
            "openrouter://deepseek/deepseek-chat".parse().unwrap(),
            "the two halves are paired up at the read"
        );
        assert!(
            !back.state.provider_unset,
            "the file named a provider, so nothing needs supplying"
        );
        assert_eq!(back.state.name, "old chat", "and the rest is untouched");

        // What is written back is the new, coupled form — one key, one string.
        let json = serde_json::to_value(Session::new(back.state)).unwrap();
        assert_eq!(json["model"], "openrouter://deepseek/deepseek-chat");
        assert!(
            json.get("provider").is_none(),
            "the split key is gone: {json}"
        );
        assert_eq!(json["version"], 2);
    }

    /// A v1 file with a model but NO provider means "this model, on the provider
    /// currently in effect" — which the file cannot know, so it is flagged and the
    /// resume supplies it. It is never silently rehomed onto `local`.
    #[test]
    fn a_legacy_model_only_session_defers_to_the_provider_in_effect() {
        let v1 = serde_json::json!({
            "version": 1,
            "created": 0u64,
            "updated": 0u64,
            "model": "kimi-k2",
        });
        let back: Session = serde_json::from_value(v1).expect("loads");
        assert!(
            back.state.provider_unset,
            "the provider half is a placeholder, to be supplied by the resume"
        );
        assert_eq!(
            back.state.model.model(),
            "kimi-k2",
            "the model is the file's"
        );

        // What the resume then does with it (the TUI's `adopt_state`): the model,
        // on the identity in force.
        let in_force: ModelRef = "zen://grok-code".parse().unwrap();
        assert_eq!(
            ModelSpec::ModelOnly(back.state.model.model().to_string())
                .apply(&in_force)
                .unwrap(),
            "zen://kimi-k2".parse().unwrap()
        );
    }

    /// A session file written before sub-agent runs were persisted has no such
    /// key; it loads with none rather than failing, which is what keeps an old
    /// conversation openable.
    #[test]
    fn a_session_from_before_subagent_runs_existed_loads_with_none() {
        let old = serde_json::json!({
            "version": 2,
            "created": 1_700_000_000u64,
            "updated": 1_700_000_000u64,
            "name": "old chat",
            "model": "zen://kimi-k2",
            "cwd": "/tmp/p",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let back: Session = serde_json::from_value(old).expect("an old session still loads");
        assert!(
            back.state.subagent_runs.is_empty(),
            "no runs were recorded, so none are invented"
        );
    }

    /// A v2 file is just read: one key, one string, no migration at all.
    #[test]
    fn a_v2_session_round_trips_as_one_key() {
        let st = SessionState {
            model: "zen://kimi-k2".parse().unwrap(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(st)).unwrap();
        assert!(json.contains("\"model\":\"zen://kimi-k2\""), "{json}");
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(back.state.model, "zen://kimi-k2".parse().unwrap());
        assert!(!back.state.provider_unset);
        assert_eq!(back.version, SESSION_VERSION);
    }

    /// A present but malformed `model` field (e.g. `"://"` with an empty
    /// provider) is a load error — the file must be fixable by hand.
    /// Absent or empty model fields still get the legacy fallback.
    #[test]
    fn malformed_present_model_identity_is_a_load_error() {
        let json = r#"{"version":2,"created":0,"updated":0,"model":"://","name":"bad"}"#;
        let err = serde_json::from_str::<Session>(json).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("expected") || msg.contains("Empty") || msg.contains("provider"),
            "error message about malformed model: {msg}"
        );
    }

    /// An absent model field in a v2 file still gets the default identity,
    /// not an error — preserving the legacy fallback.
    #[test]
    fn absent_model_field_gets_default_identity() {
        let json = r#"{"version":2,"created":0,"updated":0,"name":"no-model"}"#;
        let back: Session = serde_json::from_str(json).unwrap();
        assert_eq!(
            back.state.model.to_string(),
            crate::DEFAULT_MODEL_REF,
            "missing model gets the default"
        );
        assert!(
            back.state.provider_unset,
            "a file with no model is flagged as provider_unset"
        );
    }

    fn assistant_with_tool_call(id: &str, name: &str) -> Message {
        let mut msg = Message::assistant("");
        msg.content = None;
        msg.tool_calls = Some(vec![hrdr_llm::ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: hrdr_llm::FunctionCall {
                name: name.to_string(),
                arguments: "{}".to_string(),
                parsed_arguments: None,
            },
        }]);
        msg
    }

    #[test]
    fn restored_with_turn_in_progress_repairs_dangling_tool_call_with_restart_reason() {
        let state = SessionState {
            messages: vec![
                Message::user("run the build"),
                assistant_with_tool_call("call-1", "shell"),
            ],
            transcript: vec![
                Entry::user("run the build"),
                Entry::tool_running("call-1", "shell", r#"{"command":"cargo build"}"#),
            ],
            turn_in_progress: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress, "flag cleared after restore");

        // Model sees RESTART_TOOL_RESULT on the repaired tool result (not bare `[interrupted]`).
        let tool_msg = restored
            .messages
            .iter()
            .find(|m| m.role == crate::MessageRole::Tool)
            .expect("dangling tool call repaired");
        assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(tool_msg.content.as_deref(), Some(RESTART_TOOL_RESULT));

        // Transcript tool entry is settled with RESTART_TOOL_RESULT.
        let tool_entry = restored
            .transcript
            .iter()
            .find(|e| matches!(e.kind, crate::EntryKind::Tool { .. }))
            .expect("tool entry present");
        match &tool_entry.kind {
            crate::EntryKind::Tool {
                result, ok, done, ..
            } => {
                assert!(*done);
                assert!(!*ok);
                assert_eq!(result, RESTART_TOOL_RESULT);
            }
            other => panic!("expected Tool entry, got {other:?}"),
        }

        // No redundant extra notice since the tool call itself carries the restart cause.
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
            "repaired tool call already surfaces the restart cause"
        );
    }

    #[test]
    fn restored_without_turn_in_progress_does_not_claim_harness_restart() {
        let state = SessionState {
            messages: vec![
                Message::user("run the build"),
                assistant_with_tool_call("call-1", "shell"),
            ],
            transcript: vec![
                Entry::user("run the build"),
                Entry::tool_running("call-1", "shell", r#"{"command":"cargo build"}"#),
            ],
            turn_in_progress: false,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress);

        // No restart tool result injected into messages when turn_in_progress was false.
        assert!(
            !restored
                .messages
                .iter()
                .any(|m| m.content.as_deref() == Some(RESTART_TOOL_RESULT)),
            "must not claim harness restart when turn_in_progress was false"
        );

        // Transcript tool entry settles without claiming a harness restart.
        let tool_entry = restored
            .transcript
            .iter()
            .find(|e| matches!(e.kind, crate::EntryKind::Tool { .. }))
            .expect("tool entry present");
        match &tool_entry.kind {
            crate::EntryKind::Tool {
                result, ok, done, ..
            } => {
                assert!(*done);
                assert!(!*ok);
                assert!(result.is_empty());
            }
            other => panic!("expected Tool entry, got {other:?}"),
        }
    }

    #[test]
    fn restored_with_active_background_tasks_surfaces_summary_notice() {
        let state = SessionState {
            messages: vec![Message::user("watch ci and review")],
            transcript: vec![Entry::user("watch ci and review")],
            active_background_tasks: vec![
                PersistedBackgroundTask {
                    id: 1,
                    kind: "watch".to_string(),
                    label: "ci run".to_string(),
                    command_type: None,
                    last_log: None,
                },
                PersistedBackgroundTask {
                    id: 2,
                    kind: "task".to_string(),
                    label: "code review".to_string(),
                    command_type: None,
                    last_log: None,
                },
            ],
            ..Default::default()
        };

        let restored = state.restored();
        assert!(
            restored.active_background_tasks.is_empty(),
            "dead background tasks cleared after restore"
        );

        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "one concise summary notice");
        assert!(notices[0].contains("#1 (watch): ci run"), "{}", notices[0]);
        assert!(
            notices[0].contains("#2 (task): code review"),
            "{}",
            notices[0]
        );
        assert!(
            notices[0].contains("Re-run a task whose result you still need, or drop it."),
            "{}",
            notices[0]
        );
        assert!(
            !notices[0].contains("waits_on"),
            "no TODO waited on these, so there is no wait to clear: {}",
            notices[0]
        );

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.role, crate::MessageRole::User);
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.contains("#1 (watch): ci run"), "{body}");
        assert!(body.contains("#2 (task): code review"), "{body}");
    }

    #[test]
    fn restored_after_clean_shutdown_emits_no_notice_and_keeps_no_dead_tasks() {
        let state = SessionState {
            messages: vec![Message::user("watch ci")],
            transcript: vec![Entry::user("watch ci")],
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 5,
                kind: "command".to_string(),
                label: "ci build".to_string(),
                command_type: Some("watch".to_string()),
                last_log: Some("make: *** [all] Error 1".to_string()),
            }],
            clean_shutdown: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(
            restored.active_background_tasks.is_empty(),
            "a clean shutdown drops its (deliberately stopped) tasks"
        );
        assert!(
            !restored.clean_shutdown,
            "the marker is consumed at load; the session is live again"
        );
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
            "nothing died, so there is nothing to report: {:?}",
            restored.transcript
        );
        assert!(
            restored
                .messages
                .iter()
                .all(|m| m.origin != crate::MessageOrigin::Nudge),
            "the model is not told about a restart that did not happen"
        );
        assert_eq!(restored.messages.len(), 1);
    }

    /// The mid-turn "previous turn was interrupted" branch is gated by the same
    /// marker: a clean shutdown with the turn flag still set must not tell the
    /// model anything was interrupted.
    #[test]
    fn restored_after_clean_shutdown_skips_the_mid_turn_notice() {
        let state = SessionState {
            messages: vec![Message::user("run the build")],
            transcript: vec![Entry::user("run the build")],
            turn_in_progress: true,
            clean_shutdown: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
            "a deliberate exit did not interrupt a turn: {:?}",
            restored.transcript
        );
        assert!(
            restored
                .messages
                .iter()
                .all(|m| m.origin != crate::MessageOrigin::Nudge),
            "the model is not nudged about a restart that did not happen"
        );
    }

    #[test]
    fn restored_after_crash_names_command_type_log_tail_and_waiting_todo() {
        let state = SessionState {
            messages: vec![Message::user("watch ci and wire the marker")],
            transcript: vec![Entry::user("watch ci and wire the marker")],
            todos: vec![TodoItem {
                content: "wire the marker".to_string(),
                id: 3,
                status: "pending".to_string(),
                evidence: None,
                waits_on: Some(11),
            }],
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 11,
                kind: "command".to_string(),
                label: "ci build".to_string(),
                command_type: Some("watch".to_string()),
                last_log: Some("make: *** [all] Error 1".to_string()),
            }],
            ..Default::default()
        };

        let restored = state.restored();
        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        let notice = notices[0];
        assert!(
            notice.contains("#11 (command, watch): ci build"),
            "{notice}"
        );
        assert!(
            notice.contains("last log: make: *** [all] Error 1"),
            "{notice}"
        );
        assert!(
            notice.contains("TODO #3 \"wire the marker\" waited on task #11"),
            "{notice}"
        );
        assert!(
            notice.contains("Re-run"),
            "says what the agent can do: {notice}"
        );

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.starts_with("[Notice: "), "{body}");
        assert!(body.contains("waited on task #11"), "{body}");
    }

    #[test]
    fn persisted_background_task_records_command_type_and_log_tail() {
        let command = hrdr_tools::BackgroundTask {
            id: 4,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Verify,
            label: "fmt".to_string(),
            log: "first line\n\n  last line  \n".to_string(),
            ..Default::default()
        };
        let snapped = PersistedBackgroundTask::from_task(&command);
        assert_eq!(snapped.kind, "command");
        assert_eq!(snapped.command_type.as_deref(), Some("verify"));
        assert_eq!(
            snapped.last_log.as_deref(),
            Some("last line"),
            "the last non-empty line, trimmed"
        );

        let long = hrdr_tools::BackgroundTask {
            id: 5,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "noisy".to_string(),
            log: "x".repeat(LAST_LOG_MAX_CHARS + 10),
            ..Default::default()
        };
        let snapped_long = PersistedBackgroundTask::from_task(&long);
        assert_eq!(
            snapped_long.last_log.expect("a line").chars().count(),
            LAST_LOG_MAX_CHARS + 1,
            "capped, with the ellipsis the truncator adds"
        );

        let sub = hrdr_tools::BackgroundTask {
            id: 6,
            kind: hrdr_tools::BackgroundKind::Task,
            label: "review".to_string(),
            ..Default::default()
        };
        let snapped_sub = PersistedBackgroundTask::from_task(&sub);
        assert_eq!(snapped_sub.command_type, None);
        assert_eq!(snapped_sub.last_log, None);

        let detached = hrdr_tools::BackgroundTask {
            id: 7,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "shell: cargo test".to_string(),
            ..Default::default()
        };
        let snapped_tool = PersistedBackgroundTask::from_task(&detached);
        assert_eq!(snapped_tool.kind, "tool");
        assert_eq!(snapped_tool.command_type, None);
    }

    #[test]
    fn restored_with_turn_in_progress_mid_stream_surfaces_restart_notice() {
        let state = SessionState {
            messages: vec![Message::user("explain this")],
            transcript: vec![Entry::user("explain this")],
            turn_in_progress: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress);

        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "one mid-stream restart notice");
        assert!(notices[0].contains("restarted"), "{}", notices[0]);

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.role, crate::MessageRole::User);
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.contains("restarted"), "{body}");
    }

    #[test]
    fn restored_idle_session_adds_no_notices_or_messages() {
        let state = SessionState {
            messages: vec![Message::user("hi"), Message::assistant("hello")],
            transcript: vec![Entry::user("hi"), Entry::assistant("hello")],
            turn_in_progress: false,
            active_background_tasks: Vec::new(),
            ..Default::default()
        };

        let restored = state.restored();
        assert_eq!(restored.messages.len(), 2);
        assert_eq!(restored.transcript.len(), 2);
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_)))
        );
    }

    #[test]
    fn legacy_session_json_without_restart_fields_deserializes_with_defaults() {
        let legacy =
            r#"{"version":2,"created":0,"updated":0,"model":"zen://kimi-k2","name":"old"}"#;
        let back: Session = serde_json::from_str(legacy).unwrap();
        assert!(!back.state.turn_in_progress);
        assert!(!back.state.clean_shutdown);
        assert!(back.state.active_background_tasks.is_empty());

        // Idle state omits both fields on serialization.
        let idle_json = serde_json::to_string(&Session::new(SessionState {
            model: "zen://kimi-k2".parse().unwrap(),
            ..Default::default()
        }))
        .unwrap();
        assert!(!idle_json.contains("turn_in_progress"), "{idle_json}");
        assert!(!idle_json.contains("clean_shutdown"), "{idle_json}");
        assert!(
            !idle_json.contains("active_background_tasks"),
            "{idle_json}"
        );

        // Busy state round-trips both fields.
        let busy_state = SessionState {
            model: "zen://kimi-k2".parse().unwrap(),
            turn_in_progress: true,
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 7,
                kind: "watch".to_string(),
                label: "deploy".to_string(),
                command_type: None,
                last_log: None,
            }],
            ..Default::default()
        };
        let busy_json = serde_json::to_string(&Session::new(busy_state.clone())).unwrap();
        let busy_back: Session = serde_json::from_str(&busy_json).unwrap();
        assert!(busy_back.state.turn_in_progress);
        assert_eq!(
            busy_back.state.active_background_tasks,
            busy_state.active_background_tasks
        );

        // A file written before the marker existed reads as a crash, so its
        // dead background work is still reported.
        let legacy_busy = r#"{"version":2,"created":0,"updated":0,"model":"zen://kimi-k2","messages":[{"role":"user","content":"watch ci"}],"active_background_tasks":[{"id":2,"kind":"command","label":"ci build"}]}"#;
        let legacy_back: Session = serde_json::from_str(legacy_busy).unwrap();
        assert!(!legacy_back.state.clean_shutdown);
        let restored = legacy_back.state.restored();
        assert!(
            restored.transcript.iter().any(|e| matches!(
                &e.kind,
                crate::EntryKind::Notice(text) if text.contains("#2 (command): ci build")
            )),
            "{:?}",
            restored.transcript
        );
    }

    #[test]
    fn restored_with_turn_in_progress_mid_stream_and_dead_tasks_mentions_both() {
        let state = SessionState {
            messages: vec![Message::user("check deploy")],
            transcript: vec![Entry::user("check deploy")],
            turn_in_progress: true,
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 4,
                kind: "watch".to_string(),
                label: "deploy pipeline".to_string(),
                command_type: None,
                last_log: None,
            }],
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress);
        assert!(restored.active_background_tasks.is_empty());

        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "one combined summary notice");
        assert!(
            notices[0].contains("previous turn was interrupted"),
            "{}",
            notices[0]
        );
        assert!(
            notices[0].contains("#4 (watch): deploy pipeline"),
            "{}",
            notices[0]
        );

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.role, crate::MessageRole::User);
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.contains("previous turn was interrupted"), "{body}");
        assert!(body.contains("#4 (watch): deploy pipeline"), "{body}");
    }

    // ── deterministic property / fuzz-style stress tests ──────────────────────

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }

        fn next_byte(&mut self) -> u8 {
            (self.next_u64() >> 56) as u8
        }
    }

    fn mutate_session_json(seed: &str, rng: &mut Rng) -> String {
        const PATCHES: &[&str] = &[
            "null",
            "true",
            "false",
            "0",
            "-1",
            "18446744073709551615",
            "\"\"",
            "\"://\"",
            "\"zen://\"",
            "\"opencode/x\"",
            "\"openrouter://deepseek/deepseek-chat\"",
            "[]",
            "{}",
            "\"🦀\\u0000\"",
            ",",
            ":",
            "\"",
        ];
        let mut chars: Vec<char> = seed.chars().collect();
        let ops = 1 + rng.gen_range(5);
        for _ in 0..ops {
            match rng.gen_range(4) {
                0 if !chars.is_empty() => {
                    let idx = rng.gen_range(chars.len());
                    chars.remove(idx);
                }
                1 => {
                    let pos = rng.gen_range(chars.len() + 1);
                    let p = PATCHES[rng.gen_range(PATCHES.len())];
                    chars.splice(pos..pos, p.chars());
                }
                2 if !chars.is_empty() => {
                    let cut = rng.gen_range(chars.len() + 1);
                    chars.truncate(cut);
                }
                _ if !chars.is_empty() => {
                    let idx = rng.gen_range(chars.len());
                    chars[idx] =
                        ['{', '}', '[', ']', '"', ':', ',', '0', '9', '\n'][rng.gen_range(10)];
                }
                _ => {}
            }
        }
        chars.into_iter().collect()
    }

    #[test]
    fn prop_session_json_and_replay_fuzz() {
        let dir = tempfile::tempdir().unwrap();
        let mut rng = Rng(0x5E55_1040_0000_000D);

        let valid_v2 = Session {
            version: SESSION_VERSION,
            created: 1_700_000_000,
            updated: 1_700_000_100,
            state: SessionState {
                name: "demo".into(),
                named_by_user: true,
                model: "openrouter://deepseek/deepseek-chat".parse().unwrap(),
                cwd: "/tmp/proj".into(),
                messages: vec![Message::user("hi"), Message::assistant("hello")],
                turn_in_progress: true,
                active_background_tasks: vec![PersistedBackgroundTask {
                    id: 1,
                    kind: "task".into(),
                    label: "sub".into(),
                    command_type: None,
                    last_log: None,
                }],
                ..Default::default()
            },
        };
        let v2_json = serde_json::to_string(&valid_v2).unwrap();
        let v1_json = r#"{"version":1,"created":100,"updated":200,"name":"legacy","model":"kimi-k2","provider":"opencode","messages":[{"role":"user","content":"hi"}]}"#;
        let v1_no_provider = r#"{"version":1,"created":100,"model":"kimi-k2","messages":[]}"#;
        let seeds = [v2_json.as_str(), v1_json, v1_no_provider, "{}"];

        // Valid seeds deserialize and restore cleanly.
        let parsed_v2: Session = serde_json::from_str(&v2_json).unwrap();
        assert_eq!(
            parsed_v2.state.model.to_string(),
            "openrouter://deepseek/deepseek-chat"
        );
        let parsed_v1: Session = serde_json::from_str(v1_json).unwrap();
        assert_eq!(parsed_v1.state.model.to_string(), "zen://kimi-k2");
        assert!(!parsed_v1.state.provider_unset);
        let parsed_v1_unset: Session = serde_json::from_str(v1_no_provider).unwrap();
        assert!(parsed_v1_unset.state.provider_unset);

        // 250 mutated Session / SessionState JSON payloads never panic.
        for _ in 0..250 {
            let base = seeds[rng.gen_range(seeds.len())];
            let payload = mutate_session_json(base, &mut rng);
            if let Ok(session) = serde_json::from_str::<Session>(&payload) {
                let _ = session.state.restored();
            }
            if let Ok(state) = serde_json::from_str::<SessionState>(&payload) {
                let _ = state.restored();
            }
        }

        // `Session::load_path` on corrupted `.json`, `.json.zst`, and valid `.json`
        // paired with mutated sibling `.jsonl` and `.rounds` files never panics.
        let json_path = dir.path().join("fuzz-session.json");
        let jsonl_path = dir.path().join("fuzz-session.jsonl");
        let rounds_path = dir.path().join("fuzz-session.rounds");
        let zst_path = dir.path().join("fuzz-session.json.zst");

        for case in 0..40 {
            match case % 3 {
                0 => {
                    let bad_json = mutate_session_json(&v2_json, &mut rng);
                    std::fs::write(&json_path, bad_json.as_bytes()).unwrap();
                    let _ = Session::load_path(&json_path, true);
                }
                1 => {
                    std::fs::write(&json_path, v2_json.as_bytes()).unwrap();
                    let mut raw_jsonl = Vec::new();
                    let len = rng.gen_range(200);
                    for _ in 0..len {
                        raw_jsonl.push(rng.next_byte());
                    }
                    std::fs::write(&jsonl_path, &raw_jsonl).unwrap();
                    let bad_rounds = mutate_session_json(
                        r#"{"base":2,"anchor":"abc"}
{"messages":[{"role":"user","content":"extra"}]}"#,
                        &mut rng,
                    );
                    std::fs::write(&rounds_path, bad_rounds.as_bytes()).unwrap();
                    let loaded = Session::load_path(&json_path, true)
                        .expect("valid session json with corrupt sidecars must still load");
                    let _ = loaded.state.restored();
                }
                _ => {
                    let len = rng.gen_range(200);
                    let raw: Vec<u8> = (0..len).map(|_| rng.next_byte()).collect();
                    std::fs::write(&zst_path, &raw).unwrap();
                    let _ = Session::load_path(&zst_path, true);
                }
            }
        }
    }
}
