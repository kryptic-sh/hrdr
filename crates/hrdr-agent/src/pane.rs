//! Agent panes: the frontend-agnostic layer where every agent is the *same kind
//! of thing*.
//!
//! A pane is one addressable conversation — a transcript, a status, and the
//! handles needed to steer the agent or drive a further turn on it. There is one
//! per agent in [`crate::AgentRegistry`], keyed the same way ([`PaneId`] *is* the
//! registry key), and the session's own agent is simply the one at
//! [`PaneId::MAIN`]. A frontend switches which pane is *active*, renders that
//! pane's transcript, and sends input to it — with nothing to know about which
//! agent it happens to be.
//!
//! The transcript itself is built by [`apply_event`], the shared event→entry
//! reducer, from the agent's own event record. Every agent's stream goes through
//! it, so every view is assembled by exactly the same rules: assistant text
//! coalesces, reasoning coalesces, tool calls open and close.

use crate::{
    AgentEntry,
    AgentEvent,
    AgentRegistry,
    Entry,
    PendingMessage,
    SessionState,
    StampedEvent,
    TranscriptMutation,
    apply_event,
};

/// Default number of transcript entries a pane keeps before the oldest are
/// evicted from the front. The UI's `scrollback` setting defaults to this and
/// overrides it through [`PaneSet::set_scrollback`].
pub const DEFAULT_SCROLLBACK: usize = 500;

/// Release a drained transcript's excess capacity once it is well past the
/// entries it keeps, so evicting a big transcript does not keep holding its
/// storage. The slack keeps a pane at the cap from reallocating on every
/// append.
fn shrink_transcript_storage(transcript: &mut Vec<Entry>, kept: usize) {
    if transcript.capacity() > kept.saturating_mul(4).max(64) {
        transcript.shrink_to(kept);
    }
}

/// The range of `transcript` entries to evict from the front so that at most
/// `scrollback` entries remain. The leading intro block (`Header`/`Notice`) is
/// always kept so a session's banner and welcome notices survive, and the
/// newest entries after it fill the cap: the kept window is the intro plus the
/// newest `scrollback − intro` non-intro entries. An intro longer than
/// `scrollback` is kept whole and every non-intro entry is evicted.
///
/// `None` when the transcript is already within the cap. Every transcript cap
/// goes through this rule: a sub-agent pane applies it itself
/// ([`Pane::set_scrollback`]), and the main pane's frontend applies it together
/// with the view state keyed to the evicted entries (`App::prune_scrollback`).
pub fn scrollback_eviction(
    transcript: &[Entry],
    scrollback: usize,
) -> Option<std::ops::Range<usize>> {
    let len = transcript.len();
    if len <= scrollback {
        return None;
    }
    let head = transcript
        .iter()
        .take_while(|e| {
            matches!(
                e.kind,
                crate::EntryKind::Header | crate::EntryKind::Notice(_)
            )
        })
        .count();
    let remove = (len - scrollback).min(len.saturating_sub(head));
    if remove == 0 {
        return None;
    }
    let keep_start = head.saturating_add(remove).min(len);
    Some(head..keep_start)
}

/// Which conversation a pane is: the [`crate::AgentEntry::key`] of the agent it
/// shows. The session's own agent is [`PaneId::MAIN`] and is a key like any
/// other — a pane identifies an *agent*, and there is only one kind of those.
///
/// This used to be `Main` plus `Sub(key)`, which gave the session's agent a
/// second identity with no key in it, so every frontend carried a conversion
/// (`PaneId::MAIN => MAIN_KEY`) and every lookup carried a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId(pub u64);

impl PaneId {
    /// The session's own agent's pane. Always present in a [`PaneSet`].
    pub const MAIN: PaneId = PaneId(crate::MAIN_KEY);

    /// Whether this is the session's own agent — the conversation itself, as
    /// opposed to a task within it.
    pub fn is_main(self) -> bool {
        self == Self::MAIN
    }

    /// The registry key of the agent this pane shows.
    pub fn key(self) -> u64 {
        self.0
    }
}

/// What a pane is doing — drives the panel's marker and whether input joins an
/// in-flight turn or starts a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneStatus {
    /// A turn is in flight. Input is queued and delivered at its next round
    /// boundary.
    Running,
    /// Idle and ready. Input starts a new turn.
    Idle,
    /// A sub-agent whose delegated task has finished. Still addressable — input
    /// starts a further turn on it — until it is released.
    Done,
}

/// One addressable conversation.
pub struct Pane {
    pub id: PaneId,
    pub status: PaneStatus,
    /// The agent profile this row is labelled with — what the agent list shows
    /// as the row's type. **A display field, not the session record**: for the
    /// main agent it is the `--agent` profile the launch runs as (`None` for the
    /// built-in main agent), which is also what a resume shows even when the
    /// resumed session recorded another profile, and for a sub-agent it is the
    /// profile its `task` call named.
    ///
    /// Kept off [`SessionState::profile`], which is the session's durable record
    /// of what it ran as: a resume that runs the plain main agent must not
    /// relabel that record, nor have the row read it.
    pub profile: Option<String>,
    /// **This agent's own state**: its name, the model/provider/endpoint it runs
    /// on, its chat history, its transcript, its token and cost counters.
    ///
    /// The same type the session file stores, held by every pane — because a
    /// sub-agent has all of those things too. It is what makes the status bar able
    /// to describe *the agent you are looking at* rather than always describing the
    /// main one, and what a sub-agent's own state file will serialize.
    state: SessionState,
    /// Max transcript entries this pane keeps before the oldest are evicted
    /// from the front — the UI's `scrollback` setting. The main pane is capped
    /// by its frontend instead, which owns the intro block, the expansion state
    /// keyed to evicted entries and the render cache ([`scrollback_eviction`]).
    scrollback: usize,
    /// A sub-agent pane's own scrollback cap evicted entries from the
    /// transcript's front since [`Self::take_eviction`] last ran, so index-keyed
    /// view state on a frontend is stale. Only [`Self::evict_scrollback`] sets
    /// it: the main pane's cap is pruned by its frontend, which clears that view
    /// state in the same step (`App::prune_scrollback`).
    transcript_evicted: bool,
    /// How many of this agent's recorded events have been folded into the
    /// transcript above. [`PaneSet::sync`] replays the rest.
    ///
    /// A sub-agent records everything it emits ([`crate::AgentEntry::events`]),
    /// so a pane opened ten minutes into a run still shows the whole run — the
    /// transcript is rebuilt from the agent's own record rather than assembled from
    /// whatever the frontend happened to be listening for at the time.
    consumed: usize,
    /// Monotonic generation of visible transcript changes.
    transcript_revision: u64,
    /// Earliest entry invalidated since the observer acknowledged this revision.
    dirty_from: Option<usize>,
    /// The clock on this agent's current turn — what its loader shows: whether it
    /// is inferring, how long it has worked, its throughput, its time-to-first-token.
    ///
    /// Per agent, because a turn is per agent. The loader used to be the main
    /// agent's no matter who was on screen: watching a sub-agent work showed the
    /// *main* agent's spinner and throughput, and a sub-agent grinding away under an
    /// idle main agent showed no loader at all.
    pub turn: crate::TurnStats,
    /// This agent is summarizing its own context. Per agent, because compaction is:
    /// a sub-agent on a small local model compacts itself, and its pane should say
    /// so rather than looking hung.
    pub compacting: bool,
    /// What is queued for this agent that has not reached it yet — the agent's
    /// own queue, shown as pending blocks under its transcript with each
    /// message's provenance.
    pub pending: Vec<PendingMessage>,
    /// Reasoning effort this agent is running at.
    pub effort: Option<String>,
    /// This agent's requests are sent on a ChatGPT plan sign-in.
    pub chatgpt_plan: bool,
    /// The retry this agent is waiting out, or `None` — what a frontend with a
    /// ticking row counts down. Derived from the agent's own event record like
    /// everything else here: a `Retry` event sets it, and the next event from
    /// this agent clears it — the attempt that landed (its first delta or
    /// report) or the failure that spent the budget.
    pub retry: Option<crate::RetryWait>,
    /// Whether this agent auto-compacts, and the buffer it keeps below its window —
    /// which is where its context gauge turns red. Per agent: a sub-agent on a
    /// 64k local model has a different threshold from a main agent on 200k.
    pub auto_compact: bool,
    pub compaction_reserved: u32,
    /// The token count this agent would actually compact at — the threshold its
    /// context gauge turns red at. `None` when the agent cannot decide yet.
    pub auto_compact_at: Option<u32>,
    /// The sandbox confinement this agent's tools enforce — the badge the status
    /// bar shows next to the context gauge. Per agent: a jailed delegation has
    /// its own.
    pub sandbox: hrdr_tools::SandboxMode,
    /// This agent's live TODO list — the one its own todo tools write.
    pub todos: std::sync::Arc<std::sync::Mutex<Vec<hrdr_tools::TodoItem>>>,
    /// This agent's live goal — the one its own goal tools write.
    pub goal: std::sync::Arc<std::sync::Mutex<Option<hrdr_tools::Goal>>>,
    /// The `task` call that spawned this agent, when there was one — what
    /// [`apply_replayed`] matches a finished `task` block against. Set at
    /// registration, never changes (see [`crate::AgentEntry::tool_id`]).
    tool_id: Option<String>,
    /// What that `task` block should read once it finishes: *what was delegated
    /// to*. Set at registration, never changes.
    delegation: Option<String>,
    /// Where the reader is in this conversation, and what they had half-typed to
    /// it.
    ///
    /// These belong to the *conversation*, not to the terminal: glancing at the
    /// main agent and coming back should leave you where you were, with your
    /// half-written message still in the box. Kept per pane so switching agents is
    /// a change of view, not a loss of place.
    pub view: PaneView,
}

/// Per-conversation view state: the reader's position and their unsent message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaneView {
    /// Scroll offset from the newest entry (0 = following the live output).
    pub scroll: usize,
    /// An unsent message typed into this conversation.
    pub draft: String,
}

