//! The agent registry: every agent in the session — the one the user talks to
//! and every agent it delegated to — as entries of one kind, in one list.
//!
//! A frontend *addresses* an agent through here: steer it mid-turn, watch its
//! output, drive another turn on it. Which agent it is changes nothing about how
//! that works, which is the point of the registry existing. The session's own
//! agent is the entry at [`MAIN_KEY`]; a delegated one takes the next key. The
//! only asymmetries are its retention (below) and what a delegated agent's
//! *configuration* gives it — never a second code path.
//!
//! A delegated agent used to be unreachable: `SubagentTool` built it inside its
//! spawned task, handed `run` a throwaway steering queue, and dropped the whole
//! `Agent` when the task ended. Its output survived only as a flat log string.
//! The registry retains the `Agent` itself, along with the very steering queue
//! its `run` is draining, so every agent is as addressable as the first one.
//!
//! **Retention.** A delegated agent is kept while it is running, while its
//! result is still owed to its caller, or while a frontend has [`pinned`] it
//! (because the user is looking at it). Once it is finished, delivered, and
//! unpinned, it is pruned — see [`AgentRegistry::prune`]. The prune runs inside
//! the agent, so a frontend that never pins (the headless CLI, a test) cannot
//! leak agents by simply not participating. Two entries are never pruned: the
//! session's own agent ([`AgentEntry::owns_session`]) and a run restored from a
//! saved session ([`AgentEntry::restored`]), which is history rather than work
//! and would not be re-registered by anything until the next adopt.
//!
//! [`pinned`]: AgentEntry::pinned

mod entry;
mod events;
mod peers;
mod queue;
mod record;
mod retention;
mod runs;
mod spend;
mod state;
mod tap;
mod turns;

use std::sync::{
    Arc,
    Mutex,
};

pub use entry::{
    AgentEntry,
    RestoredRun,
};
pub use events::{
    EventLog,
    event_log,
};
pub(crate) use events::{
    last_output_line,
    one_plain_line,
};
pub use peers::{
    CrossSessionPeerContext,
    RemotePeerContext,
    SiblingPeer,
};
pub(crate) use queue::pending_display;
pub use queue::{
    PendingMessage,
    PromptDelivery,
};
pub(crate) use record::{
    flush_transcript_events,
    record_event_on_entry,
};
pub use retention::{
    ReleaseOutcome,
    Retention,
    TurnEnd,
};
pub use state::AgentState;
pub use tap::EventTap;
pub(crate) use tap::notify;
pub(crate) use turns::panic_message;
pub use turns::{
    RunGuard,
    SubmitReservation,
    TurnOutcome,
};

use crate::{
    AgentHandle,
    Mailbox,
};

/// The session's own agent, in the same registry as every delegated one.
///
/// It is not a different *kind* of thing — it is the agent that happens to have
/// been there first. Registering it here is what lets a frontend build its view
/// the same way for all of them: replay the agent's record. Keys from
/// [`AgentRegistry::next_id`] start at 1, so this never collides.
pub const MAIN_KEY: u64 = 0;

/// One agent's background-task registry paired with its owning display label
/// (`None` for the session's main agent, `Some(owner)` for a delegated
/// sub-agent).
pub type BackgroundTaskSource = (Option<String>, Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>);

/// A sub-agent's own background-task list, and the gate that closes it.
pub(crate) type DelegatedBackground = (
    Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    hrdr_tools::BackgroundGate,
);

type WeakDelegatedBackground = (
    std::sync::Weak<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    hrdr_tools::BackgroundGate,
);

