//! A turn on an agent: its start and end, the one driver that runs it, and the
//! guard that marks the agent idle on every exit.

use std::sync::atomic::{
    AtomicU64,
    Ordering,
};

use futures_util::FutureExt;
use tokio::task::JoinHandle;

#[cfg(doc)]
use super::MAIN_KEY;
use super::record::close_reasoning_stream;
use super::tap::notify;
use super::{
    AgentEntry,
    AgentRegistry,
};
use crate::TurnFailure;
use hrdr_transcript::ERROR_NOTICE_MARKER;

/// The number of the last turn begun, in any registry: a resume into jail replaces
/// the registry, and a turn of the old one must not pass for one of the new.
static LAST_TURN: AtomicU64 = AtomicU64::new(0);

/// How a turn ended, for whoever asked for it.
#[derive(Debug, Default)]
pub struct TurnOutcome {
    /// What went wrong, rendered for the user. `None` when the turn completed.
    pub error: Option<String>,
    /// What has to change before the turn can succeed, when `error` is set.
    pub failure: TurnFailure,
    /// The turn **panicked** rather than failing cleanly. A frontend that shares
    /// the terminal with the panic hook needs to know: the hook has already left
    /// the alt screen, so the display must be restored before drawing again.
    pub panicked: bool,
    /// Which turn this was: [`AgentRegistry::turn_generation`] names another once
    /// a later turn has taken the agent over.
    pub generation: u64,
}

/// Best-effort text of a caught panic payload, for turning a crashed turn into a
/// reported error instead of a hung spinner.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Marks a sub-agent idle on **every** exit path — including task cancellation,
/// where the code after `run(...).await` simply never executes.
///
/// Without this, a cancelled turn (`/new`, Esc, quit) leaves its sub-agents stuck
/// at `running: true, done: false`: never `disposable()`, so retained forever,
/// each still holding an `Agent` — and shown to the user as a live pane they can
/// "steer", with nothing on the other end.
pub struct RunGuard {
    live: AgentRegistry,
    key: u64,
    /// The generation this guard's turn owns. See [`AgentRegistry::turn_generation`].
    generation: u64,
}

impl RunGuard {
    pub fn new(live: AgentRegistry, key: u64, generation: u64) -> Self {
        Self {
            live,
            key,
            generation,
        }
    }

    /// Start the next turn of the run this guard covers — a steer landed, so the
    /// agent keeps going — and take ownership of it. Starting it any other way
    /// would leave the guard holding the previous turn's generation, and an
    /// abort during the continuation would then skip the cleanup it exists for.
    pub fn begin_next_turn(&mut self) {
        self.generation = self.live.begin_turn(self.key);
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        // A cancelled turn's guard can run long after `abort()`, by which point
        // a replacement turn may already own the agent. Only the turn that still
        // owns it may declare it finished.
        self.live.with(|entries| {
            let Some(e) = entries.iter_mut().find(|e| e.key == self.key) else {
                return;
            };
            if self.live.turn_generation(self.key) != self.generation {
                return;
            }
            e.running = false;
            e.done = true;
            e.peer_access = false;
            // Stop its clock too, or a cancelled agent's loader spins forever.
            e.turn.end();
        });
    }
}

/// Outcome of [`AgentRegistry::submit_and_reserve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitReservation {
    /// The agent was idle; the caller now owns the reserved turn
    /// `generation` and must launch the turn task with it (a [`RunGuard`]
    /// carrying that generation owns the agent's cleanup on every exit). If
    /// launch fails, clear the reservation with [`AgentRegistry::end_turn`].
    Reserved { generation: u64 },
    /// The agent was already busy (running, compacting, or holding queued
    /// commands); the message was queued in its mailbox for the running
    /// turn or next drain.
    Queued,
}

/// Mark `e` running and start its clock, clearing every open tool call.
///
/// Caller holds the entries lock and has already recorded the turn's
/// generation in [`AgentRegistry::turns`].
fn open_turn_state(e: &mut AgentEntry) {
    e.running = true;
    e.turn.begin();
    // Nothing is in flight at the start of a turn. Said here because the
    // one path that can leave a call open — a turn aborted mid-tool, where
    // the future is simply dropped and no `ToolEnd` is ever emitted — has
    // no handler to clear it, so without this the ids accumulate and the
    // NEXT crash would close a call from a turn that is long over,
    // stamping it with the wrong turn's reason.
    e.events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear_open_tools();
}