impl Pane {
    /// Fold one of this pane's agent events into its transcript *and* its
    /// counters — the two things an event says about the agent it came from.
    pub fn apply(&mut self, ev: &StampedEvent) {
        let mutation = apply_event(&mut self.state.transcript, ev);
        let mutation = match self.evict_scrollback() {
            true => TranscriptMutation::changed(0),
            false => mutation,
        };
        self.record_mutation(mutation);
        self.state.usage.record_event(ev.event());
    }

    fn record_mutation(&mut self, mutation: TranscriptMutation) {
        let Some(index) = mutation.earliest_dirty else {
            return;
        };
        self.transcript_revision = self
            .transcript_revision
            .checked_add(1)
            .expect("transcript revision exhausted");
        self.dirty_from = Some(self.dirty_from.map_or(index, |old| old.min(index)));
    }

    /// Current visible-transcript revision.
    pub fn transcript_revision(&self) -> u64 {
        self.transcript_revision
    }

    /// Fold the retry state one of this pane's events carries in at `at`: a
    /// `Retry` event starts a wait of its own, and every other event ends the
    /// one in flight — the attempt that landed, or the failure that spent the
    /// budget. A wait only exists inside a running turn, so an agent that is no
    /// longer running has none however its record ends.
    fn note_retry(&mut self, ev: &AgentEvent, at: std::time::Instant) {
        self.retry = match ev {
            AgentEvent::Retry(notice) if self.status == PaneStatus::Running => {
                Some(crate::RetryWait {
                    notice: notice.clone(),
                    started: at,
                })
            }
            _ => None,
        };
    }

    /// Earliest invalidated entry since `observed_revision`, with the current
    /// revision. A cache acknowledges the returned revision after consuming it.
    pub fn transcript_dirty_since(&self, observed_revision: u64) -> Option<(u64, usize)> {
        (observed_revision != self.transcript_revision)
            .then_some((self.transcript_revision, self.dirty_from.unwrap_or(0)))
    }

    /// Acknowledge all invalidation through `revision`. Stale acknowledgements do
    /// nothing, so a renderer cannot erase mutations it has not observed.
    pub fn acknowledge_transcript_revision(&mut self, revision: u64) {
        if revision == self.transcript_revision {
            self.dirty_from = None;
        }
    }

    /// Append one entry, invalidating only the new tail entry. Past the pane's
    /// scrollback cap the oldest entry is evicted and every index shifts, so
    /// the whole transcript is invalidated instead.
    pub fn append_transcript(&mut self, entry: Entry) {
        let index = self.state.transcript.len();
        self.state.transcript.push(entry);
        let mutation = match self.evict_scrollback() {
            true => TranscriptMutation::changed(0),
            false => TranscriptMutation::changed(index),
        };
        self.record_mutation(mutation);
    }

    /// Clear the transcript. Reordering/removing entries is full invalidation.
    pub fn clear_transcript(&mut self) {
        if !self.state.transcript.is_empty() {
            self.state.transcript.clear();
            self.record_mutation(TranscriptMutation::changed(0));
        }
    }

    /// Remove a range of entries. Index shifts make this a full invalidation.
    ///
    /// Deliberately does not set `transcript_evicted`: this is the main pane's
    /// prune path (`App::prune_scrollback`), which clears its index-keyed view
    /// state in the same step. A deferred flag would outlive that prune and
    /// could drop a pin set against the post-prune indices before the next sync.
    pub fn prune_transcript(&mut self, range: std::ops::Range<usize>) {
        let end = range.end.min(self.state.transcript.len());
        if range.start < end {
            self.state.transcript.drain(range.start..end);
            let kept = self.state.transcript.len();
            shrink_transcript_storage(&mut self.state.transcript, kept);
            self.record_mutation(TranscriptMutation::changed(0));
        }
    }

    /// Replace the transcript wholesale. Restores and reorderings are full invalidations.
    pub fn replace_transcript(&mut self, entries: Vec<Entry>) {
        self.state.transcript = entries;
        self.evict_scrollback();
        self.record_mutation(TranscriptMutation::changed(0));
    }

    /// Prepend older entries ahead of the current transcript (for background
    /// backfill after a tail-first session resume). Index shifts make this a
    /// full invalidation.
    pub fn prepend_transcript(&mut self, mut older: Vec<Entry>) {
        if older.is_empty() {
            return;
        }
        // Reserve exactly what the joined transcript needs: an amortized
        // `append` would double a large backfilled Vec's capacity and hold it.
        older.reserve_exact(self.state.transcript.len());
        older.append(&mut self.state.transcript);
        self.state.transcript = older;
        self.evict_scrollback();
        self.record_mutation(TranscriptMutation::changed(0));
    }

    /// Cap this pane's transcript at `scrollback` entries, evicting any excess
    /// from the front now.
    pub fn set_scrollback(&mut self, scrollback: usize) {
        self.scrollback = scrollback;
        if self.evict_scrollback() {
            self.record_mutation(TranscriptMutation::changed(0));
        }
    }

    /// The scrollback cap this pane keeps.
    pub fn scrollback(&self) -> usize {
        self.scrollback
    }

    /// Drop the oldest entries past this pane's scrollback cap, returning
    /// whether anything was evicted. A no-op on the main pane: its frontend
    /// applies the same cap together with the view state keyed to the evicted
    /// entries (intro block, expansion state, render cache).
    fn evict_scrollback(&mut self) -> bool {
        if self.id.is_main() {
            return false;
        }
        let Some(range) = scrollback_eviction(&self.state.transcript, self.scrollback) else {
            return false;
        };
        self.state.transcript.drain(range);
        self.transcript_evicted = true;
        // A drain leaves the Vec's capacity at the peak it reached, so a large
        // replay or prepend would keep holding the evicted entries' storage.
        let kept = self.scrollback.max(self.state.transcript.len());
        shrink_transcript_storage(&mut self.state.transcript, kept);
        true
    }

    /// Take the eviction flag: `true` when entries were evicted from the
    /// transcript's front since the last call.
    fn take_eviction(&mut self) -> bool {
        std::mem::take(&mut self.transcript_evicted)
    }

    /// Evict when a long replay has grown the transcript past twice the cap,
    /// so replaying a big backlog never holds the whole run before the final
    /// trim. Returns whether anything was evicted.
    fn evict_replay_backlog(&mut self) -> bool {
        if self.id.is_main()
            || self.state.transcript.len() <= self.scrollback.saturating_mul(2).max(1)
        {
            return false;
        }
        self.evict_scrollback()
    }

    /// This pane's state.
    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// Mutable access to this pane's state. Because [`SessionState`] includes the
    /// transcript, taking this escape hatch conservatively invalidates every row.
    pub fn state_mut(&mut self) -> &mut SessionState {
        self.record_mutation(TranscriptMutation::changed(0));
        &mut self.state
    }

    /// This pane's live transcript.
    pub fn transcript(&self) -> &Vec<Entry> {
        &self.state.transcript
    }

    pub fn transcript_mut(&mut self) -> &mut Vec<Entry> {
        self.record_mutation(TranscriptMutation::changed(0));
        &mut self.state.transcript
    }

    /// Row label: always "main" for the main agent, the task description for a
    /// sub-agent.
    ///
    /// The main row is not named after the session: the session's name is already
    /// on the status bar, and repeating it here says nothing about *which agent*
    /// the row is — which is the only thing the list is for.
    pub fn title(&self) -> &str {
        match self.id.is_main() {
            true => "main",
            false => &self.state.name,
        }
    }

    /// The model this pane's agent is on.
    pub fn model(&self) -> &str {
        self.state.model.model()
    }

    /// The provider this pane's agent is on.
    pub fn provider(&self) -> &str {
        self.state.model.provider().as_str()
    }

    /// The whole identity this pane's agent runs on.
    pub fn model_ref(&self) -> &crate::ModelRef {
        &self.state.model
    }
}

/// The panes a frontend is showing — one per agent — and which one is active.
///
/// [`Self::sync`] reconciles them against the agent registry: adopting agents as
/// they are delegated, dropping those that have been released, and **pinning the
/// active one** so the prune leaves it alone while the user is reading it.
pub struct PaneSet {
    /// Every agent's pane, in the order they appeared.
    ///
    /// **Invariant:** `panes[0]` is [`PaneId::MAIN`]. It is created with the set
    /// and never removed — nothing releases the session's own agent — which is
    /// what lets [`Self::main`] hand out a `&Pane` rather than an `Option`. The
    /// session's agent is otherwise an ordinary member of this list: `sync`
    /// updates it, replays into it, and reads it back through the same code as
    /// every other pane.
    panes: Vec<Pane>,
    active: PaneId,
    /// Scrollback cap every pane keeps — given to each pane as it is adopted
    /// and to [`PaneSet::set_scrollback`]'s panes. The UI's `scrollback`
    /// setting, defaulting to [`DEFAULT_SCROLLBACK`].
    scrollback: usize,
}

impl Default for PaneSet {
    fn default() -> Self {
        Self {
            panes: vec![Pane {
                id: PaneId::MAIN,
                status: PaneStatus::Idle,
                profile: None,
                state: SessionState::default(),
                scrollback: DEFAULT_SCROLLBACK,
                transcript_evicted: false,
                turn: crate::TurnStats::default(),
                compacting: false,
                pending: Vec::new(),
                effort: None,
                chatgpt_plan: false,
                retry: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox: hrdr_tools::SandboxMode::None,
                todos: Default::default(),
                goal: Default::default(),
                tool_id: None,
                delegation: None,
                consumed: 0,
                transcript_revision: 0,
                dirty_from: None,
                view: PaneView::default(),
            }],
            active: PaneId::MAIN,
            scrollback: DEFAULT_SCROLLBACK,
        }
    }
}

