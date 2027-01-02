//! The shared handle to an agent: its mutex plus the pending work the next
//! lock acquirer applies before handing the agent out.
//!
//! A resume swaps the session state and the transcript on the UI thread, but
//! the agent may be busy with something that holds its mutex (MCP server
//! connections at launch, a model switch confirming its identity). Skipping the
//! handover then leaves the screen showing one conversation and the agent
//! holding another. Instead the work is kept as one ordered queue beside the
//! mutex, and every holder — turn, compaction, save, model switch, clear —
//! takes it before using the agent. The UI thread never waits for the lock: it
//! queues and moves on.
//!
//! What belongs to a conversation (the handover, notes, a model switch) is
//! superseded by a newer resume and dies with it; `/new` clears the
//! conversation and its notes but keeps the picked model. What belongs to the
//! process (the working directory, a setting) stays in the user's order across
//! both. Asynchronous work that can hold the lock across an await (a model
//! switch waiting to confirm its identity, compact or probe) reads
//! [`AgentHandle::switch_generation`] — bumped by the same resume — and gives
//! up when it has moved.

use std::ops::{
    Deref,
    DerefMut,
};
use std::path::PathBuf;
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};

use tokio::sync::{
    Mutex as TokioMutex,
    MutexGuard,
};

use crate::delegation::BackgroundStop;
use crate::servers::Servers;
use crate::{
    Agent,
    Message,
    PersistedAcpSession,
};

/// A resume's handover to the agent: the pieces that must land together before
/// the agent is used for the resumed conversation.
#[derive(Default)]
pub struct AgentHandover {
    messages: Option<Vec<Message>>,
    acp_session: Option<Option<PersistedAcpSession>>,
    session_id: Option<String>,
    cwd: Option<PathBuf>,
    spend: Option<(f64, bool)>,
}

impl AgentHandover {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = Some(messages);
        self
    }

    pub fn with_acp_session(mut self, binding: Option<PersistedAcpSession>) -> Self {
        self.acp_session = Some(binding);
        self
    }

    pub fn with_session_id(mut self, id: String) -> Self {
        self.session_id = Some(id);
        self
    }

    pub fn with_cwd(mut self, cwd: PathBuf) -> Self {
        self.cwd = Some(cwd);
        self
    }

    /// Carry the resumed session's spent total and whether it is only a floor,
    /// so a queued clear ahead of this handover cannot zero what the resume
    /// seeded on the UI thread.
    pub fn with_spend(mut self, cost_usd: f64, cost_partial: bool) -> Self {
        self.spend = Some((cost_usd, cost_partial));
        self
    }

    fn apply(self, agent: &mut Agent, restore_spend: bool) {
        if let Some(messages) = self.messages {
            agent.set_messages(messages);
        }
        // `set_cwd` clears a pending ACP resume, so the binding is applied after
        // it; a handover carrying both must leave the binding in force.
        if let Some(cwd) = self.cwd {
            agent.set_cwd(cwd);
        }
        if let Some(binding) = self.acp_session {
            agent.set_acp_session_binding(binding);
        }
        if let Some(id) = self.session_id {
            agent.set_session_id(id);
        }
        // The resume already seeded the shared counter on the UI thread. A
        // queued `/new` clear that ran ahead of this handover zeroed it, so put
        // the resumed total back only in that case — never over a charge made
        // between the resume and the drain.
        if restore_spend && let Some((cost, partial)) = self.spend {
            agent.registry().seed_session_spend(cost, partial);
        }
    }
}

type Mutation = Box<dyn FnOnce(&mut Agent) + Send + 'static>;
type Report = Box<dyn FnOnce() + Send + 'static>;

/// One piece of pending work, in the order the user caused it.
enum PendingOp {
    /// `/new`: reset the conversation. Keeps its place ahead of a handover
    /// queued after it.
    Clear(Mutation),
    /// A resume's conversation handover. A newer one replaces it.
    Handover(AgentHandover),
    /// A working-directory change and the report it owes once applied. A newer
    /// cwd supersedes it, dropping the stale report with it.
    Cwd {
        target: PathBuf,
        report: Option<Report>,
    },
    /// A conversation-scoped mutation (a note, an ACP mode); superseded with
    /// the conversation it belonged to.
    Conversation(Mutation),
    /// A process-scoped mutation (temperature, a setting); kept in order across
    /// resumes and clears.
    Process(Mutation),
}