/// Every agent in the session, shared between the agents and their frontend.
#[derive(Clone)]
pub struct AgentRegistry {
    entries: Arc<Mutex<Vec<AgentEntry>>>,
    /// Which turn currently owns each agent: a number that rises with every
    /// [`Self::begin_turn`] and is given out once in the process.
    ///
    /// A cancelled turn's [`RunGuard`] does not run at `abort()` — it runs
    /// whenever the runtime next polls the aborted task, which can be *after*
    /// its replacement has already started. Without this, the dying turn's
    /// guard marks the agent idle while the live one is mid-flight: the loader
    /// stops, the status bar lies, and a steer sent to it is refused as if the
    /// agent had finished. The guard carries the generation it was born with and
    /// stands down when it no longer matches.
    turns: Arc<Mutex<std::collections::HashMap<u64, u64>>>,
    /// The all-agent record tap: called for every stamped event recorded on any
    /// agent, outside the entries lock ([`Self::set_event_tap`]).
    event_tap: Arc<Mutex<Option<EventTap>>>,
    /// Set when no frontend replays the entries' event logs
    /// ([`Self::discard_event_logs`]).
    event_logs_unread: Arc<std::sync::atomic::AtomicBool>,
    /// The durable pointer of every sub-agent run this process spawned
    /// ([`crate::PersistedSubagentRun`]) — what a frontend folds into the
    /// session it saves so a resumed one can find the transcripts again.
    ///
    /// Beside the entries rather than on one: an entry is pruned once its answer
    /// is delivered, and the pointer must outlive that — the panes it restores
    /// are exactly the runs that are already finished.
    ///
    /// Replaced wholesale when a session is adopted ([`Self::set_subagent_runs`]):
    /// the runs of the session just left are not the adopted one's.
    runs: Arc<Mutex<Vec<crate::PersistedSubagentRun>>>,
    /// How long a finished delegated run can be resumed from disk: the
    /// configured sub-agent retention window (`retention_subagent_purge_after`,
    /// resolved by [`AgentConfig::subagent_retention_window`]) unless a test or
    /// a frontend overrides it. [`std::time::Duration::MAX`] is the config's
    /// never-purge sentinel. The same window decides when the row of a run that
    /// takes no more prompts may be pruned.
    retention_window: Arc<Mutex<std::time::Duration>>,
    /// How long a finished background `shell` command keeps its registry row so
    /// `/background` can still show its output
    /// (`retention_command_purge_after`, resolved by
    /// [`AgentConfig::command_retention_window`]) unless a test or a frontend
    /// overrides it. [`std::time::Duration::MAX`] is the config's never-purge
    /// sentinel: the row stays until the process ends.
    command_retention_window: Arc<Mutex<std::time::Duration>>,
    /// Optional live cross-session messaging handles (local IPC watch + remote
    /// peer discovery / outbox), attached for the main agent's role-aware
    /// messaging tools. Sub-agents have no cross-session route.
    cross_session_messaging: Arc<Mutex<Option<CrossSessionPeerContext>>>,
    /// The session host's single question queue, inherited by every agent that
    /// attaches to this registry so delegated agents reach the same broker.
    ask_queue: Arc<Mutex<Option<hrdr_tools::AskQueue>>>,
    /// The interactive frontend's rebirth hook for the main agent's `rebirth`
    /// tool, set by the frontend once it can perform the restart.
    rebirth_hook: Arc<Mutex<Option<hrdr_tools::RebirthHook>>>,
    /// Wakes a frontend waiting on the main agent's mailbox when same-session
    /// ingress (a sub-agent's verified message) is queued there.
    main_wake: Arc<tokio::sync::Notify>,
    /// The session's id counter: every agent key, sub-agent `task#N`,
    /// sub-agent transcript number and background entry id in this session is
    /// minted here, so a sub-agent's `task#N`, its pane key and its `NNN-`
    /// transcript file are one number. Seeded on resume above every id the
    /// session file carries ([`crate::SessionState::highest_persisted_id`]).
    ids: hrdr_tools::SessionIds,
    /// The `(transcript_dir, transcript_stem)` of every run this process
    /// spawned ([`Self::record_subagent_run`]). Unlike `runs`, never replaced
    /// by an adopt: it is what tells a record this process may stamp
    /// ([`Self::finish_subagent_run`]) from one adopted from an earlier process.
    spawned_runs: Arc<Mutex<std::collections::HashSet<(crate::SessionRelativePath, String)>>>,
    /// The ones of `spawned_runs` recorded since [`Self::set_subagent_runs`]
    /// last replaced the list.
    recorded_runs: Arc<Mutex<std::collections::HashSet<(crate::SessionRelativePath, String)>>>,
    /// The session's spend: the estimated USD of every model call made by any
    /// agent in it, and whether any call was left out of that total as
    /// unpriced. The session's agent takes both from here at construction
    /// ([`Self::session_spend`]) and hands them to every sub-agent it
    /// delegates to, so each call is added exactly once, by the agent that
    /// made it.
    ///
    /// Held here so [`Self::record`] folds the live total onto the main entry
    /// whenever *any* agent reports a call, rather than only when the main
    /// agent's own `Usage` event copies it there.
    cost_total: Arc<Mutex<f64>>,
    cost_partial: Arc<std::sync::atomic::AtomicBool>,
    /// The background-task list of every sub-agent that attached here. Beside
    /// the entries for the same reason as `runs`: a command a sub-agent started
    /// outlives its entry, and aborting the session's work must still reach it.
    /// Weak, so a list goes once nothing can add to it or runs from it.
    delegated_background: Arc<Mutex<Vec<WeakDelegatedBackground>>>,
    /// The gate of the session agent's own list: a clear moves it on, a
    /// retirement closes it.
    background_gate: hrdr_tools::BackgroundGate,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            turns: Default::default(),
            event_tap: Default::default(),
            event_logs_unread: Default::default(),
            runs: Default::default(),
            retention_window: Arc::new(Mutex::new(std::time::Duration::from_secs(
                crate::DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER,
            ))),
            command_retention_window: Arc::new(Mutex::new(std::time::Duration::from_secs(
                crate::DEFAULT_RETENTION_COMMAND_PURGE_AFTER,
            ))),
            cross_session_messaging: Arc::new(Mutex::new(None)),
            ask_queue: Arc::new(Mutex::new(None)),
            rebirth_hook: Arc::new(Mutex::new(None)),
            main_wake: Arc::new(tokio::sync::Notify::new()),
            ids: hrdr_tools::SessionIds::new(),
            spawned_runs: Default::default(),
            recorded_runs: Default::default(),
            cost_total: Default::default(),
            cost_partial: Default::default(),
            delegated_background: Default::default(),
            background_gate: Default::default(),
        }
    }
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint the next id from the session's counter — an agent key, a `task#N`,
    /// a background entry id: one space for all of them.
    pub fn next_id(&self) -> u64 {
        self.ids.next()
    }

    /// The session's id counter, shared: a clone mints from the same space.
    pub fn ids(&self) -> hrdr_tools::SessionIds {
        self.ids.clone()
    }

    pub(crate) fn background_gate(&self) -> hrdr_tools::BackgroundGate {
        self.background_gate.current()
    }

    /// Let go of the session agent's handle, which this registry keeps and the
    /// agent in turn holds, so a replaced agent can be dropped.
    pub(crate) fn release_session_agent(&self) {
        let released = self.with(|v| {
            v.iter_mut()
                .find(|e| e.key == MAIN_KEY)
                .map(|e| std::mem::replace(&mut e.agent, AgentState::Unloaded))
        });
        // Outside the registry's lock: dropping it can drop the agent.
        drop(released);
    }

    /// Keep a sub-agent's background-task list within reach of a stop.
    pub(crate) fn hold_delegated_background(&self, (tasks, gate): DelegatedBackground) {
        let mut held = self
            .delegated_background
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        held.retain(|(tasks, _)| tasks.strong_count() > 0);
        held.push((Arc::downgrade(&tasks), gate));
    }

    /// The lists [`Self::hold_delegated_background`] kept that still exist.
    pub(crate) fn delegated_background(&self) -> Vec<DelegatedBackground> {
        self.delegated_background
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(|(tasks, gate)| Some((tasks.upgrade()?, gate.clone())))
            .collect()
    }

    /// Run `f` over the entries under the lock. A poisoned lock is recovered
    /// rather than propagated: losing the pane list must never fail a turn.
    pub fn with<R>(&self, f: impl FnOnce(&mut Vec<AgentEntry>) -> R) -> R {
        let mut v = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut v)
    }

    /// Snapshot every live agent's background-task registry paired with its
    /// display owner label (`None` for the session's main agent, `Some(owner)`
    /// for a delegated sub-agent).
    ///
    /// Releases the registry lock before returning so callers can inspect each
    /// agent's `background_tasks` one by one without ever nesting
    /// `AgentRegistry` -> `background_tasks` (which would invert the crate's
    /// `background_tasks` -> `AgentRegistry` lock order).
    pub fn background_task_sources(&self) -> Vec<BackgroundTaskSource> {
        self.with(|entries| {
            entries
                .iter()
                .filter(|e| !e.is_view_only())
                .map(|e| {
                    let owner = if e.owns_session() {
                        None
                    } else if let Some(bg_id) = e.bg_id {
                        let label = e.label.trim();
                        if label.is_empty() {
                            Some(format!("task#{bg_id}"))
                        } else {
                            Some(format!("task#{bg_id} ({label})"))
                        }
                    } else {
                        let label = e.label.trim();
                        if label.is_empty() {
                            Some(format!("agent#{}", e.key))
                        } else {
                            Some(label.to_string())
                        }
                    };
                    (owner, Arc::clone(&e.background_tasks))
                })
                .collect()
        })
    }

    /// Keep no event in any agent's log from its next one on: for a host with
    /// no panes, where nothing replays them and nothing else would ever compact
    /// them. The transcript and the event tap still get every event.
    pub(crate) fn discard_event_logs(&self) {
        self.event_logs_unread
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Register an agent.
    pub fn register(&self, entry: AgentEntry) {
        self.with(|v| v.push(entry));
    }

    /// The stable transcript identity of the agent at `key`, when it is
    /// registered and has one.
    pub fn agent_ref(&self, key: u64) -> Option<crate::AgentRef> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .and_then(AgentEntry::agent_ref)
        })
    }

    /// The registry key of the live agent `agent` names — the reverse of
    /// [`Self::agent_ref`], for a [`crate::QueuedCommand`] that names the agent
    /// it is for by its durable identity. `None` once that agent is
    /// unregistered.
    pub fn key_for_agent_ref(&self, agent: &crate::AgentRef) -> Option<u64> {
        self.with(|v| {
            v.iter()
                .find(|e| e.agent_ref().as_ref() == Some(agent))
                .map(|e| e.key)
        })
    }

    /// Install or clear the question queue every agent attaching to this
    /// registry inherits ([`crate::Agent::attach_live`]).
    pub fn set_ask_queue(&self, queue: Option<hrdr_tools::AskQueue>) {
        *self.ask_queue.lock().unwrap_or_else(|p| p.into_inner()) = queue;
    }

    /// The question queue a newly attached agent inherits, if one is installed.
    pub fn ask_queue(&self) -> Option<hrdr_tools::AskQueue> {
        self.ask_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Store the interactive frontend's rebirth hook on the registry.
    ///
    /// This is the frontend's stored handle for the `rebirth` tool; it is not
    /// attached to any agent from here. The frontend that owns the handle
    /// copies it onto the main agent with `Agent::set_rebirth_hook`, which is
    /// the attachment the tool reads; a delegated sub-agent never gets it.
    pub fn set_rebirth_hook(&self, hook: Option<hrdr_tools::RebirthHook>) {
        *self.rebirth_hook.lock().unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// The interactive frontend's rebirth hook, if one is installed.
    pub fn rebirth_hook(&self) -> Option<hrdr_tools::RebirthHook> {
        self.rebirth_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Register the session's own agent, so it is an entry in the registry like
    /// every delegated one — same record, same counters, same chrome.
    ///
    /// This is what makes a frontend able to stop special-casing it: it builds
    /// this agent's view by replaying its record, exactly as it builds any
    /// other's. Idempotent.
    pub fn register_session(
        &self,
        agent: AgentHandle,
        mailbox: Arc<Mailbox>,
        model: String,
        provider: Option<String>,
        base_url: String,
        usage: crate::AgentUsage,
    ) {
        // The sandbox policy is fixed for the agent's lifetime, so capture the
        // mode once here; a busy lock (impossible at registration time) falls
        // back to the unconfined default rather than failing the call.
        let sandbox = agent
            .try_lock()
            .map(|a| a.sandbox_policy().mode)
            .unwrap_or(hrdr_tools::SandboxMode::None);
        let stamp = agent.stamp_source();
        self.with(|v| {
            if v.iter().any(|e| e.key == MAIN_KEY) {
                return;
            }
            v.push(AgentEntry {
                key: MAIN_KEY,
                bg_id: None,
                tool_id: None,
                label: "main".to_string(),
                profile: None,
                model,
                provider,
                base_url,
                // Republished by the agent itself the moment it attaches
                // (`Agent::attach_live`) — it is the source of these, not us.
                effort: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox,
                todos: Default::default(),
                goal: Default::default(),
                background_tasks: Default::default(),
                usage,
                events: event_log(),
                stamp,
                reasoning_open: false,
                pending_notices: Vec::new(),
                turn: crate::TurnStats::default(),
                // Nobody delegated to it and nothing waits on its answer — the
                // reason `done`/`delivered` below are meaningless for it.
                agent: AgentState::Loaded(agent),
                mailbox,
                running: false,
                compacting: false,
                // The session's agent is never finished, never owed, never pruned
                // (`AgentEntry::owns_session`).
                done: false,
                delivered: false,
                pinned: true,
                // Attached later via `attach_transcript`, once the session id is
                // assigned and its jsonl path is known — the same durable
                // event-fold transcript every delegated agent gets. `None` until
                // then (a brand-new session before its first save has no id yet).
                transcript: None,
                // The session's own transcript is not a delegated run's: nothing
                // restores it from a run pointer, so it has no durable run dir +
                // stem to be matched against one.
                transcript_dir: None,
                transcript_stem: None,
                // It is the live conversation.
                restored: None,
                retention: Default::default(),
                peer_access: false,
                residency: None,
            });
        });
    }

    /// Register a minimal [`MAIN_KEY`] entry for a headless run.
    ///
    /// A headless run drives its own `Agent` directly (there is no frontend
    /// pane and no `Agent` handle stored here), but it still needs the session's
    /// main entry so same-session sub-agent messages can relay onto its mailbox,
    /// record the `PeerRelayed`/`PeerDelivered` entries, and wake its wait loop via
    /// [`Self::main_wake`]. Idempotent.
    pub fn register_headless_main(
        &self,
        mailbox: Arc<Mailbox>,
        model: String,
        provider: Option<String>,
        base_url: String,
        sandbox: hrdr_tools::SandboxMode,
        stamp: Arc<crate::StampSource>,
    ) {
        self.with(|v| {
            if v.iter().any(|e| e.key == MAIN_KEY) {
                return;
            }
            v.push(AgentEntry {
                key: MAIN_KEY,
                bg_id: None,
                tool_id: None,
                label: "main".to_string(),
                profile: None,
                model,
                provider,
                base_url,
                effort: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox,
                todos: Default::default(),
                goal: Default::default(),
                background_tasks: Default::default(),
                usage: crate::AgentUsage::default(),
                events: event_log(),
                stamp,
                reasoning_open: false,
                pending_notices: Vec::new(),
                turn: crate::TurnStats::default(),
                agent: AgentState::Unloaded,
                mailbox,
                running: false,
                compacting: false,
                done: false,
                delivered: false,
                pinned: true,
                transcript: None,
                transcript_dir: None,
                transcript_stem: None,
                restored: None,
                retention: Default::default(),
                peer_access: false,
                residency: None,
            });
        });
    }

    /// Apply `f` to the entry with `key`, if it is still present.
    pub fn update(&self, key: u64, f: impl FnOnce(&mut AgentEntry)) {
        self.with(|v| {
            if let Some(e) = v.iter_mut().find(|e| e.key == key) {
                f(e);
            }
        });
    }

    /// The mailbox and agent handle for `key`, if it is still live. Loads an
    /// unloaded agent, which blocks ([`Self::load`]).
    ///
    /// `None` when the key names no entry **and** when it names a restored
    /// (view-only) row: such a row has no `Agent` of its own, and handing out
    /// anything else — the session's agent, a freshly built one — would run a turn
    /// on the wrong agent, or on one with a tool scope the restored run never had.
    pub fn handle(&self, key: u64) -> Option<(AgentHandle, Arc<Mailbox>)> {
        let mailbox = self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map(|e| Arc::clone(&e.mailbox))
        })?;
        Some((self.load(key).ok()?, mailbox))
    }

    /// The frontend key of background sub-agent `bg_id`, if it still has a live
    /// entry in the registry.
    pub fn key_for_bg(&self, bg_id: u64) -> Option<u64> {
        self.with(|v| v.iter().find(|e| e.bg_id == Some(bg_id)).map(|e| e.key))
    }

    /// Every background sub-agent currently in the registry, as
    /// `(key, bg_id, label)` in registration order.
    pub fn background_subagents(&self) -> Vec<(u64, u64, String)> {
        self.with(|v| {
            v.iter()
                .filter_map(|e| Some((e.key, e.bg_id?, e.label.clone())))
                .collect()
        })
    }

    /// How many entries are currently retained (tests, `/doctor`).
    pub fn len(&self) -> usize {
        self.with(|v| v.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Age out finished/cancelled TODO items in place. Stamps each completed or
/// cancelled item with the `turn` it was first seen finished (in `stamps`,
/// keyed by content), then drops any terminal item that has been finished for
/// `ttl` turns. Stamps for items no longer present as terminal are forgotten,
/// so a re-finished item ages from scratch. Pending / in-progress items are kept.
///
/// This lives beside the agent, not in a frontend, because the TODO list is the
/// agent's own state: the model reads it every turn. Ageing it only in the TUI
/// meant a headless run — and every delegated sub-agent — accumulated terminal
/// items forever, growing the context they read from.
pub fn age_completed_todos(
    todos: &mut Vec<hrdr_tools::TodoItem>,
    stamps: &mut std::collections::HashMap<String, u64>,
    turn: u64,
    ttl: u64,
) {
    for t in todos.iter() {
        if t.status == "completed" || t.status == "cancelled" {
            stamps.entry(t.content.clone()).or_insert(turn);
        }
    }
    todos.retain(|t| {
        (t.status != "completed" && t.status != "cancelled")
            || stamps
                .get(&t.content)
                .is_none_or(|&done| turn.saturating_sub(done) < ttl)
    });
    stamps.retain(|content, _| {
        todos
            .iter()
            .any(|t| (t.status == "completed" || t.status == "cancelled") && &t.content == content)
    });
}

#[cfg(test)]
mod reserve_tests;
#[cfg(test)]
mod stamp_tests;
#[cfg(test)]
mod tap_tests;
#[cfg(test)]
pub(crate) mod tests;