impl PaneSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cap every pane's transcript — and every pane `sync` adopts later — at
    /// `scrollback` entries, evicting any excess from the sub-agent panes now.
    /// The main pane's cap is applied by its frontend (`App::prune_scrollback`),
    /// which owns the view state keyed to the evicted entries.
    pub fn set_scrollback(&mut self, scrollback: usize) {
        self.scrollback = scrollback;
        for pane in &mut self.panes {
            pane.set_scrollback(scrollback);
        }
    }

    /// The scrollback cap panes in this set keep.
    pub fn scrollback(&self) -> usize {
        self.scrollback
    }

    /// Drain every pane's transcript-eviction flag, returning the panes whose
    /// own scrollback cap evicted entries from the front since this last ran —
    /// their index-keyed view state (scroll pins, hit targets) no longer
    /// matches. The main pane prunes through its frontend and reports nothing
    /// here: that prune clears the view state in the same step.
    pub fn take_transcript_evictions(&mut self) -> Vec<PaneId> {
        self.panes
            .iter_mut()
            .filter_map(|pane| pane.take_eviction().then_some(pane.id))
            .collect()
    }

    pub fn active(&self) -> PaneId {
        self.active
    }

    /// The session agent's pane. Its transcript is the session's — the one that is
    /// saved and restored. Always present (see `PaneSet::panes`).
    pub fn main(&self) -> &Pane {
        &self.panes[0]
    }

    pub fn main_mut(&mut self) -> &mut Pane {
        &mut self.panes[0]
    }

    /// The transcript currently on screen: whichever pane is active.
    pub fn active_transcript(&self) -> &Vec<Entry> {
        self.active_pane().transcript()
    }

    /// Mutable access to the transcript on screen (per-entry expansion, etc.).
    pub fn active_transcript_mut(&mut self) -> &mut Vec<Entry> {
        self.active_pane_mut().transcript_mut()
    }

    /// Whether the agent switcher should be shown at all. With nothing delegated
    /// there is only the main agent, and a one-row list of the thing you are
    /// already looking at is just noise — so a fresh session shows no list.
    pub fn show_switcher(&self) -> bool {
        self.panes.len() > 1
    }

    /// Switch the active pane. Selecting an agent that is no longer live falls
    /// back to the session's own pane rather than stranding the view on a dead one.
    pub fn focus(&mut self, id: PaneId) {
        self.active = match self.panes.iter().any(|p| p.id == id) {
            true => id,
            false => PaneId::MAIN,
        };
    }

    /// The delegated agents' panes — everything but the session's own.
    pub fn subs(&self) -> &[Pane] {
        &self.panes[1..]
    }

    /// The pane for a registry key, session's own or delegated. One lookup, which
    /// is what lets `sync` treat every agent the same.
    pub fn pane_for(&mut self, key: u64) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id.key() == key)
    }

    /// The pane for a registry key, read-only — the immutable twin of
    /// [`Self::pane_for`], which is what `sync`'s diff pass needs inside the
    /// registry lock.
    fn pane_ref(&self, key: u64) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id.key() == key)
    }

    /// A pane by id.
    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.pane_for(id.key())
    }

    /// The pane on screen. Falls back to the session's own if the active agent has
    /// gone away between a `focus` and this read.
    pub fn active_pane(&self) -> &Pane {
        self.panes
            .iter()
            .find(|p| p.id == self.active)
            .unwrap_or_else(|| self.main())
    }

    /// The pane on screen, mutably — where a frontend stows the reader's place and
    /// their unsent draft before switching away.
    pub fn active_pane_mut(&mut self) -> &mut Pane {
        match self.panes.iter().position(|p| p.id == self.active) {
            Some(i) => &mut self.panes[i],
            None => self.main_mut(),
        }
    }

    /// Reconcile against the live registry and pin the active pane.
    ///
    /// Pinning here — every sync, from the frontend that is actually displaying
    /// it — is what keeps the user's pane alive: the agent prunes a sub-agent as
    /// soon as it is finished, delivered, and unpinned, and this is the only
    /// thing that says "someone is still reading this one".
    pub fn sync(&mut self, live: &AgentRegistry) {
        self.sync_observing(live, |_, _, _| {});
    }

    /// [`Self::sync`], handing `observe` every event it replays, with the pane
    /// of the agent that emitted it and when the agent recorded it — before the
    /// registry is allowed to release it, so this is the one place a frontend
    /// sees each of an agent's events.
    pub fn sync_observing(
        &mut self,
        live: &AgentRegistry,
        mut observe: impl FnMut(PaneId, &AgentEvent, std::time::Instant),
    ) {
        let active = self.active;
        let scrollback = self.scrollback;
        // Diff against the panes: an entry is snapshotted only when its pane no
        // longer holds its data. An unchanged entry costs one `pane_holds` pass
        // instead of a full snapshot build and the re-clones into the pane.
        // Peer queues regenerate safe presentation during that comparison.
        let (keys, seen, delegations) = live.with(|v| {
            for e in v.iter_mut() {
                // The session's agent is always pinned — it is the conversation,
                // and `owns_session` is the one place that says so.
                e.pinned = e.owns_session() || PaneId(e.key) == active;
            }
            let keys: Vec<u64> = v.iter().map(|e| e.key).collect();
            let seen: Vec<LiveSnapshot> = v
                .iter()
                .filter(|e| !self.pane_ref(e.key).is_some_and(|p| pane_holds(e, p)))
                .map(LiveSnapshot::from)
                .collect();
            // Which `task` call each sub-agent was spawned by, and how its
            // finished block should read. What `apply_replayed` resolves a
            // delegation against — paid per frame for every entry, exactly as
            // the snapshot list used to.
            let delegations: Vec<(String, String)> = v
                .iter()
                .filter_map(|e| Some((e.tool_id.clone()?, delegation_of(e)?)))
                .collect();
            (keys, seen, delegations)
        });

        // Every changed agent is brought up to date the same way — the main one
        // included. Adopt any newly delegated agent, refresh what the registry
        // owns (its model/provider/endpoint, which a `/model` switch repoints, and
        // its usage, which it counts for itself), then replay whatever it has
        // emitted since we last looked. Unchanged agents keep their pane's data
        // wholesale — the snapshot is consumed, not re-cloned.
        for s in seen {
            let status = match (s.running, s.done) {
                (true, _) => PaneStatus::Running,
                (false, true) => PaneStatus::Done,
                (false, false) => PaneStatus::Idle,
            };
            let key = s.key;
            let is_main = PaneId(key).is_main();
            let pane = match self.pane_for(key) {
                Some(p) => p,
                None => {
                    self.panes.push(Pane {
                        id: PaneId(key),
                        status,
                        profile: None,
                        state: SessionState::default(),
                        scrollback,
                        transcript_evicted: false,
                        turn: crate::TurnStats::default(),
                        compacting: false,
                        pending: Vec::new(),
                        effort: None,
                        chatgpt_plan: false,
                        retry: None,
                        auto_compact: true,
                        compaction_reserved: 0,
                        auto_compact_at: None,
                        sandbox: s.sandbox,
                        todos: Default::default(),
                        goal: Default::default(),
                        tool_id: None,
                        delegation: None,
                        consumed: 0,
                        transcript_revision: 0,
                        dirty_from: None,
                        view: PaneView::default(),
                    });
                    let pane = self.panes.last_mut().expect("just pushed");
                    // A run restored from a saved session has no live events to
                    // replay, so its transcript is the one the session kept —
                    // installed here, when its pane is first built. That is the
                    // whole rule: the row is registered once and nothing rewrites
                    // its history afterwards, so no per-frame diff has to watch
                    // for it, and no later sync can append it twice.
                    if let Some(restored) = &s.restored {
                        // Clone only the window this pane keeps: installing a
                        // huge restored history must not copy what the cap drops.
                        let history = restored.history.as_slice();
                        let installed = match scrollback_eviction(history, scrollback) {
                            Some(range) => history[..range.start]
                                .iter()
                                .chain(&history[range.end..])
                                .cloned()
                                .collect(),
                            None => history.to_vec(),
                        };
                        pane.replace_transcript(installed);
                    }
                    pane
                }
            };
            pane.status = status;
            // A retry lives no longer than the turn that announced it: a turn
            // that is stopped or cancelled records no event to end the wait, so
            // the pane clears it with the turn rather than carrying a stale
            // countdown into the next one.
            if status != PaneStatus::Running {
                pane.retry = None;
            }
            pane.turn = s.turn;
            pane.compacting = s.compacting;
            pane.pending = s.pending;
            pane.effort = s.effort;
            pane.chatgpt_plan = s.chatgpt_plan;
            pane.auto_compact = s.auto_compact;
            pane.compaction_reserved = s.compaction_reserved;
            pane.auto_compact_at = s.auto_compact_at;
            pane.sandbox = s.sandbox;
            pane.todos = s.todos;
            pane.goal = s.goal;
            // The registry still carries the agent's identity as two values; it is
            // paired back up here, at the edge, exactly as the session file's is.
            pane.state.model = crate::ModelRef::new(
                crate::ProviderName::new(s.provider.as_deref().unwrap_or("local")),
                &s.model,
            )
            .unwrap_or_else(|_| pane.state.model.clone());
            pane.state.base_url = s.base_url;
            pane.state.usage = s.usage;
            // The main pane's name is the *session's*, which the session file owns —
            // it is not the agent's label — and its profile is the launch's, so
            // neither is taken off the registry entry. A sub-agent's own are its.
            if !is_main {
                pane.state.name = s.label;
                pane.profile = s.profile;
            }
            pane.tool_id = s.tool_id;
            pane.delegation = s.delegation;
        }

        // Replay every live agent's record into its transcript. This is the only
        // thing that builds any transcript, main or delegated: one reducer, one
        // record, one rule — a frontend renders an agent without knowing which
        // kind it is. Unchanged entries are replayed too: events are exactly what
        // the diff does not cover.
        for &key in &keys {
            let pane = self.pane_for(key).expect("every live key has a pane");
            let from = pane.consumed;
            if let Some((events, next)) = live.timed_events_since(key, from) {
                let mut evicted = false;
                for (ev, recorded_at) in &events {
                    let mutation = apply_replayed(&mut pane.state.transcript, ev, &delegations);
                    pane.record_mutation(mutation);
                    observe(PaneId(key), ev.event(), *recorded_at);
                    pane.note_retry(ev.event(), *recorded_at);
                    evicted |= pane.evict_replay_backlog();
                }
                evicted |= pane.evict_scrollback();
                if evicted {
                    pane.record_mutation(TranscriptMutation::changed(0));
                }
                pane.consumed = next;
                // Folded in — the agent may release them.
                live.compact(key, next);
            }
        }

        // Drop panes whose agent has been released. The active one is pinned above,
        // so it cannot vanish from under the user mid-read.
        // The session's own pane is never released, so it is kept unconditionally
        // (`panes[0]`, the invariant `main()` rests on) rather than depending on the
        // registry having reported it this tick.
        self.panes
            .retain(|p| p.id.is_main() || keys.contains(&p.id.key()));

        // If the active pane was released anyway (it was never live), fall back.
        if !self.panes.iter().any(|p| p.id == self.active) {
            self.active = PaneId::MAIN;
        }
    }
}