#[derive(Default)]
struct PendingState {
    ops: Vec<PendingOp>,
    /// Bumped whenever a resume or `/new` supersedes the conversation. An
    /// asynchronous mutation that held the lock across an await compares its
    /// captured generation against this before acting.
    generation: u64,
    /// Bumped by a resume only: `/new` keeps the picked model, so only a resume
    /// supersedes a model switch.
    switch_generation: u64,
    /// Set when a `/new` clear actually ran, consumed by the next handover that
    /// carries spend; reset when a resume seeds the counter. A clear that lands
    /// in an earlier drain than the handover must still restore the resumed spend.
    clear_ran: bool,
}

/// A shared agent handle. Clones share the same agent and pending queue, and
/// cloning is cheap — no caller needs to wrap it in another `Arc`.
#[derive(Clone)]
pub struct AgentHandle {
    inner: Arc<HandleInner>,
}

struct HandleInner {
    agent: TokioMutex<Agent>,
    pending: Mutex<PendingState>,
    /// The agent's confinement policy, kept beside the mutex so a frontend
    /// expanding a message's paths while a turn holds the lock still gets the
    /// real policy instead of an unconfined fallback. Updated whenever the
    /// agent's working directory rebuilds the policy (`set_cwd`, a handover).
    sandbox: Mutex<Arc<hrdr_tools::SandboxPolicy>>,
    /// The agent's current working directory, kept beside the mutex for the
    /// same reason as `sandbox`: a steer's `@file` mention can resolve against
    /// the agent's directory while a turn holds the lock.
    cwd: Mutex<PathBuf>,
    /// Kept beside the mutex too: a replaced agent's background work must stop
    /// at once, whatever holds the agent.
    background: BackgroundStop,
    /// And for the same reason, what the agent keeps running beside its turns.
    servers: Servers,
    /// [`Agent`]'s own language servers, never ones it borrows.
    lsp: Option<Arc<hrdr_tools::LspRegistry>>,
    /// The agent's canonical-event counter, cached beside the mutex so the
    /// registry entry and out-of-band producers share it without locking.
    stamp: Arc<crate::StampSource>,
    /// The live ACP session's quota source, shared with the agent so it can be
    /// read and refreshed without waiting for a running turn's lock.
    acp_quota: crate::acp::quota::AcpQuotaSlot,
    /// The agent's registered tool names, shared with the agent's `skill` tool so
    /// a frontend's picker, completion popup and `:name` expansion read the live
    /// tool set for the built-in skill gate without taking the agent lock.
    skill_tools: crate::skills::SharedToolNames,
    history_slot: crate::HistorySlot,
    /// Which state of the agent this is, no two alike in the process: see
    /// [`AgentHandle::version`].
    version: AtomicU64,
}

/// The next [`AgentHandle::version`], one counter for every agent.
fn next_version() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed) + 1
}

impl AgentHandle {
    pub fn new(agent: Agent) -> Self {
        let sandbox = agent.sandbox_policy();
        let cwd = agent.cwd();
        let background = agent.background_stop();
        let servers = agent.servers.clone();
        let lsp = agent.own_lsp.clone();
        let stamp = agent.stamp_source();
        let acp_quota = agent.acp_quota_slot();
        let skill_tools = agent.skill_tools();
        let history_slot = agent.history_slot();
        Self {
            inner: Arc::new(HandleInner {
                agent: TokioMutex::new(agent),
                pending: Mutex::new(PendingState::default()),
                sandbox: Mutex::new(sandbox),
                cwd: Mutex::new(cwd),
                background,
                servers,
                lsp,
                stamp,
                acp_quota,
                skill_tools,
                history_slot,
                version: AtomicU64::new(next_version()),
            }),
        }
    }

    /// Changes each time the agent is reached to be changed, and is never
    /// the same for two agents: equal values mean an unchanged agent. Read it
    /// with the agent locked. What the agent shares with others (its todos,
    /// goal and background list) changes without it.
    pub(crate) fn version(&self) -> u64 {
        self.inner.version.load(Ordering::Acquire)
    }

    fn touch(&self) {
        self.inner.version.store(next_version(), Ordering::Release);
    }