/// End an entry's turn: stop its clock, close its reasoning stream and flush
/// its transcript. Returns the events released by closing the reason stream so
/// the caller can notify the event tap outside the entries lock.
fn end_turn_on_entry(e: &mut AgentEntry) -> Vec<crate::StampedEvent> {
    e.running = false;
    e.turn.end();
    // An interrupted turn can stop mid-thought, with nothing left to
    // close the stream.
    let released = close_reasoning_stream(e);
    // The turn's last delta may still be buffered in the transcript
    // writer, and the next event on this agent could be minutes away (or
    // never). An idle agent's on-disk record must be its whole record:
    // this is what a resume folds back, and what a crash leaves behind.
    if let Some(ts) = &e.transcript {
        ts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flush();
    }
    released
}

impl AgentRegistry {
    /// The generation of the turn that currently owns agent `key`, or that owned
    /// it last. 0 before its first.
    pub fn turn_generation(&self, key: u64) -> u64 {
        let g = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        g.get(&key).copied().unwrap_or(0)
    }

    /// Allocate the next process-wide turn generation and record it for `key`.
    ///
    /// Callers hold either the entries lock (when opening a turn there) or
    /// neither lock. Never held across an entries lock: the registry's only
    /// nested order is entries -> turns.
    fn next_turn_generation(&self, key: u64) -> u64 {
        let mut g = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        // Under the lock, so an agent's numbers only rise.
        let generation = LAST_TURN.fetch_add(1, Ordering::Relaxed) + 1;
        g.insert(key, generation);
        generation
    }

    /// Open a turn on `e` under the entries lock.
    fn open_turn_locked(&self, e: &mut AgentEntry) -> u64 {
        let generation = self.next_turn_generation(e.key);
        open_turn_state(e);
        generation
    }

    /// A turn is starting on agent `key`: start its clock.
    /// Returns the generation this turn owns — see `Self::turn_generation` — or
    /// `0` when `key` names no agent. Callers that only want the state change (a
    /// frontend faking a turn, a test) can drop it.
    pub fn begin_turn(&self, key: u64) -> u64 {
        self.with(|entries| {
            let Some(e) = entries.iter_mut().find(|e| e.key == key) else {
                return 0;
            };
            self.open_turn_locked(e)
        })
    }

    /// Queue `envelope` for agent `key` and atomically reserve its next turn
    /// when the agent is idle: one entries lock both enqueues the message and
    /// opens the turn, so concurrent callers yield exactly one
    /// [`SubmitReservation::Reserved`].
    ///
    /// # Errors
    ///
    /// [`crate::InputRefused::TooLarge`] when `envelope` alone exceeds the
    /// whole queue budget, [`crate::InputRefused::Unavailable`] when `key`
    /// names no agent or its mailbox is closed, and
    /// [`crate::InputRefused::QueueFull`] when the mailbox is at one of its
    /// bounds.
    pub fn submit_and_reserve(
        &self,
        key: u64,
        envelope: crate::Envelope,
    ) -> Result<SubmitReservation, crate::InputRefused> {
        let bytes = envelope.len_bytes();
        if bytes > crate::seam::MAX_INBOX_BYTES {
            return Err(crate::InputRefused::TooLarge { bytes });
        }
        self.with(|entries| {
            let entry = entries
                .iter_mut()
                .find(|e| e.key == key)
                .ok_or(crate::InputRefused::Unavailable)?;
            let waits = entry.running || entry.compacting || entry.mailbox.held_commands() > 0;
            let status = entry.mailbox.send_in_order(envelope);
            match status {
                crate::messaging::SendStatus::Accepted if waits => Ok(SubmitReservation::Queued),
                crate::messaging::SendStatus::Accepted => Ok(SubmitReservation::Reserved {
                    generation: self.open_turn_locked(entry),
                }),
                crate::messaging::SendStatus::QueueFull => Err(crate::InputRefused::QueueFull),
                // A mailbox answers nothing else but `Unavailable`, once closed.
                _ => Err(crate::InputRefused::Unavailable),
            }
        })
    }

    /// Atomically reserve a turn for `key` when it is idle, even with a queued
    /// command held: an explicit frontend launch starts a turn for queued input
    /// ahead of the command, matching [`crate::InputQueue::take_due`], which
    /// reports queued input before it takes a held command. `None` when `key`
    /// names no agent, a turn is already running or the context is compacting.
    pub fn reserve_launch_turn(&self, key: u64) -> Option<u64> {
        self.with(|entries| {
            let entry = entries.iter_mut().find(|e| e.key == key)?;
            if entry.running || entry.compacting {
                return None;
            }
            Some(self.open_turn_locked(entry))
        })
    }