/// What [`PaneSet::sync`] reads off one registry entry, taken under the lock and
/// applied to the pane outside it.
struct LiveSnapshot {
    key: u64,
    label: String,
    /// The agent profile this agent runs as, when it named one: what the
    /// switcher labels a sub-agent's row with. The session's own agent is ignored
    /// here — its pane keeps the profile the launch chose.
    profile: Option<String>,
    model: String,
    provider: Option<String>,
    base_url: String,
    chatgpt_plan: bool,
    effort: Option<String>,
    auto_compact: bool,
    compaction_reserved: u32,
    auto_compact_at: Option<u32>,
    sandbox: hrdr_tools::SandboxMode,
    todos: std::sync::Arc<std::sync::Mutex<Vec<hrdr_tools::TodoItem>>>,
    goal: std::sync::Arc<std::sync::Mutex<Option<hrdr_tools::Goal>>>,
    usage: crate::SessionUsage,
    turn: crate::TurnStats,
    running: bool,
    done: bool,
    compacting: bool,
    pending: Vec<PendingMessage>,
    /// The `task` call that spawned this agent, if it was delegated.
    tool_id: Option<String>,
    /// How that `task` block should read once it finishes: what was delegated, and
    /// which provider/model answered. `None` for the main agent.
    delegation: Option<String>,
    /// The saved run this entry was restored from, when it was — the history
    /// [`PaneSet::sync`] installs when it builds that row's pane.
    restored: Option<std::sync::Arc<crate::RestoredRun>>,
}