    /// The agent's live registered tool names, readable without taking the agent
    /// lock: a frontend's `/commands` picker, `:` completion popup and `:name`
    /// expansion apply the built-in skill gate
    /// ([`crate::retain_skills_for_tools`]) against these while a turn holds the
    /// lock.
    pub fn skill_tool_names(&self) -> Vec<String> {
        self.inner
            .skill_tools
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// [`Agent::history_slot`], without waiting for the agent's lock.
    pub fn history_slot(&self) -> crate::HistorySlot {
        self.inner.history_slot.clone()
    }

    /// The agent's canonical-event counter, readable without taking the agent
    /// lock so out-of-band records share its sequence.
    pub fn stamp_source(&self) -> Arc<crate::StampSource> {
        Arc::clone(&self.inner.stamp)
    }

    /// The agent's live ACP quota source, readable without taking the agent
    /// lock: a `quota/status_update` arriving mid-turn is visible at once and a
    /// `/usage` refresh still finds the busy pane's connection. `None` when no
    /// live ACP session is open.
    pub fn acp_quota(&self) -> Option<crate::acp::AcpQuota> {
        self.inner.acp_quota.get()
    }

    /// Stop every piece of background work of an agent that is being replaced
    /// or taken away, without waiting for its lock, and let nothing more be
    /// added to it.
    pub fn retire_background_work(&self) {
        self.inner.background.retire();
    }

    /// [`Agent::prune_stale_restored_runs`], without waiting for the agent's
    /// lock.
    pub fn prune_stale_restored_runs(&self, incoming: &[crate::PersistedSubagentRun]) {
        self.inner.background.prune_stale_restored_runs(incoming);
    }

    /// Retire the session's agent, which another one replaces: stop its
    /// background work, shut down its MCP servers, ACP agent and the language
    /// servers it started, and let none of these start again. The hooks run for
    /// a session or a turn's end (`session_start`, `session_end`, `turn_end`)
    /// stop too; `user_prompt` and tool hooks stop with the turn that runs
    /// them. Waits for nothing, the agent's lock included. The registry lets go
    /// of the agent, which is dropped with its last handle.
    pub fn retire(&self) {
        // First: what is starting up on the agent gives up at this.
        self.inner.acp_quota.clear();
        self.inner.servers.shut_down();
        if let Some(lsp) = &self.inner.lsp {
            lsp.shutdown();
        }
        self.retire_background_work();
        self.inner.background.registry.release_session_agent();
    }

    /// The agent's confinement policy, readable without taking the agent lock.
    pub fn sandbox_policy(&self) -> Arc<hrdr_tools::SandboxPolicy> {
        Arc::clone(
            &self
                .inner
                .sandbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// The agent's current working directory, readable without taking the
    /// agent lock so a message expanded during a running turn resolves against
    /// the agent's directory rather than the process cwd.
    pub fn cwd(&self) -> PathBuf {
        self.inner
            .cwd
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn pending_guard(&self) -> std::sync::MutexGuard<'_, PendingState> {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The conversation generation this handle is on: a value that changes
    /// whenever a resume or `/new` supersedes the conversation.
    pub fn conversation(&self) -> u64 {
        self.pending_guard().generation
    }

    /// Whether `generation` — read from [`Self::conversation`] when a mutation
    /// was requested — is still the current conversation.
    pub fn is_current_conversation(&self, generation: u64) -> bool {
        self.pending_guard().generation == generation
    }

    /// The generation a model switch belongs to: bumped by a resume only,
    /// since `/new` keeps the picked model.
    pub fn switch_generation(&self) -> u64 {
        self.pending_guard().switch_generation
    }

    /// Whether `generation` — read from [`Self::switch_generation`] when a
    /// switch was requested — is still the current one.
    pub fn is_current_switch(&self, generation: u64) -> bool {
        self.pending_guard().switch_generation == generation
    }

    /// The resume is about to seed the shared counter with its spend: a clear
    /// that ran before this point is accounted for by the seed that follows.
    pub fn note_spend_seeded(&self) {
        self.pending_guard().clear_ran = false;
    }

    /// Take the pending queue and apply it to `agent`, in order. The one place
    /// pending work runs, shared by every lock acquisition and the background
    /// drain.
    fn take_and_apply(agent: &mut Agent, pending: &Mutex<PendingState>) {
        let ops = {
            let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut pending.ops)
        };
        for op in ops {
            match op {
                PendingOp::Clear(op) => {
                    op(agent);
                    pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clear_ran = true;
                }
                PendingOp::Handover(handover) => {
                    let carries_spend = handover.spend.is_some();
                    let restore_spend = {
                        let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
                        let restore = pending.clear_ran && carries_spend;
                        if carries_spend {
                            pending.clear_ran = false;
                        }
                        restore
                    };
                    handover.apply(agent, restore_spend);
                }
                PendingOp::Cwd { target, report } => {
                    agent.set_cwd(target);
                    if let Some(report) = report {
                        report();
                    }
                }
                PendingOp::Conversation(op) | PendingOp::Process(op) => op(agent),
            }
        }
    }

    fn apply_pending(&self, agent: &mut Agent) {
        if !self.pending_guard().ops.is_empty() {
            self.touch();
        }
        Self::take_and_apply(agent, &self.inner.pending);
        *self
            .inner
            .cwd
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = agent.cwd();
        *self
            .inner
            .sandbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = agent.sandbox_policy();
    }

    /// Keep only what survives a conversation supersede: process-scoped ops stay
    /// in order, and a pending handover's cwd survives as a process change. A
    /// clear survives when `keep_clear` is set (a resume waits behind `/new`).
    fn supersede_conversation(ops: Vec<PendingOp>, keep_clear: bool) -> Vec<PendingOp> {
        let mut kept = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                PendingOp::Clear(clear) if keep_clear => kept.push(PendingOp::Clear(clear)),
                PendingOp::Clear(_) | PendingOp::Conversation(_) => {}
                PendingOp::Process(process) => kept.push(PendingOp::Process(process)),
                PendingOp::Cwd { target, report } => kept.push(PendingOp::Cwd { target, report }),
                PendingOp::Handover(mut handover) => {
                    if let Some(cwd) = handover.cwd.take() {
                        kept.push(PendingOp::Cwd {
                            target: cwd,
                            report: None,
                        });
                    }
                }
            }
        }
        kept
    }

    /// How many clones of this handle exist.
    pub(crate) fn holders(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    /// Whether work is queued for the next holder of the lock.
    pub(crate) fn has_pending(&self) -> bool {
        !self
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ops
            .is_empty()
    }

    /// Whether both handles are to one agent.
    #[cfg(test)]
    pub(crate) fn is_same_agent(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// A reference that does not keep the agent alive, for a test of that.
    #[cfg(test)]
    pub(crate) fn downgrade(&self) -> std::sync::Weak<impl Sized + use<>> {
        Arc::downgrade(&self.inner)
    }

    /// Lock the agent, applying any pending work first.
    pub async fn lock(&self) -> AgentGuard<'_> {
        let mut inner = self.inner.agent.lock().await;
        self.apply_pending(&mut inner);
        AgentGuard {
            inner,
            cwd: &self.inner.cwd,
            sandbox: &self.inner.sandbox,
            handle: self,
        }
    }

    /// Try to lock the agent without waiting. A successful lock still applies
    /// any pending work before returning the guard.
    pub fn try_lock(&self) -> Option<AgentGuard<'_>> {
        let mut inner = self.inner.agent.try_lock().ok()?;
        self.apply_pending(&mut inner);
        Some(AgentGuard {
            inner,
            cwd: &self.inner.cwd,
            sandbox: &self.inner.sandbox,
            handle: self,
        })
    }

    /// Hand a resumed session to the agent: apply it now when the lock is free,
    /// else keep it pending for whoever takes the lock next. A newer resume
    /// replaces an older pending handover and any conversation-scoped mutation;
    /// a pending clear stays ahead of it, and process-scoped work stays in order.
    pub fn hand_over(&self, handover: AgentHandover) {
        let carries_cwd = handover.cwd.is_some();
        // A resume supersedes the conversation whose live ACP quota would
        // otherwise stay readable until the handover lands.
        self.inner.acp_quota.clear();
        let mut pending = self.pending_guard();
        let ops = std::mem::take(&mut pending.ops);
        let mut kept = Self::supersede_conversation(ops, true);
        if carries_cwd {
            // The resume's own cwd is applied after everything the queue keeps;
            // an older pending `/cwd` (and the report it owes) is superseded.
            kept.retain(|op| !matches!(op, PendingOp::Cwd { .. }));
        }
        kept.push(PendingOp::Handover(handover));
        pending.ops = kept;
        pending.generation = pending.generation.wrapping_add(1);
        pending.switch_generation = pending.switch_generation.wrapping_add(1);
        self.finish_pending(pending);
    }

    /// Patch the pending handover — merging into one when it is queued — or
    /// apply it directly when the lock is free.
    fn patch_handover(&self, patch: impl FnOnce(&mut AgentHandover)) {
        let mut pending = self.pending_guard();
        if let Some(existing) = pending.ops.iter_mut().find_map(|op| match op {
            PendingOp::Handover(existing) => Some(existing),
            _ => None,
        }) {
            patch(existing);
        } else {
            let mut handover = AgentHandover::new();
            patch(&mut handover);
            pending.ops.push(PendingOp::Handover(handover));
        }
        self.finish_pending(pending);
    }

    /// Carry a durable session id to the agent: patched onto a queued handover
    /// (keeping a resume's other fields) or applied when the lock is free.
    pub fn patch_session_id(&self, id: String) {
        self.patch_handover(|handover| handover.session_id = Some(id));
    }

    /// `/new`: clear the agent now when the lock is free (discarding any older
    /// pending conversation work, keeping process work), else queue the clear
    /// after the process work already pending — a newer handover queued after
    /// it stays after it. Returns `Some(result)` when `clear` ran now, `None`
    /// when it was queued.
    pub fn clear_or_queue(
        &self,
        clear: impl FnOnce(&mut Agent) -> bool + Send + 'static,
        queued: impl FnOnce(&mut Agent) + Send + 'static,
    ) -> Option<bool> {
        // `/new` supersedes the conversation at once, even when the clear waits
        // behind a running turn: its live ACP quota must not linger.
        self.inner.acp_quota.clear();
        let mut pending = self.pending_guard();
        let ops = std::mem::take(&mut pending.ops);
        let mut kept = Self::supersede_conversation(ops, false);
        pending.generation = pending.generation.wrapping_add(1);
        if let Ok(mut inner) = self.inner.agent.try_lock() {
            pending.ops = kept;
            drop(pending);
            self.apply_pending(&mut inner);
            let result = clear(&mut inner);
            self.touch();
            self.pending_guard().clear_ran = true;
            return Some(result);
        }
        kept.push(PendingOp::Clear(Box::new(queued)));
        pending.ops = kept;
        self.finish_pending(pending);
        None
    }

    /// Queue a conversation-scoped mutation (a note, an ACP mode): it dies with
    /// the conversation when a resume or `/new` supersedes it. Applied now and
    /// returns `true` when the lock is free.
    pub fn mutate_conversation(&self, op: impl FnOnce(&mut Agent) + Send + 'static) -> bool {
        self.mutate(PendingOp::Conversation(Box::new(op)))
    }

    /// Queue a process-scoped mutation (a setting): it keeps the user's order
    /// across a resume or `/new`. Applied now and returns `true` when the lock
    /// is free.
    pub fn mutate_process(&self, op: impl FnOnce(&mut Agent) + Send + 'static) -> bool {
        self.mutate(PendingOp::Process(Box::new(op)))
    }

    /// Move the tools to `target` and report it once applied. A newer cwd
    /// supersedes an older queued one (and its report) since the last one wins.
    /// Applied now and returns `true` when the lock is free.
    pub fn mutate_cwd(&self, target: PathBuf, report: impl FnOnce() + Send + 'static) -> bool {
        let mut pending = self.pending_guard();
        pending
            .ops
            .retain(|op| !matches!(op, PendingOp::Cwd { .. }));
        pending.ops.push(PendingOp::Cwd {
            target,
            report: Some(Box::new(report)),
        });
        self.finish_pending(pending)
    }

    fn mutate(&self, op: PendingOp) -> bool {
        let mut pending = self.pending_guard();
        pending.ops.push(op);
        self.finish_pending(pending)
    }

    /// With `pending` filled in, apply the queue now under the agent lock when
    /// it is free; otherwise drop the guard and have a background task drain the
    /// queue once the lock is free. Returns whether it applied now.
    fn finish_pending(&self, pending: std::sync::MutexGuard<'_, PendingState>) -> bool {
        if let Ok(mut inner) = self.inner.agent.try_lock() {
            drop(pending);
            self.apply_pending(&mut inner);
            true
        } else {
            drop(pending);
            self.apply_pending_soon();
            false
        }
    }

    /// Make sure pending work lands as soon as the lock is released even if
    /// nothing else uses the agent — `/new` needs clearing. Any lock acquirer
    /// applies the same pending queue first, so this task racing another one
    /// is harmless.
    fn apply_pending_soon(&self) {
        if self.pending_guard().ops.is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let handle = self.clone();
        runtime.spawn(async move {
            let _agent = handle.lock().await;
        });
    }
}

/// A locked [`Agent`], with any pending work already applied.
pub struct AgentGuard<'a> {
    inner: MutexGuard<'a, Agent>,
    cwd: &'a Mutex<PathBuf>,
    sandbox: &'a Mutex<Arc<hrdr_tools::SandboxPolicy>>,
    handle: &'a AgentHandle,
}