    /// Atomically reserve the next turn for `key` when it is idle and has a
    /// deliverable queued message waiting, returning the generation the new
    /// turn owns.
    ///
    /// A message submitted while the last round of a turn is in flight stays in
    /// the mailbox once that turn ends; the host calls this on the turn's exit
    /// so the queued input opens a follow-up turn instead of being stranded.
    /// `None` when `key` names no agent, a turn is already running or compacting,
    /// a queued command holds the queue, or the mailbox has nothing a turn would
    /// drain (a peer-control envelope alone is not deliverable input).
    pub fn reserve_queued_turn(&self, key: u64) -> Option<u64> {
        self.with(|entries| {
            let entry = entries.iter_mut().find(|e| e.key == key)?;
            let busy = entry.running || entry.compacting || entry.mailbox.held_commands() > 0;
            let deliverable = entry
                .mailbox
                .snapshot()
                .iter()
                .any(|envelope| !envelope.is_peer_control());
            if busy || !deliverable {
                return None;
            }
            Some(self.open_turn_locked(entry))
        })
    }

    /// Atomically reserve an opener-less turn for `key` when it is idle,
    /// returning the generation the new turn owns. The host uses it to run a
    /// turn that folds an owed background report with nothing in the mailbox.
    /// `None` when `key` names no agent, a turn is already running or
    /// compacting, or a queued command holds the queue.
    pub fn reserve_idle_turn(&self, key: u64) -> Option<u64> {
        self.with(|entries| {
            let entry = entries.iter_mut().find(|e| e.key == key)?;
            let busy = entry.running || entry.compacting || entry.mailbox.held_commands() > 0;
            if busy {
                return None;
            }
            Some(self.open_turn_locked(entry))
        })
    }

    /// Agent `key`'s turn is over: stop its clock and mark it idle.
    ///
    /// Closing the reasoning stream releases any asides held behind it; those
    /// are passed to the event tap outside the entries lock, in order, since
    /// they were recorded while the stream was open and never notified then.
    pub fn end_turn(&self, key: u64) {
        let (released, tap) = self.with(|entries| {
            let Some(e) = entries.iter_mut().find(|e| e.key == key) else {
                return (Vec::new(), None);
            };
            (end_turn_on_entry(e), self.event_tap())
        });
        for ev in &released {
            notify(tap.as_ref(), key, ev);
        }
    }

    /// End `key`'s turn only when `generation` still owns it, returning whether
    /// it ended.
    ///
    /// A cancelled turn's cleanup runs late, after a replacement may have
    /// opened the next turn; the older generation must not end its successor.
    pub fn end_turn_for_generation(&self, key: u64, generation: u64) -> bool {
        let (ended, released, tap) = self.with(|entries| {
            let Some(e) = entries.iter_mut().find(|e| e.key == key) else {
                return (false, Vec::new(), None);
            };
            if self.turn_generation(key) != generation {
                return (false, Vec::new(), None);
            }
            (true, end_turn_on_entry(e), self.event_tap())
        });
        for ev in &released {
            notify(tap.as_ref(), key, ev);
        }
        ended
    }

    /// Whether agent `key` has a turn in flight.
    pub fn is_running(&self, key: u64) -> bool {
        self.with(|v| v.iter().any(|e| e.key == key && e.running))
    }

    /// Whether an entry is active: running a turn, or a retained sub-agent with
    /// a queued steer waiting for its lingering worker to wake.
    fn is_active_subagent(e: &AgentEntry) -> bool {
        e.running || (e.retention.linger.is_some() && !e.mailbox.is_empty())
    }

    /// Whether any background sub-agent is currently active: either a turn is
    /// in flight (`running == true`) or a settled, retained sub-agent has a
    /// queued steer waiting for its worker to wake and reopen
    /// (`retention.linger.is_some() && !mailbox.is_empty()`).
    ///
    /// Ignores the session's own agent ([`MAIN_KEY`], whose `bg_id` is `None`)
    /// and idle retained sub-agents waiting for a follow-up prompt with an
    /// empty mailbox.
    pub fn has_running_subagent(&self) -> bool {
        self.with(|v| {
            v.iter()
                .any(|e| e.bg_id.is_some() && Self::is_active_subagent(e))
        })
    }

    /// Every background sub-agent counted by [`Self::has_running_subagent`], as
    /// `(key, bg_id, label)` — the registry entry key, the `task#N` id the model
    /// sees, and the entry's display label. Both share `is_active_subagent`,
    /// kept beside them so the two do not drift.
    pub fn running_subagents(&self) -> Vec<(u64, u64, String)> {
        self.with(|v| {
            v.iter()
                .filter_map(|e| {
                    let bg_id = e.bg_id?;
                    Self::is_active_subagent(e).then(|| (e.key, bg_id, e.label.clone()))
                })
                .collect()
        })
    }

    /// Whether agent `key` is summarizing its own context.
    pub fn is_compacting(&self, key: u64) -> bool {
        self.with(|v| v.iter().any(|e| e.key == key && e.compacting))
    }