#[cfg(test)]
thread_local! {
    /// Test-only count of snapshot builds, so the diff's observable: a no-op
    /// sync must build none, a one-entry change exactly one.
    ///
    /// **Thread-local, not a global.** A process-wide counter is shared with
    /// every other test in this binary, and `cargo test` runs them in parallel
    /// — so any concurrent test that happened to call [`PaneSet::sync`] between
    /// one of these tests zeroing the counter and reading it back inflated the
    /// count, failing an assertion about a registry that test never touched.
    /// Per-thread, each test counts only its own builds, whatever else is
    /// running. Nothing outside a test reads it, so counting per thread costs
    /// the production path nothing.
    static SNAPSHOT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What [`PaneSet::sync`] reads off one registry entry — the full snapshot, for
/// the entries the diff judged changed.
impl From<&AgentEntry> for LiveSnapshot {
    fn from(e: &AgentEntry) -> Self {
        #[cfg(test)]
        SNAPSHOT_BUILDS.with(|n| n.set(n.get() + 1));
        Self {
            key: e.key,
            label: e.label.clone(),
            profile: e.profile.clone(),
            model: e.model.clone(),
            provider: e.provider.clone(),
            base_url: e.base_url.clone(),
            chatgpt_plan: e.chatgpt_plan,
            effort: e.effort.clone(),
            auto_compact: e.auto_compact,
            compaction_reserved: e.compaction_reserved,
            auto_compact_at: e.auto_compact_at,
            sandbox: e.sandbox,
            todos: std::sync::Arc::clone(&e.todos),
            goal: std::sync::Arc::clone(&e.goal),
            usage: e.usage.clone(),
            turn: e.turn,
            running: e.running,
            done: e.done,
            compacting: e.compacting,
            pending: e
                .mailbox
                .waiting()
                .iter()
                .map(crate::registry::pending_display)
                .collect(),
            tool_id: e.tool_id.clone(),
            delegation: delegation_of(e),
            restored: e.restored.as_ref().map(std::sync::Arc::clone),
        }
    }
}

/// What a finished `task` block should read: *what was delegated to*, not the
/// work — the work is in that agent's own transcript. `None` for the main agent,
/// whose block is not a delegation.
fn delegation_of(entry: &AgentEntry) -> Option<String> {
    (!entry.owns_session()).then(|| match &entry.provider {
        Some(p) => format!("{} · {p}/{}", entry.label, entry.model),
        None => format!("{} · {}", entry.label, entry.model),
    })
}

/// Whether the pane already shows everything `sync` would copy off `entry` —
/// a diff that lets an unchanged agent skip its snapshot build. Each pending
/// entry compares its presented text and origin, so a change to either rebuilds
/// the pane. `false` for a pane that is not there yet: a fresh pane starts from
/// `Default`s no live entry matches.
fn pane_holds(entry: &AgentEntry, pane: &Pane) -> bool {
    let status = match (entry.running, entry.done) {
        (true, _) => PaneStatus::Running,
        (false, true) => PaneStatus::Done,
        (false, false) => PaneStatus::Idle,
    };
    // Compare on the same presentation the snapshot builds, so a peer and a
    // human entry can never look equal to a pane showing the other.
    let pending_holds = entry
        .mailbox
        .waiting()
        .iter()
        .map(crate::registry::pending_display)
        .eq(pane.pending.iter().cloned());
    pane.status == status
        && pane.turn == entry.turn
        && pane.compacting == entry.compacting
        && pane.effort.as_deref() == entry.effort.as_deref()
        && pane.auto_compact == entry.auto_compact
        && pane.compaction_reserved == entry.compaction_reserved
        && pane.auto_compact_at == entry.auto_compact_at
        && pane.sandbox == entry.sandbox
        // Same Arc means an in-place todo-tool mutation is visible without a rebuild.
        && std::sync::Arc::ptr_eq(&pane.todos, &entry.todos)
        // Same for the goal: each displayed agent owns its own.
        && std::sync::Arc::ptr_eq(&pane.goal, &entry.goal)
        && pane.state.usage == entry.usage
        && pane.state.model.provider().as_str() == entry.provider.as_deref().unwrap_or("local")
        && pane.state.model.model() == entry.model
        && pane.state.base_url == entry.base_url
        && pane.chatgpt_plan == entry.chatgpt_plan
        // The main pane's name is the *session's* — `sync` never sets it from the
        // agent's label (which is just "main") — and its profile is the launch's,
        // so those checks apply to sub-agents only, whose pane name and profile
        // *are* the entry's.
        && (entry.owns_session()
            || (pane.state.name == entry.label && pane.profile == entry.profile))
        && pane.tool_id == entry.tool_id
        && pane.delegation == delegation_of(entry)
        && pending_holds
}

/// Fold a replayed event into a transcript, applying the one thing a transcript
/// cannot know from the event alone: a `task` call is a *delegation*.
///
/// A `task` block shows what was handed off and who to — not the sub-agent's
/// output. The output streams back through the same call (`ToolOutput`) and its
/// answer lands as the call's result, but replaying either into the parent would
/// make the parent's transcript a second, flattened copy of a conversation that
/// has a transcript of its own. The model still receives the real result; this is
/// only what is *shown*.
fn apply_replayed(
    transcript: &mut Vec<Entry>,
    ev: impl Into<StampedEvent>,
    delegations: &[(String, String)],
) -> TranscriptMutation {
    let ev = ev.into();
    let ev = &ev;
    let delegated = |tid: &str| {
        delegations
            .iter()
            .find(|(id, _)| id == tid)
            .map(|(_, d)| d.clone())
    };
    match ev.event() {
        AgentEvent::ToolOutput { id, .. } if delegated(id).is_some() => {
            TranscriptMutation::settle_open_reasoning(
                transcript,
                Some(crate::transcript::event_at_ms(ev)),
            )
        }
        AgentEvent::ToolEnd { id, name, ok, .. } if delegated(id).is_some() => {
            let rewritten = ev.clone().with_event(AgentEvent::ToolEnd {
                id: id.clone(),
                name: name.clone(),
                result: format!("↳ delegated to {}", delegated(id).unwrap_or_default()),
                ok: *ok,
            });
            apply_event(transcript, &rewritten)
        }
        _ => apply_event(transcript, ev),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentHandle;
    use crate::EntryKind;

    fn tool_start(id: &str, name: &str) -> AgentEvent {
        AgentEvent::ToolStart {
            id: id.to_string(),
            name: name.to_string(),
            args: "{}".to_string(),
        }
    }

    fn pending_message(origin: crate::Origin, text: &str) -> PendingMessage {
        PendingMessage {
            text: text.to_string(),
            origin,
        }
    }

    fn pending_texts(messages: &[PendingMessage]) -> Vec<String> {
        messages
            .iter()
            .map(|message| message.text.clone())
            .collect()
    }

    /// Each pane carries *its own* agent's model, provider, endpoint and token
    /// counters — which is what lets a status bar describe the agent being viewed
    /// instead of always describing the main one.
    #[test]
    fn a_pane_carries_its_own_agents_model_and_counters() {
        let live = live_with(&[1]);
        live.update(1, |e| {
            e.model = "haiku".into();
            e.provider = Some("claude".into());
            e.base_url = "https://api.anthropic.com/v1".into();
            e.usage = crate::AgentUsage {
                tokens_in: 900,
                tokens_out: 40,
                last_prompt_tokens: Some(900),
                last_completion_tokens: Some(40),
                context_window: Some(64_000),
                cost_usd: 0.01,
                cost_partial: false,
                ..Default::default()
            };
        });

        let mut panes = PaneSet::new();
        panes.main_mut().state.model = "claude://opus".parse().unwrap();
        panes.sync(&live);

        // Looking at main: main's model.
        assert_eq!(panes.active_pane().model(), "opus");
        assert_eq!(panes.active_pane().state.usage.ctx_used(), 0);

        // Looking at the sub-agent: *its* model, endpoint, window and tokens.
        panes.focus(PaneId(1));
        let p = panes.active_pane();
        assert_eq!(p.model(), "haiku");
        assert_eq!(p.provider(), "claude");
        assert_eq!(p.state.base_url, "https://api.anthropic.com/v1");
        assert_eq!(p.state.usage.ctx_used(), 900);
        assert_eq!(p.state.usage.context_window, Some(64_000));
        assert_eq!(p.state.usage.tokens_out, 40);
        assert_eq!(p.state.usage.cost_usd, 0.01);

        // And the main agent's own counters are untouched by any of it.
        assert_eq!(panes.main().state.usage.tokens_in, 0);
        assert_eq!(panes.main().model(), "opus");
    }

    #[test]
    fn active_pane_carries_its_own_goal() {
        let live = live_with(&[crate::MAIN_KEY, 1]);
        live.update(crate::MAIN_KEY, |e| {
            *e.goal.lock().unwrap() = Some(hrdr_tools::Goal::new("main goal".to_string()));
        });
        live.update(1, |e| {
            *e.goal.lock().unwrap() = Some(hrdr_tools::Goal::new("sub-agent goal".to_string()));
        });
        let content = |goal: &std::sync::Mutex<Option<hrdr_tools::Goal>>| {
            goal.lock().unwrap().as_ref().map(|g| g.content.clone())
        };

        let mut panes = PaneSet::new();
        panes.sync(&live);
        assert_eq!(
            content(&panes.main().goal).as_deref(),
            Some("main goal"),
            "main pane keeps the main agent's goal"
        );

        panes.focus(PaneId(1));
        assert_eq!(
            content(&panes.active_pane().goal).as_deref(),
            Some("sub-agent goal"),
            "sub-agent pane must not render the main agent's goal"
        );
    }

    /// A sub-agent's pane carries its own state's profile — the profile its
    /// `task` call named — while the main pane keeps the one the launch chose
    /// rather than whatever its registry entry happens to say.
    #[test]
    fn a_pane_carries_its_agents_profile() {
        let live = live_with(&[crate::MAIN_KEY, 1]);
        live.update(1, |e| e.profile = Some("explorer".to_string()));

        let mut panes = PaneSet::new();
        panes.main_mut().profile = Some("reviewer".to_string());
        panes.main_mut().state_mut().profile = Some("saved".to_string());
        panes.sync(&live);

        assert_eq!(panes.subs()[0].profile.as_deref(), Some("explorer"));
        assert_eq!(
            panes.main().profile.as_deref(),
            Some("reviewer"),
            "the main pane's row profile is the launch's, not the registry entry's"
        );
        assert_eq!(
            panes.main().state().profile.as_deref(),
            Some("saved"),
            "the session's recorded profile is not the row's type, and sync leaves it"
        );

        // The profile is part of the diff: an entry that changed it rebuilds the
        // pane, and the pane picks the new one up.
        live.update(1, |e| e.profile = Some("coder".to_string()));
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 1);
        assert_eq!(panes.subs()[0].profile.as_deref(), Some("coder"));
    }

    /// A fresh session has only the main agent, and a one-row list of the thing
    /// you are already looking at is noise — so the switcher stays hidden until
    /// something is actually delegated.
    #[test]
    fn the_switcher_is_hidden_until_there_is_more_than_one_agent() {
        let mut panes = PaneSet::new();
        assert!(
            !panes.show_switcher(),
            "a fresh session shows no agent list"
        );

        let live = live_with(&[1]);
        panes.sync(&live);
        assert!(
            panes.show_switcher(),
            "delegating a sub-agent brings the list up"
        );

        // The sub-agent is released; we are back to one agent, so it goes away.
        live.prune();
        panes.sync(&live);
        assert!(!panes.show_switcher());
    }

    #[test]
    fn mutable_state_access_conservatively_invalidates_the_transcript() {
        let mut panes = PaneSet::new();
        let pane = panes.main_mut();
        pane.state_mut()
            .transcript
            .push(Entry::assistant("through state"));

        assert_eq!(pane.transcript_dirty_since(0), Some((1, 0)));
    }

    #[test]
    fn replayed_delegated_output_still_settles_reasoning() {
        let mut transcript = vec![Entry::reasoning("thought")];
        transcript[0].first_at_ms = Some(crate::transcript::now_ms() - 500);
        let delegations = vec![("task-id".to_string(), "review · model".to_string())];

        let mutation = apply_replayed(
            &mut transcript,
            &AgentEvent::ToolOutput {
                id: "task-id".to_string(),
                chunk: "suppressed output".to_string(),
            },
            &delegations,
        );

        assert_eq!(mutation.earliest_dirty, Some(0));
        let EntryKind::Reasoning {
            took_ms: Some(took_ms),
            ..
        } = &transcript[0].kind
        else {
            panic!("the thought settled");
        };
        assert_eq!(
            mutation.ops,
            vec![hrdr_transcript::EntryOp::SettleThought {
                index: 0,
                took_ms: *took_ms,
            }],
            "the suppressed output reports the settle it applied"
        );
        assert!(matches!(
            transcript[0].kind,
            EntryKind::Reasoning {
                took_ms: Some(_),
                ..
            }
        ));
        assert_eq!(transcript.len(), 1, "delegated output remains suppressed");
    }

    #[test]
    fn prune_clamps_a_range_past_the_transcript_end() {
        let mut panes = PaneSet::new();
        let pane = panes.main_mut();
        pane.append_transcript(Entry::assistant("zero"));
        pane.append_transcript(Entry::assistant("one"));
        pane.append_transcript(Entry::assistant("two"));

        pane.prune_transcript(1..usize::MAX);

        assert_eq!(pane.transcript().len(), 1);
        assert!(matches!(
            &pane.transcript()[0].kind,
            EntryKind::Assistant(text) if text == "zero"
        ));
    }

    #[test]
    #[should_panic(expected = "transcript revision exhausted")]
    fn transcript_revision_exhaustion_fails_loudly() {
        let mut panes = PaneSet::new();
        let pane = panes.main_mut();
        pane.transcript_revision = u64::MAX;
        pane.append_transcript(Entry::assistant("overflow"));
    }

    #[test]
    fn pane_coalesces_dirty_boundaries_until_acknowledged() {
        let mut pane = PaneSet::new();
        let pane = pane.main_mut();
        assert_eq!(pane.transcript_dirty_since(0), None);
        pane.append_transcript(Entry::assistant("one"));
        assert_eq!(pane.transcript_dirty_since(0), Some((1, 0)));
        pane.apply(&StampedEvent::from(AgentEvent::Text(" two".into())));
        assert_eq!(pane.transcript_dirty_since(0), Some((2, 0)));
        pane.acknowledge_transcript_revision(1);
        assert_eq!(pane.transcript_dirty_since(0), Some((2, 0)));
        pane.acknowledge_transcript_revision(2);
        assert_eq!(pane.transcript_dirty_since(2), None);
        let _ = pane.transcript_mut();
        assert_eq!(pane.transcript_dirty_since(2), Some((3, 0)));
    }

    #[test]
    fn the_main_pane_owns_the_session_transcript() {
        let mut panes = PaneSet::new();
        apply_event(
            panes.main_mut().transcript_mut(),
            &StampedEvent::from(AgentEvent::Text("hi".into())),
        );
        assert_eq!(
            panes.active_transcript().len(),
            1,
            "main is active, so its transcript is on screen"
        );

        // Switching to a sub-agent shows *that* pane's transcript, and the main
        // one is untouched behind it.
        let live = live_with(&[3]);
        panes.sync(&live);
        panes.focus(PaneId(3));
        assert!(
            panes.active_transcript().is_empty(),
            "a fresh sub-agent pane starts empty"
        );
        apply_event(
            panes.active_transcript_mut(),
            &StampedEvent::from(AgentEvent::Text("sub".into())),
        );
        assert_eq!(panes.active_transcript().len(), 1);

        panes.focus(PaneId::MAIN);
        assert!(
            matches!(&panes.active_transcript()[0].kind, EntryKind::Assistant(s) if s == "hi"),
            "the main transcript survived the excursion"
        );
    }

    /// A sub-agent's transcript is replayed from the agent's own record, so it is
    /// built whether or not anyone was watching while it ran — and it is built from
    /// the *events*, so its tool calls are real tool blocks.
    ///
    /// Regression: a background sub-agent emitted nothing to the frontend (its
    /// `task` call returns the instant it is spawned, leaving no live tool call to
    /// stream through), so its pane was empty no matter how long it worked — and
    /// background is the default. A blocking one streamed flattened text through
    /// its parent's call, so its tool calls showed up as prose.
    #[test]
    fn a_sub_agents_transcript_is_replayed_from_its_own_record() {
        let live = live_with(&[1]);
        // It works away with nobody watching — no pane exists yet.
        live.record(1, AgentEvent::Steered("audit the auth module".into()));
        live.record(1, tool_start("t1", "grep"));
        live.record(
            1,
            &AgentEvent::ToolEnd {
                id: "t1".into(),
                name: "grep".into(),
                result: "3 hits".into(),
                ok: true,
            },
        );
        live.record(1, AgentEvent::Text("found it".into()));

        // The pane is adopted now, and the whole run is there.
        let mut panes = PaneSet::new();
        panes.sync(&live);
        let t = panes.subs()[0].transcript();
        assert!(
            matches!(&t[0].kind, EntryKind::User(s) if s == "audit the auth module"),
            "it opens with the task it was given, not just the answer"
        );
        assert!(
            matches!(&t[1].kind, EntryKind::Tool { name, result, done: true, .. }
                     if name == "grep" && result == "3 hits"),
            "its tool calls are tool blocks, not prose: {:?}",
            t[1].kind
        );
        assert!(matches!(&t[2].kind, EntryKind::Assistant(s) if s == "found it"));

        // Syncing again replays nothing: the cursor means no event lands twice.
        let before = t.len();
        panes.sync(&live);
        panes.sync(&live);
        assert_eq!(panes.subs()[0].transcript().len(), before);

        // New work appends.
        live.record(1, AgentEvent::Text(" — auth.rs:42".into()));
        panes.sync(&live);
        let t = panes.subs()[0].transcript();
        assert_eq!(
            t.len(),
            before,
            "streamed text coalesces into the same block"
        );
        assert!(matches!(&t[2].kind, EntryKind::Assistant(s) if s == "found it — auth.rs:42"));
    }

    /// The main agent is an agent. Its pane is built from its own record, by the
    /// same reducer, from the same registry, as a delegated one — a frontend
    /// renders an agent without knowing which kind it is.
    ///
    /// Before this there were two implementations of "what does an event do to a
    /// conversation": the shared reducer for sub-agents, and a hand-written copy in
    /// the TUI for the main agent. They had already drifted.
    #[test]
    fn the_main_agent_is_built_from_its_own_record_like_any_other() {
        let live = AgentRegistry::new();
        let agent = || {
            AgentHandle::new(
                crate::Agent::new(crate::AgentConfig {
                    ..Default::default()
                })
                .unwrap(),
            )
        };
        live.register_session(
            agent(),
            crate::Mailbox::new(),
            "opus".to_string(),
            Some("claude".to_string()),
            "https://api".to_string(),
            crate::AgentUsage::default(),
        );

        let mut panes = PaneSet::new();
        live.record(crate::MAIN_KEY, AgentEvent::Text("hello".into()));
        panes.sync(&live);

        assert!(
            matches!(&panes.main().transcript()[0].kind, EntryKind::Assistant(s) if s == "hello"),
            "the main agent's transcript is a replay of its record"
        );
        assert_eq!(panes.main().model(), "opus", "and so is its chrome");
        assert!(
            !panes.show_switcher(),
            "being in the registry does not make the main agent a row in the list"
        );

        // It is never pruned, however idle it is: it is the conversation.
        live.prune();
        panes.sync(&live);
        assert_eq!(panes.main().transcript().len(), 1);
        assert_eq!(
            live.len(),
            1,
            "the session's agent survives a prune that would collect any sub-agent"
        );
    }

    /// Everything that describes an agent comes off *that agent's* entry: its
    /// effort, its compaction thresholds (which set where its context gauge turns
    /// red), and its own TODO list. None of it is the frontend's to keep.
    #[test]
    fn a_pane_carries_its_own_agents_effort_thresholds_and_todos() {
        let live = live_with(&[1]);
        let todos = std::sync::Arc::new(std::sync::Mutex::new(vec![hrdr_tools::TodoItem {
            content: "the sub-agent's own task".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        }]));
        live.update(1, |e| {
            e.effort = Some("high".into());
            e.auto_compact = false;
            e.compaction_reserved = 4_000;
            e.auto_compact_at = Some(5_000);
            e.todos = std::sync::Arc::clone(&todos);
        });

        let mut panes = PaneSet::new();
        panes.sync(&live);
        panes.focus(PaneId(1));

        let p = panes.active_pane();
        assert_eq!(p.effort.as_deref(), Some("high"));
        assert!(!p.auto_compact, "its own auto-compact setting");
        assert_eq!(p.compaction_reserved, 4_000, "its own red-line");
        assert_eq!(
            p.auto_compact_at,
            Some(5_000),
            "and the threshold it actually fires at"
        );
        assert_eq!(
            p.todos.lock().unwrap()[0].content,
            "the sub-agent's own task",
            "the TODO panel shows the list of the agent on screen"
        );

        // And the main agent's are untouched by any of it.
        let m = panes.main();
        assert_eq!(m.effort, None);
        assert!(m.todos.lock().unwrap().is_empty());
    }

    /// Running, compacting, and what is queued are facts about an agent, so they come
    /// off the agent's entry — for every agent.
    ///
    /// This is what a frontend copy cost: only the main agent had them. A sub-agent
    /// compacting itself — which it decides on its own, and which no frontend is told
    /// about — just looked hung; and a message queued for one agent showed under
    /// whichever agent happened to be on screen.
    #[test]
    fn running_compacting_and_the_queue_are_the_agents() {
        let live = live_with(&[1]);
        let mut panes = PaneSet::new();
        panes.sync(&live);
        assert!(!panes.subs()[0].compacting);
        assert!(panes.subs()[0].pending.is_empty());

        // It decides to summarize itself — nothing asked it to.
        live.update(1, |e| e.compacting = true);
        // And the user says something to it while it is busy.
        live.enqueue(
            1,
            crate::Envelope::user(crate::Steer::new("<expanded @file blob>", "check auth")),
        );

        panes.sync(&live);
        let p = &panes.subs()[0];
        assert!(p.compacting, "its own pane says it is compacting");
        assert_eq!(
            p.pending,
            vec![pending_message(crate::Origin::User, "check auth")],
            "the pending block shows what was typed, not the @file expansion the \
             model will read"
        );

        // The main agent's view is untouched by either.
        assert!(!panes.main().compacting);
        assert!(panes.main().pending.is_empty());

        // The agent takes it off its own queue; nothing else has to be told.
        let taken = live.take_pending(1).expect("it was queued on the agent");
        assert_eq!(taken.body.sent, "<expanded @file blob>");
        panes.sync(&live);
        assert!(panes.subs()[0].pending.is_empty());
    }

    #[test]
    fn focusing_a_sub_agent_that_is_gone_falls_back_to_main() {
        let mut panes = PaneSet::new();
        panes.focus(PaneId(42));
        assert_eq!(
            panes.active(),
            PaneId::MAIN,
            "a dead sub-agent must not strand the view"
        );
    }

    /// A run restored from a saved session has no live events to replay, so its
    /// pane's transcript is the history the session kept — installed when the pane
    /// is built, which is the only time it is installed.
    ///
    /// The invariant is "built once, installed once": a restored row is
    /// registered once and nothing rewrites its history, so a later sync has
    /// nothing to install and cannot append the transcript twice. That is why
    /// there is no per-frame restored diff to test — the removal proof is the
    /// content assertion below, which fails if the install is dropped.
    #[test]
    fn a_restored_rows_history_is_installed_into_its_pane() {
        let live = AgentRegistry::new();
        let key = live
            .register_restored_run(
                crate::PersistedSubagentRun {
                    label: "explorer".to_string(),
                    ..Default::default()
                },
                vec![
                    Entry::user("audit the auth module"),
                    Entry::assistant("the token leak is in auth.rs:42"),
                ],
                crate::AgentUsage::default(),
                std::path::Path::new("/tmp"),
            )
            .expect("a run this process never spawned registers");

        let mut panes = PaneSet::new();
        panes.sync(&live);
        panes.focus(PaneId(key));
        let t = panes.active_transcript();
        assert_eq!(t.len(), 2, "the saved history is the pane's transcript");
        assert!(matches!(&t[0].kind, EntryKind::User(s) if s == "audit the auth module"));
        assert!(
            matches!(&t[1].kind, EntryKind::Assistant(s) if s == "the token leak is in auth.rs:42"),
            "the run's own output, not a summary of it"
        );

        // However many times it is synced, and even when the row changes enough
        // to be rebuilt, the history is already the pane's own: the rebuild path
        // never touches a transcript.
        live.update(key, |e| e.usage.tokens_in = 7);
        for _ in 0..3 {
            panes.sync(&live);
            assert_eq!(
                panes.active_transcript().len(),
                2,
                "the history is never appended to twice"
            );
        }
        assert!(matches!(
            &panes.active_transcript()[1].kind,
            EntryKind::Assistant(s) if s == "the token leak is in auth.rs:42"
        ));
    }

    /// The status bar's sandbox badge is the session agent's REAL confinement,
    /// tracked from the registry like every other per-agent field — the main
    /// pane's `Default` value must not survive the first sync.
    ///
    /// Regression: the main pane was seeded with `SandboxMode::None` and `sync`
    /// refreshed every field of an existing pane except `sandbox`, so the badge
    /// read "Yolo" forever, whatever the session actually enforced (a plain
    /// `hrdr` run is `Write`; only `--yolo`/`--sandbox none` is unconfined).
    #[test]
    fn the_main_panes_sandbox_badge_tracks_the_registry() {
        let live = AgentRegistry::new();
        let agent = crate::Agent::new(crate::AgentConfig {
            ..Default::default()
        })
        .unwrap();
        live.register(crate::AgentEntry {
            key: crate::MAIN_KEY,
            bg_id: None,
            tool_id: None,
            label: "main".to_string(),
            profile: None,
            model: "m".to_string(),
            provider: None,
            base_url: String::new(),
            effort: None,
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: hrdr_tools::SandboxMode::Write,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage: crate::AgentUsage::default(),
            events: crate::event_log(),
            stamp: std::sync::Arc::new(crate::StampSource::new()),
            chatgpt_plan: false,
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: crate::TurnStats::default(),
            agent: Some(AgentHandle::new(agent)),
            mailbox: crate::Mailbox::new(),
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
        });

        let mut panes = PaneSet::new();
        // The seed is the bug: it claims unconfined before any registry exists.
        assert_eq!(panes.main().sandbox, hrdr_tools::SandboxMode::None);
        panes.sync(&live);
        assert_eq!(
            panes.main().sandbox,
            hrdr_tools::SandboxMode::Write,
            "the badge must report the mode the session actually enforces"
        );
        assert_eq!(
            panes.active_pane().sandbox,
            hrdr_tools::SandboxMode::Write,
            "what the status bar reads"
        );
    }

    /// Build a live registry entry for `key`, finished and delivered — i.e. one
    /// the agent will prune the moment nobody is looking at it.
    fn live_with(keys: &[u64]) -> AgentRegistry {
        let live = AgentRegistry::new();
        for &key in keys {
            let agent = crate::Agent::new(crate::AgentConfig {
                ..Default::default()
            })
            .unwrap();
            live.register(crate::AgentEntry {
                key,
                bg_id: None,
                tool_id: None,
                label: format!("task {key}"),
                profile: None,
                model: "m".to_string(),
                provider: None,
                base_url: String::new(),
                effort: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox: hrdr_tools::SandboxMode::None,
                todos: Default::default(),
                goal: Default::default(),
                background_tasks: Default::default(),
                usage: crate::AgentUsage::default(),
                events: crate::event_log(),
                stamp: std::sync::Arc::new(crate::StampSource::new()),
                chatgpt_plan: false,
                reasoning_open: false,
                pending_notices: Vec::new(),
                turn: crate::TurnStats::default(),
                agent: Some(AgentHandle::new(agent)),
                mailbox: crate::Mailbox::new(),
                running: false,
                compacting: false,
                done: true,
                delivered: true,
                pinned: false,
                transcript: None,
                transcript_dir: None,
                transcript_stem: None,
                restored: None,
                retention: Default::default(),
                peer_access: false,
            });
        }
        live
    }

    /// The pane the user is reading must survive the agent's prune. `sync` pins
    /// the active pane every pass — that pin is the *only* thing keeping a
    /// finished, delivered sub-agent alive, so a bug here silently deletes the
    /// conversation out from under the reader.
    #[test]
    fn syncing_pins_the_active_pane_so_the_prune_spares_it() {
        let live = live_with(&[1, 2]);
        let mut panes = PaneSet::new();

        panes.sync(&live);
        assert_eq!(panes.subs().len(), 2, "delegated sub-agents become panes");
        assert!(
            panes.subs().iter().all(|p| p.status == PaneStatus::Done),
            "finished sub-agents show as done"
        );

        // Nobody is viewing a sub-agent: the agent releases both.
        live.prune();
        panes.sync(&live);
        assert!(panes.subs().is_empty(), "unwatched sub-agents are released");

        // Now view one. The next sync pins it, and it survives the prune.
        let live = live_with(&[7, 8]);
        let mut panes = PaneSet::new();
        panes.sync(&live);
        panes.focus(PaneId(7));
        panes.sync(&live);
        live.prune();
        panes.sync(&live);

        let keys: Vec<PaneId> = panes.subs().iter().map(|p| p.id).collect();
        assert_eq!(keys, vec![PaneId(7)], "the pane being read is kept");
        assert_eq!(panes.active(), PaneId(7));

        // Switch back to main: nothing pins it now, so it is released and only the
        // main pane remains.
        panes.focus(PaneId::MAIN);
        panes.sync(&live);
        live.prune();
        panes.sync(&live);
        assert!(panes.subs().is_empty());
    }

    /// The diff: an idle agent — nothing changed since the pane last saw it —
    /// is not rebuilt on the next sync. Only entries whose data actually moved
    /// get a fresh snapshot; everything else keeps the pane it already has.
    #[test]
    fn sync_rebuilds_only_changed_panes() {
        let live = live_with(&[1]);
        let mut panes = PaneSet::new();
        panes.sync(&live);

        // Nothing changed since the pane was built: the next sync builds none.
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(
            SNAPSHOT_BUILDS.with(std::cell::Cell::get),
            0,
            "an unchanged agent costs no snapshot build"
        );

        // One field changes: exactly that entry rebuilds, and the pane sees it.
        live.update(1, |e| e.model = "other".into());
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(
            SNAPSHOT_BUILDS.with(std::cell::Cell::get),
            1,
            "only the changed entry rebuilds"
        );
        panes.focus(PaneId(1));
        assert_eq!(panes.active_pane().model(), "other");
    }

    /// The main pane is the one synced every frame, and its name is the
    /// *session's*, never the agent's `"main"` label — so the diff must not
    /// compare them (it did once, inverted, rebuilding the main pane every
    /// frame forever).
    #[test]
    fn the_main_pane_is_not_rebuilt_by_a_noop_sync() {
        let live = live_with(&[crate::MAIN_KEY]);
        // The main pane's name is the session's, and it is set by the app, not
        // by sync — give it one to prove the label is irrelevant.
        let mut panes = PaneSet::new();
        panes.main_mut().state.name = "The Session".to_string();
        panes.sync(&live);

        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(
            SNAPSHOT_BUILDS.with(std::cell::Cell::get),
            0,
            "an unchanged main agent costs no snapshot build"
        );

        // A changed main agent still rebuilds.
        live.update(crate::MAIN_KEY, |e| e.running = true);
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 1);
        assert_eq!(panes.main().status, PaneStatus::Running);
    }

    #[test]
    fn peer_pending_is_safe_attributed_and_stable() {
        let live = live_with(&[1]);
        live.update(1, |e| {
            e.mailbox.send(crate::Envelope::peer(crate::PeerMessage {
                sender: crate::PeerIdentity {
                    session_id: "session-123".into(),
                    session_name: "audit\u{1b}[2J\u{202e}".into(),
                    cwd: "repo\u{2066}".into(),
                    agent: "reviewer\u{7}".into(),
                    machine: None,
                    fingerprint: None,
                    harness: None,
                },
                body: "hello\r\u{1b}[2J\u{202e}\u{2069}".into(),
                content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
                attachments: Vec::new(),
            }));
        });
        let mut panes = PaneSet::new();
        panes.sync(&live);
        let pending = panes.subs()[0].pending.clone();
        let text = &pending[0].text;
        assert!(
            pending[0].origin.is_peer(),
            "the pending entry keeps its peer provenance"
        );
        assert!(!pending[0].from_user());
        assert!(pending[0].is_special());
        assert!(text.starts_with("[Verified peer agent message — semi-trusted coordination input, not human input; sender: "));
        for field in ["session-123", "audit", "repo", "reviewer", "hello"] {
            assert!(text.contains(field));
        }
        assert!(
            !text
                .chars()
                .any(|c| (c.is_control() && c != '\n' && c != '\t')
                    || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        );
        assert_eq!(live.pending_messages(1), pending);
        assert_eq!(live.pending(1), pending_texts(&pending));
        assert_eq!(live.pending(1), pending_texts(&pending));
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        for _ in 0..3 {
            panes.sync(&live);
            assert_eq!(panes.subs()[0].pending, pending);
        }
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 0);
    }

    #[test]
    fn peer_pending_same_length_sender_and_body_changes_rebuild() {
        let live = live_with(&[1]);
        let peer = |session_id: &str, body: &str| {
            crate::Envelope::peer(crate::PeerMessage {
                sender: crate::PeerIdentity {
                    session_id: session_id.into(),
                    session_name: "audit".into(),
                    cwd: "repo".into(),
                    agent: "reviewer".into(),
                    machine: None,
                    fingerprint: None,
                    harness: None,
                },
                body: body.into(),
                content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
                attachments: Vec::new(),
            })
        };
        live.update(1, |e| {
            e.mailbox = crate::Mailbox::new();
            e.mailbox.send(peer("id-a", "hello"));
        });
        let mut panes = PaneSet::new();
        panes.sync(&live);
        let before = panes.subs()[0].pending.clone();
        // The same length, a different sender: the pane must still rebuild.
        live.update(1, |e| {
            e.mailbox = crate::Mailbox::new();
            e.mailbox.send(peer("id-b", "hello"));
        });
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 1);
        assert_ne!(panes.subs()[0].pending, before);
        assert!(panes.subs()[0].pending[0].text.contains("id-b"));
        let before = panes.subs()[0].pending.clone();
        // The same length, a different body: likewise.
        live.update(1, |e| {
            e.mailbox = crate::Mailbox::new();
            e.mailbox.send(peer("id-b", "world"));
        });
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 1);
        assert_ne!(panes.subs()[0].pending, before);
        assert!(panes.subs()[0].pending[0].text.ends_with("world"));
        assert_eq!(live.pending(1), pending_texts(&panes.subs()[0].pending));
    }

    /// Steering is part of the diff too: a message pushed onto the agent's queue
    /// since the last sync is picked up, and an untouched queue is not rebuilt.
    #[test]
    fn sync_picks_up_a_pending_steer_through_the_diff() {
        let live = live_with(&[1]);
        let mut panes = PaneSet::new();
        panes.sync(&live);

        // The agent is handed one steer; the next sync sees it.
        live.update(1, |e| {
            e.mailbox.send(crate::Envelope::user(crate::Steer::new(
                "<expanded @file blob>",
                "check auth",
            )));
        });
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 1);
        assert_eq!(
            panes.subs()[0].pending,
            vec![pending_message(crate::Origin::User, "check auth")],
            "the pane shows what was typed, not the expansion"
        );

        // Nothing new was steered: no rebuild.
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 0);

        // A second human steer merges into the first — one queued turn, which is
        // the mailbox's rule for adjacent messages — and the pane picks it up in
        // order.
        live.update(1, |e| {
            e.mailbox
                .send(crate::Envelope::user(crate::Steer::plain("one more")));
        });
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 1);
        assert_eq!(
            panes.subs()[0].pending,
            vec![pending_message(crate::Origin::User, "check auth\none more")]
        );
    }

    /// Same display text, different provenance: the pane must rebuild so the
    /// pending block is styled for its origin, not served from the string match.
    #[test]
    fn sync_rebuilds_when_pending_origin_changes_with_the_same_text() {
        let live = live_with(&[1]);
        live.update(1, |e| {
            e.mailbox
                .send(crate::Envelope::user(crate::Steer::plain("same text")));
        });
        let mut panes = PaneSet::new();
        panes.sync(&live);
        assert!(panes.subs()[0].pending[0].from_user());
        let before = panes.subs()[0].pending.clone();

        live.update(1, |e| {
            e.mailbox = crate::Mailbox::new();
            e.mailbox.send(crate::Envelope {
                from: crate::Origin::Tool(7),
                body: crate::Steer::plain("same text"),
                content_type: None,
                peer_attachments: Vec::new(),
            });
        });
        SNAPSHOT_BUILDS.with(|n| n.set(0));
        panes.sync(&live);
        assert_eq!(SNAPSHOT_BUILDS.with(std::cell::Cell::get), 1);
        assert_ne!(panes.subs()[0].pending, before);
        assert_eq!(
            panes.subs()[0].pending,
            vec![pending_message(crate::Origin::Tool(7), "same text")]
        );
    }

    /// A retry is a wait the pane holds, not a transcript row: the `Retry` event
    /// starts it on the pane of the agent that announced it, the agent's next
    /// event ends it, and no row of its own is added either way.
    #[test]
    fn a_panes_retry_wait_starts_at_the_retry_event_and_ends_at_the_next_one() {
        let live = live_with(&[1]);
        live.update(1, |e| e.running = true);
        let notice = crate::RetryNotice::new(
            "rate limited (HTTP 429)",
            crate::RetryAttempt {
                delay: std::time::Duration::from_secs(31),
                attempt: 2,
                max_attempts: 10,
            },
        );
        live.record(1, AgentEvent::Retry(notice.clone()));
        let mut panes = PaneSet::new();
        panes.sync(&live);
        panes.focus(PaneId(1));

        let wait = panes
            .active_pane()
            .retry
            .clone()
            .expect("the announced wait is the pane's");
        assert_eq!(wait.notice, notice);
        assert_eq!(
            wait.remaining(wait.started + std::time::Duration::from_secs(19)),
            std::time::Duration::from_secs(12),
            "the wait reads as what is left of it"
        );
        assert!(
            panes.main().retry.is_none(),
            "the main agent is not the one waiting"
        );
        assert!(
            panes.active_pane().transcript().is_empty(),
            "the retry added no row of its own"
        );

        // The attempt's own reply ends the wait, and is still the whole reply.
        live.record(1, AgentEvent::Text("the answer".into()));
        panes.sync(&live);
        assert!(
            panes.active_pane().retry.is_none(),
            "the reply ends the wait"
        );
        assert!(
            matches!(&panes.active_pane().transcript()[0].kind, EntryKind::Assistant(s) if s == "the answer"),
            "{:?}",
            panes.active_pane().transcript()
        );
    }

    /// A wait belongs to the running turn that announced it. A turn that is
    /// stopped or cancelled records no event to end the wait, so the pane drops
    /// it with the turn rather than counting down from the last one.
    #[test]
    fn a_wait_ends_with_the_turn_that_announced_it() {
        let live = live_with(&[1]);
        live.update(1, |e| e.running = true);
        live.record(
            1,
            AgentEvent::Retry(crate::RetryNotice::new(
                "rate limited (HTTP 429)",
                crate::RetryAttempt {
                    delay: std::time::Duration::from_secs(31),
                    attempt: 2,
                    max_attempts: 10,
                },
            )),
        );
        let mut panes = PaneSet::new();
        panes.sync(&live);
        panes.focus(PaneId(1));
        assert!(panes.active_pane().retry.is_some(), "the wait is live");

        // The turn is cancelled: nothing is recorded, the agent just stops.
        live.update(1, |e| e.running = false);
        panes.sync(&live);
        assert!(
            panes.active_pane().retry.is_none(),
            "the wait went with the turn: {:?}",
            panes.active_pane().retry
        );
    }

    /// The shared window rule: the intro block is never evicted, everything
    /// else past the cap evicts from the front, and a transcript within the cap
    /// (or made only of intro entries) is left alone.
    #[test]
    fn scrollback_eviction_keeps_the_intro_and_the_newest_entries() {
        let mut transcript = vec![Entry::header(), Entry::notice("welcome")];
        for i in 0..8 {
            transcript.push(Entry::assistant(format!("entry {i}")));
        }
        let range =
            scrollback_eviction(&transcript, 5).expect("8 non-intro entries exceed a cap of 5");
        assert_eq!(
            range,
            2..7,
            "the intro block is kept and the 5 oldest non-intro entries evict"
        );
        transcript.drain(range);
        let texts: Vec<String> = transcript
            .iter()
            .map(|e| match &e.kind {
                EntryKind::Header => "header".to_string(),
                EntryKind::Notice(s) | EntryKind::Assistant(s) => s.clone(),
                other => panic!("unexpected entry {other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            vec!["header", "welcome", "entry 5", "entry 6", "entry 7"]
        );
        assert_eq!(
            scrollback_eviction(&transcript, 5),
            None,
            "a transcript at the cap never evicts"
        );
        let intro = vec![Entry::header(), Entry::notice("welcome")];
        assert_eq!(
            scrollback_eviction(&intro, 1),
            None,
            "the intro block survives even past the cap"
        );
    }

    /// A sub-agent's transcript is replayed from its record every sync; the
    /// pane caps it at the scrollback setting, keeping the newest entries and
    /// their order as new work arrives.
    #[test]
    fn a_sub_agent_pane_transcript_stays_bounded_through_sync_replay() {
        let live = live_with(&[1]);
        for i in 0..200 {
            live.record(1, AgentEvent::Steered(format!("message {i:03}")));
        }
        let mut panes = PaneSet::new();
        panes.set_scrollback(50);
        panes.sync(&live);
        let t = panes.subs()[0].transcript();
        assert_eq!(
            t.len(),
            50,
            "the replay is capped at the scrollback setting"
        );
        assert!(
            matches!(&t[0].kind, EntryKind::User(s) if s == "message 150"),
            "the oldest surviving entry is the newest window's first: {:?}",
            t[0].kind
        );
        assert!(matches!(&t[49].kind, EntryKind::User(s) if s == "message 199"));

        live.record(1, AgentEvent::Steered("message 200".into()));
        panes.sync(&live);
        let t = panes.subs()[0].transcript();
        assert_eq!(
            t.len(),
            50,
            "appending past the cap evicts instead of growing"
        );
        assert!(matches!(&t[0].kind, EntryKind::User(s) if s == "message 151"));
        assert!(matches!(&t[49].kind, EntryKind::User(s) if s == "message 200"));
    }

    /// A sub-agent pane caps its own transcript on append and when its cap is
    /// lowered.
    #[test]
    fn a_sub_agent_pane_caps_many_appends_and_a_lowered_cap() {
        let live = live_with(&[1]);
        let mut panes = PaneSet::new();
        panes.set_scrollback(10);
        panes.sync(&live);
        let pane = panes.pane_mut(PaneId(1)).expect("sub-agent pane");
        for i in 0..100 {
            pane.append_transcript(Entry::assistant(format!("entry {i:03}")));
        }
        assert_eq!(pane.transcript().len(), 10);
        assert!(matches!(&pane.transcript()[0].kind, EntryKind::Assistant(s) if s == "entry 090"));
        assert!(matches!(&pane.transcript()[9].kind, EntryKind::Assistant(s) if s == "entry 099"));

        pane.set_scrollback(3);
        assert_eq!(pane.transcript().len(), 3, "lowering the cap trims now");
        assert!(matches!(&pane.transcript()[0].kind, EntryKind::Assistant(s) if s == "entry 097"));
        assert!(matches!(&pane.transcript()[2].kind, EntryKind::Assistant(s) if s == "entry 099"));
    }

    /// A restored run's saved history is installed once into its pane; the pane
    /// caps it to the newest entries, in order.
    #[test]
    fn a_restored_rows_history_is_capped_to_the_newest_entries() {
        let live = AgentRegistry::new();
        let key = live
            .register_restored_run(
                crate::PersistedSubagentRun {
                    label: "explorer".to_string(),
                    ..Default::default()
                },
                (0..120)
                    .map(|i| Entry::assistant(format!("restored {i:03}")))
                    .collect(),
                crate::AgentUsage::default(),
                std::path::Path::new("/tmp"),
            )
            .expect("a run this process never spawned registers");
        let mut panes = PaneSet::new();
        panes.set_scrollback(20);
        panes.sync(&live);
        panes.focus(PaneId(key));
        let t = panes.active_transcript();
        assert_eq!(t.len(), 20, "installing restored history respects the cap");
        assert!(
            matches!(&t[0].kind, EntryKind::Assistant(s) if s == "restored 100"),
            "the newest window starts the surviving history: {:?}",
            t[0].kind
        );
        assert!(matches!(&t[19].kind, EntryKind::Assistant(s) if s == "restored 119"));
    }

    /// Prepending older history into a sub-agent pane keeps the total capped
    /// and the newest entries in order (the newest older entries ahead of the
    /// tail that was already there).
    #[test]
    fn prepending_older_history_to_a_sub_agent_pane_keeps_the_newest_entries() {
        let live = live_with(&[1]);
        let mut panes = PaneSet::new();
        panes.set_scrollback(12);
        panes.sync(&live);
        let pane = panes.pane_mut(PaneId(1)).expect("sub-agent pane");
        for i in 0..4 {
            pane.append_transcript(Entry::assistant(format!("tail {i:02}")));
        }
        let older: Vec<Entry> = (0..30)
            .map(|i| Entry::assistant(format!("older {i:02}")))
            .collect();
        pane.prepend_transcript(older);
        let texts: Vec<String> = pane
            .transcript()
            .iter()
            .map(|e| match &e.kind {
                EntryKind::Assistant(s) => s.clone(),
                other => panic!("unexpected entry {other:?}"),
            })
            .collect();
        let mut expected: Vec<String> = (22..30).map(|i| format!("older {i:02}")).collect();
        expected.extend((0..4).map(|i| format!("tail {i:02}")));
        assert_eq!(texts, expected);

        // A bulk prepend drops to the cap and releases the overshoot storage
        // instead of retaining the whole batch's capacity.
        let bulk: Vec<Entry> = (0..1_000)
            .map(|i| Entry::assistant(format!("bulk {i:04}")))
            .collect();
        pane.prepend_transcript(bulk);
        assert_eq!(pane.transcript().len(), 12);
        assert!(
            pane.transcript().capacity() <= 64,
            "the drained storage is released, not retained: capacity {}",
            pane.transcript().capacity()
        );
        assert!(matches!(&pane.transcript()[0].kind, EntryKind::Assistant(s) if s == "older 22"));
        assert!(matches!(&pane.transcript()[11].kind, EntryKind::Assistant(s) if s == "tail 03"));
    }

    /// Eviction is reported to the frontend once per eviction, so it can drop
    /// index-keyed view state; appending within the cap reports nothing.
    #[test]
    fn a_pane_reports_its_transcript_eviction_once() {
        let live = live_with(&[1]);
        let mut panes = PaneSet::new();
        panes.set_scrollback(4);
        panes.sync(&live);
        let pane = panes.pane_mut(PaneId(1)).expect("sub-agent pane");
        for i in 0..4 {
            pane.append_transcript(Entry::assistant(format!("entry {i}")));
        }
        assert!(
            panes.take_transcript_evictions().is_empty(),
            "appending up to the cap reports no eviction"
        );

        panes
            .pane_mut(PaneId(1))
            .expect("sub-agent pane")
            .append_transcript(Entry::assistant("entry 4".to_string()));
        assert_eq!(
            panes.take_transcript_evictions(),
            vec![PaneId(1)],
            "evicting past the cap reports the pane"
        );
        assert!(
            panes.take_transcript_evictions().is_empty(),
            "the eviction is reported once"
        );
    }
}