impl AgentGuard<'_> {
    /// Change the agent's working directory, keeping the handle's lock-free cwd
    /// and sandbox policy copies in step with it.
    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.handle.touch();
        self.inner.set_cwd(cwd);
        *self.cwd.lock().unwrap_or_else(PoisonError::into_inner) = self.inner.cwd();
        *self.sandbox.lock().unwrap_or_else(PoisonError::into_inner) = self.inner.sandbox_policy();
    }
}

impl Deref for AgentGuard<'_> {
    type Target = Agent;

    fn deref(&self) -> &Agent {
        &self.inner
    }
}

impl DerefMut for AgentGuard<'_> {
    fn deref_mut(&mut self) -> &mut Agent {
        self.handle.touch();
        &mut self.inner
    }
}

impl Drop for AgentGuard<'_> {
    fn drop(&mut self) {
        *self.cwd.lock().unwrap_or_else(PoisonError::into_inner) = self.inner.cwd();
        *self.sandbox.lock().unwrap_or_else(PoisonError::into_inner) = self.inner.sandbox_policy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentConfig;

    /// A delegated agent borrows its parent's language servers, so retiring it
    /// must not reach them.
    #[test]
    fn a_handle_owns_only_the_language_servers_its_agent_started() {
        let dir = tempfile::tempdir().unwrap();
        let config = |lsp| AgentConfig {
            cwd: dir.path().to_path_buf(),
            lsp,
            ..AgentConfig::default()
        };
        let parent = Agent::new(config(crate::LspMode::On)).unwrap();
        let mut delegated = Agent::new(config(crate::LspMode::Off)).unwrap();
        delegated.ctx.lsp = parent.ctx.lsp.clone();

        assert!(AgentHandle::new(delegated).inner.lsp.is_none());
        assert!(AgentHandle::new(parent).inner.lsp.is_some());
    }

    fn handle() -> AgentHandle {
        AgentHandle::new(Agent::new(AgentConfig::default()).unwrap())
    }

    /// An agent on a custom ACP provider, with a second ACP provider and a
    /// native one to switch to.
    fn acp_test_agent() -> Agent {
        let mut cfg = AgentConfig {
            model: "acp-a://model-a".parse().expect("a model ref"),
            subagents: false,
            memory: false,
            ..AgentConfig::default()
        };
        cfg.providers.insert(
            "acp-a".to_string(),
            crate::ProviderConfig {
                kind: Some(crate::ProviderProtocol::Acp),
                command: Some("never-spawned".to_string()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "acp-b".to_string(),
            crate::ProviderConfig {
                kind: Some(crate::ProviderProtocol::Acp),
                command: Some("never-spawned".to_string()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "native-test".to_string(),
            crate::ProviderConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                remote: Some(false),
                ..Default::default()
            },
        );
        Agent::new(cfg).expect("construct ACP test agent")
    }

    /// A live ACP session over an in-memory transport, with its tier set.
    fn live_acp_session(name: &str) -> crate::acp::session::AcpSession {
        let (c2s_client, _c2s_server) = tokio::io::duplex(1024);
        let (_s2c_server, s2c_client) = tokio::io::duplex(1024);
        let client = Arc::new(crate::acp::AcpClient::from_io(
            tokio::io::BufReader::new(s2c_client),
            c2s_client,
        ));
        crate::acp::session::AcpSession {
            spec: crate::acp::AcpServerSpec {
                name: name.to_string(),
                command: "never-spawned".to_string(),
                args: Vec::new(),
                env: Default::default(),
                billing: crate::acp::AcpBilling::Subscription,
                billing_configured: true,
                reports_cost: true,
                auth_methods: Vec::new(),
            },
            cwd: std::env::current_dir().expect("cwd"),
            client,
            session_id: "sess-live".to_string(),
            model_id: None,
            modes: None,
            config_options: Vec::new(),
            models_advertised: false,
            tier: Some("Max".to_string()),
            available_commands: Vec::new(),
            auth_methods: Vec::new(),
            cost: Arc::new(Mutex::new(crate::acp::cost::AcpCostTracker::default())),
            reported_no_cost: false,
            reopenable: false,
            supports_image_prompt: true,
            _mcp_bridge: None,
        }
    }

    /// The handle exposes a live ACP session's quota while a turn holds the
    /// agent lock, and `/new` clears it at once even when queued behind that
    /// turn.
    #[tokio::test]
    async fn the_handle_quota_is_readable_mid_turn_and_new_clears_it() {
        let handle = AgentHandle::new(acp_test_agent());
        let mut guard = handle.lock().await;
        assert!(handle.acp_quota().is_none());
        guard.set_acp_session(Some(live_acp_session("acp-a")));
        let quota = handle
            .acp_quota()
            .expect("visible while the turn holds the agent lock");
        assert_eq!(quota.cached().tier.as_deref(), Some("Max"));

        assert!(
            handle
                .clear_or_queue(
                    |a| {
                        a.clear();
                        true
                    },
                    |a| a.clear(),
                )
                .is_none(),
            "the clear queues behind the held lock"
        );
        assert!(
            handle.acp_quota().is_none(),
            "/new clears the live ACP quota even while the turn is in flight"
        );
        drop(guard);
        let _ = handle.lock().await;
    }

    /// Switching from an ACP provider to another ACP server or to a native
    /// provider clears the live quota handle, as does a resume handover.
    #[tokio::test]
    async fn switching_away_from_an_acp_session_clears_the_quota_handle() {
        let handle = AgentHandle::new(acp_test_agent());

        {
            let mut guard = handle.lock().await;
            guard.set_acp_session(Some(live_acp_session("acp-a")));
            assert!(handle.acp_quota().is_some());
            guard
                .set_model_ref("acp-b://model-a".parse().expect("acp-b model"))
                .expect("switch to another ACP provider");
            assert!(
                handle.acp_quota().is_none(),
                "ACP A -> ACP B clears the old connection's quota"
            );
            guard.set_acp_session(Some(live_acp_session("acp-b")));
            guard
                .set_model_ref("native-test://model-a".parse().expect("native model"))
                .expect("switch to native");
            assert!(
                handle.acp_quota().is_none(),
                "ACP -> native clears the quota"
            );
        }

        {
            let mut guard = handle.lock().await;
            guard.set_acp_session(Some(live_acp_session("acp-a")));
            assert!(handle.acp_quota().is_some());
            handle.hand_over(AgentHandover::new().with_messages(vec![Message::user("resume")]));
            assert!(
                handle.acp_quota().is_none(),
                "a resume handover clears the previous session's quota at once"
            );
        }
    }

    /// The handle's cwd is readable while a turn holds the agent lock, so a
    /// steer does not fall back to the process cwd.
    #[tokio::test]
    async fn the_handle_cwd_is_readable_while_a_turn_holds_the_agent_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("agent-cwd");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = AgentConfig {
            cwd: root.clone(),
            ..AgentConfig::default()
        };
        let handle = AgentHandle::new(Agent::new(cfg).unwrap());
        let guard = handle.lock().await;
        assert_eq!(handle.cwd(), guard.cwd());
        assert!(
            handle.cwd().ends_with("agent-cwd"),
            "the handle reports the agent's cwd, not the process cwd: {:?}",
            handle.cwd()
        );
        assert_ne!(handle.cwd(), std::env::current_dir().unwrap());
        drop(guard);
    }

    /// `set_cwd` through a lock and a queued handover both keep the handle's
    /// lock-free cwd copy in step with the agent.
    #[tokio::test]
    async fn set_cwd_and_handover_keep_the_handle_cwd_in_sync() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let cfg = AgentConfig {
            cwd: first.clone(),
            ..AgentConfig::default()
        };
        let handle = AgentHandle::new(Agent::new(cfg).unwrap());
        let start = handle.cwd();

        {
            let mut guard = handle.lock().await;
            guard.set_cwd(second.clone());
            assert_eq!(
                handle.cwd(),
                guard.cwd(),
                "a locked set_cwd must update the handle cwd"
            );
            assert_ne!(guard.cwd(), start);
        }
        assert_eq!(handle.cwd(), second);

        let start_again = {
            let guard = handle.lock().await;
            guard.cwd()
        };
        {
            let _guard = handle.lock().await;
            handle.hand_over(AgentHandover::new().with_cwd(first.clone()));
        }
        let guard = handle.lock().await;
        assert_eq!(
            handle.cwd(),
            guard.cwd(),
            "a handover cwd must update the handle cwd"
        );
        assert_ne!(guard.cwd(), start_again);
    }

    /// A newer resume replaces an older handover and its cwd survives as a
    /// process change; a conversation note queued before it is superseded.
    #[tokio::test]
    async fn a_newer_handover_supersedes_conversation_work_and_keeps_the_cwd() {
        let handle = handle();
        let dir = tempfile::tempdir().unwrap();
        let guard = handle.lock().await;
        handle.mutate_conversation(|a| a.push_user_note("old note"));
        handle.hand_over(
            AgentHandover::new()
                .with_messages(vec![Message::user("resume a")])
                .with_cwd(dir.path().to_path_buf()),
        );
        handle.hand_over(AgentHandover::new().with_messages(vec![Message::user("resume b")]));
        drop(guard);

        let a = handle.lock().await;
        let contents: Vec<String> = a
            .messages_owned()
            .iter()
            .filter_map(|m| m.content.clone())
            .collect();
        assert!(
            contents.iter().any(|c| c == "resume b"),
            "the newest handover did not apply: {contents:?}"
        );
        assert!(
            !contents.iter().any(|c| c == "resume a" || c == "old note"),
            "superseded conversation work landed: {contents:?}"
        );
        assert_eq!(a.cwd(), dir.path(), "the older resume's cwd was dropped");
    }

    /// A queued clear stays ahead of a handover queued after it, and the
    /// handover's spend (with its partial flag) survives the clear.
    #[tokio::test]
    async fn a_clear_stays_ahead_of_a_newer_handover_and_its_spend_survives() {
        let handle = handle();
        let order = Arc::new(Mutex::new(Vec::new()));
        let guard = handle.lock().await;
        {
            let order = Arc::clone(&order);
            handle.clear_or_queue(
                |a| {
                    a.clear();
                    true
                },
                move |a| {
                    a.clear();
                    order.lock().unwrap().push("clear");
                },
            );
        }
        handle.hand_over(
            AgentHandover::new()
                .with_messages(vec![Message::user("resume b")])
                .with_session_id("resume-b-id".to_string())
                .with_spend(3.25, true),
        );
        drop(guard);

        let a = handle.lock().await;
        assert_eq!(*order.lock().unwrap(), vec!["clear"]);
        let contents: Vec<String> = a
            .messages_owned()
            .iter()
            .filter_map(|m| m.content.clone())
            .collect();
        assert!(contents.iter().any(|c| c == "resume b"), "{contents:?}");
        assert_eq!(a.session_id(), "resume-b-id");
        assert_eq!(a.session_cost(), 3.25);
        assert!(a.session_cost_partial());
    }

    /// A call charged between a resume (which seeds the spend on the UI thread
    /// and queues the handover) and the lock releasing keeps its spend: the
    /// handover must not put the earlier snapshot back over the shared counter.
    #[tokio::test]
    async fn a_charge_between_a_resume_and_its_handover_survives_the_handover() {
        let handle = handle();
        let registry = {
            let a = handle.lock().await;
            a.registry()
        };
        registry.seed_session_spend(3.25, true);
        let guard = handle.lock().await;
        handle.hand_over(
            AgentHandover::new()
                .with_messages(vec![Message::user("resume b")])
                .with_spend(3.25, true),
        );
        // What a background sub-agent (or any call) charges after the resume is
        // on screen and before the busy lock lets the handover land.
        registry.seed_session_spend(4.0, true);
        drop(guard);

        let a = handle.lock().await;
        assert_eq!(
            a.session_cost(),
            4.0,
            "the handover overwrote the charge made after the resume"
        );
    }

    /// `/new` while the lock is busy drops a queued conversation-scoped note:
    /// notes belong to the conversation the clear replaces.
    #[tokio::test]
    async fn a_new_clear_drops_a_pending_conversation_note() {
        let handle = handle();
        let guard = handle.lock().await;
        handle.mutate_conversation(|a| a.push_user_note("old note"));
        handle.clear_or_queue(
            |a| {
                a.clear();
                true
            },
            |a| a.clear(),
        );
        drop(guard);

        let a = handle.lock().await;
        assert!(
            !a.messages_owned()
                .iter()
                .any(|m| m.content.as_deref() == Some("old note")),
            "the cleared conversation kept its pending note: {:?}",
            a.messages_owned()
        );
    }

    /// `/new` queued while the lock is busy: the resume seeds the counter, the
    /// clear runs alone when the lock frees before the handover is queued, and
    /// the handover must restore the resumed spend instead of leaving zero.
    #[tokio::test]
    async fn a_clear_that_ran_before_the_handover_was_queued_still_restores_the_spend() {
        let handle = handle();
        let registry = {
            let a = handle.lock().await;
            a.registry()
        };
        let guard = handle.lock().await;
        assert!(
            handle
                .clear_or_queue(
                    |a| {
                        a.clear();
                        true
                    },
                    |a| a.clear(),
                )
                .is_none(),
            "the clear is queued behind the held lock"
        );
        // The resume seeds the shared counter while the clear is still pending.
        registry.seed_session_spend(3.25, true);
        drop(guard);

        // The lock frees before the resume queues its handover: the pending
        // clear drains alone and zeroes the counter.
        let a = handle.lock().await;
        assert_eq!(a.session_cost(), 0.0, "the clear ran and reset the counter");
        drop(a);

        handle.hand_over(
            AgentHandover::new()
                .with_messages(vec![Message::user("resume b")])
                .with_spend(3.25, true),
        );

        let a = handle.lock().await;
        assert_eq!(
            a.session_cost(),
            3.25,
            "the handover did not restore the resumed spend after an earlier clear"
        );
        assert!(a.session_cost_partial());
    }

    /// Without a supersede, conversation and process mutations drain in the
    /// order they were queued.
    #[tokio::test]
    async fn queued_mutations_drain_in_order() {
        let handle = handle();
        let order = Arc::new(Mutex::new(Vec::new()));
        let guard = handle.lock().await;
        for tag in ["note", "cwd", "note2"] {
            let order = Arc::clone(&order);
            let op = move |_a: &mut Agent| order.lock().unwrap().push(tag);
            if tag == "cwd" {
                handle.mutate_process(op);
            } else {
                handle.mutate_conversation(op);
            }
        }
        drop(guard);
        let _a = handle.lock().await;
        assert_eq!(*order.lock().unwrap(), vec!["note", "cwd", "note2"]);
    }
}