    /// A snapshot of `key`'s turn clock, for the frontend showing that agent.
    pub fn turn(&self, key: u64) -> Option<crate::TurnStats> {
        self.with(|v| v.iter().find(|e| e.key == key).map(|e| e.turn))
    }

    /// **Run a turn on agent `key`.** The one turn driver: whatever asked for the
    /// turn — a delegated run, a user's message in any frontend, a steer that
    /// arrived while the agent was idle — the turn itself happens here.
    ///
    /// What the caller supplies is how to *surface* the turn, never how to run it:
    ///
    /// * `on_event` sees each event after it has been recorded. A frontend uses it
    ///   to wake itself; nothing needs to be folded there, because the event is
    ///   already in the agent's own record ([`Self::record`]) and a pane is built
    ///   by replaying that.
    /// * `on_done` runs once, after the turn settles, with what went wrong (if
    ///   anything). Async, so a frontend can flush its own queue before it reports
    ///   the turn finished.
    ///
    /// Returns the task handle, so a caller that offers cancellation can abort the
    /// turn — for **any** agent, not only the session's.
    ///
    /// `None` if `key` names no agent (released, or never registered).
    pub fn start_turn<F, D, Fut>(&self, key: u64, on_event: F, on_done: D) -> Option<JoinHandle<()>>
    where
        F: FnMut(crate::StampedEvent) + Send + 'static,
        D: FnOnce(TurnOutcome) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (agent, mailbox) = self.handle(key)?;
        let stamp = self.stamp_source(key)?;
        // The turn clock belongs to the agent whose turn it is, so a frontend
        // showing that agent shows its loader.
        let generation = self.begin_turn(key);
        let live = self.clone();
        let handle = tokio::spawn(async move {
            // The guard marks the agent idle again on every exit — including
            // cancellation, where nothing after the await below would run. It
            // carries this turn's generation so an aborted predecessor, whose
            // guard may not run until after this turn started, cannot mark the
            // agent idle out from under it.
            let _guard = RunGuard::new(live.clone(), key, generation);
            // A handle kept out of the event closure below, which takes `live` by
            // value: the failure path still needs the registry once the turn is
            // over.
            let crashed = live.clone();
            let mut on_event = on_event;
            // Recorded on the agent's own entry rather than by whoever is watching:
            // what a turn did and what it spent are facts about the agent, not
            // about the fact that someone happened to be looking at it.
            let mut on_event = move |ev: crate::StampedEvent| {
                let ev = live.record(key, ev);
                on_event(ev);
            };
            // A tool that panics unwinds this task. Guarded, so a crash becomes a
            // finished turn carrying an error instead of an agent stuck `running`
            // forever behind a spinner that never stops. (Cancellation aborts the
            // task, dropping the future — `catch_unwind` does not intercept that,
            // and the guard above is what ends the turn on that path.)
            let run = async {
                let mut a = agent.lock().await;
                let result = a.run(mailbox, &mut on_event).await;
                result.map_err(|e| {
                    // An ACP agent keeps the conversation itself: sending the last
                    // message again could say it twice.
                    let failure = if a.resolved.acp().is_some() {
                        TurnFailure::Other
                    } else {
                        TurnFailure::of(&e)
                    };
                    (failure, e)
                })
            };
            let outcome = match std::panic::AssertUnwindSafe(run).catch_unwind().await {
                Ok(Ok(())) => TurnOutcome {
                    generation,
                    ..TurnOutcome::default()
                },
                Ok(Err((failure, e))) => TurnOutcome {
                    error: Some(format!("{e:#}")),
                    failure,
                    panicked: false,
                    generation,
                },
                Err(payload) => TurnOutcome {
                    error: Some(format!("turn crashed: {}", panic_message(&*payload))),
                    failure: TurnFailure::Other,
                    panicked: true,
                    generation,
                },
            };
            if let Some(error) = &outcome.error {
                // A panicking tool unwinds the turn between its `ToolStart` and the
                // `ToolEnd` that finishing it would have emitted, so the call is
                // left open on every frontend — a spinner that runs forever, on a
                // tool that died with the turn. Close what is open before saying
                // the turn is over, so the crash lands on the call that caused it
                // rather than beside it. Run for a clean error too: nothing on that
                // path leaves a call open today, and if something ever does the
                // repair is the same one — it costs a lock and an empty vector
                // when there is nothing in flight.
                for ev in crashed.open_tool_ends(key, error) {
                    on_event(ev);
                }
                on_event(stamp.stamp(crate::AgentEvent::Notice(format!(
                    "{ERROR_NOTICE_MARKER}{error}"
                ))));
                // `run` only emits `TurnDone` on success; whoever is watching still
                // needs to know the turn is over.
                on_event(stamp.stamp(crate::AgentEvent::TurnDone));
            }
            on_done(outcome).await;
        });
        Some(handle)
    }
}
