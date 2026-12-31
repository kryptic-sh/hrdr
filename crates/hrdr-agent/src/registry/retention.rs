//! How long finished delegated runs and background commands' rows are kept: the
//! windows, the wait for one more prompt, and the release or prune of a run.

use std::sync::Arc;

use super::AgentRegistry;
#[cfg(doc)]
use super::{
    MAIN_KEY,
    PromptDelivery,
    RunGuard,
};

/// Why a finished run has nothing left to steer — what a
/// [`PromptDelivery::Declined`] turned out to be, read back off the entry so the
/// message can say which end the run had.
///
/// The ways it can end are not the same thing to say: a window that closed
/// released a wait that had been there and can be quoted, while a run with
/// nothing waiting behind it left no wait to release, so naming a window for it
/// describes a wait the run never had. Neither is the never-release sentinel,
/// which closes nothing and has no window to quote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclineReason {
    /// Nothing was left behind the entry to take the prompt: its turn failed, a
    /// cancel took the wait it had, or it never settled at all. None of those
    /// released it by time, so no window is named.
    NothingWaiting,
    /// Its wait ran out: the settle is past the window that wait armed, quoted
    /// here as the message should name it — the window the run was actually
    /// held for, which a config reload since need not agree with.
    WindowClosed(String),
    /// The never-release sentinel was in force: no window to be inside or past,
    /// and none to quote.
    NoWindow,
}

/// What [`AgentRegistry::release`] decided for a delegated run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseOutcome {
    /// The settled run was dropped from the registry (its `Agent`, mailbox,
    /// transcript handle, and retention bookkeeping are gone; the transcript
    /// file on disk and session cost totals remain untouched).
    Released,
    /// The run is still active — a turn is in flight, the run has not settled,
    /// or a queued steer is waking its retained worker — so releasing it would
    /// drop work in flight.
    Running,
    /// The run has settled, but its report has not been delivered to its parent
    /// yet, so releasing it would throw away the answer the parent is waiting
    /// for.
    ReportOwed,
    /// No background sub-agent entry with this key exists (already gone,
    /// [`MAIN_KEY`], restored history, or not a background sub-agent).
    NotFound,
}

/// What [`AgentRegistry::continue_or_finish`] decided for a turn that just
/// ended.
pub enum TurnEnd {
    /// Another message is already queued: run it as the next turn.
    Continue,
    /// Nothing queued. The agent is idle, still addressable for its retention
    /// window; the `Notify` fires when [`AgentRegistry::send_prompt`] accepts a
    /// further prompt, which [`AgentRegistry::await_steer`] waits on.
    Retained(Arc<tokio::sync::Notify>),
    /// The entry was released while the turn ran.
    Gone,
}

/// What a finished delegated run keeps so it stays addressable: when it settled,
/// and — while its own task is still waiting — the handle that wakes that wait.
///
/// Default is "not a finished run": no time, no wait. A run stamps
/// [`Retention::finished_at`] the moment its report is published, so the window
/// starts from the settle rather than from the first prune after it.
#[derive(Clone, Default)]
pub struct Retention {
    /// When the run last settled or was cancelled. `None` while it runs.
    pub finished_at: Option<std::time::SystemTime>,
    /// The run was cancelled while a stretch was still running **and** no report
    /// was owed to the parent, so the report that stretch would have produced was
    /// discarded and none is coming. Set only for that case — a cancel that finds
    /// a report still owed leaves it `false`, since that report stays deliverable —
    /// which is what lets `session_message` tell a discarded run from one that finished,
    /// since the background row is pruned before this entry is.
    pub cancelled: bool,
    /// Set while the run's own task waits for one more prompt inside the window
    /// ([`AgentRegistry::await_steer`]). [`AgentRegistry::send_prompt`] accepts an
    /// idle agent **only** when this is `Some`, and fires it; an entry that is
    /// finished without one — its turn failed, or it was cancelled, released, or
    /// past its window — has nothing behind it to run a turn.
    pub linger: Option<Arc<tokio::sync::Notify>>,
    /// The retention window that wait armed, recorded as it armed it
    /// ([`AgentRegistry::await_steer`]). A refused prompt reads the boundary the
    /// wait actually ran to, rather than a config a reload has moved since — the
    /// window in force is set at the settle and the wait keeps it. `None` for a
    /// run that settled with no wait behind it (a failed turn), and while it runs.
    pub armed_window: Option<std::time::Duration>,
}

impl AgentRegistry {
    /// How long a finished delegated run stays addressable.
    pub fn retention_window(&self) -> std::time::Duration {
        *self
            .retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Move the retention window away from the configured default.
    ///
    /// [`Agent::new`](crate::Agent::new) sets it from
    /// [`crate::AgentConfig::subagent_retention_window`], and the frontend re-resolves it
    /// on a config reload for what comes next: a run that settles afterwards, and
    /// which transcripts the sweep is told to keep. A wait already inside
    /// [`Self::await_steer`] keeps the window it read when it started, and a
    /// refusal quotes that armed window rather than this one — what a refusal
    /// reads from here is only whether the session is the never-release sentinel,
    /// for an entry that armed no wait at all ([`Self::decline_reason`]). Public
    /// for tests too, which need to reach an expiry without waiting the shipped
    /// window out.
    pub fn set_retention_window(&self, window: std::time::Duration) {
        *self
            .retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = window;
    }

    /// How long a finished background `shell` command keeps its row for
    /// `/background`.
    pub fn command_retention_window(&self) -> std::time::Duration {
        *self
            .command_retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Move the finished-command window away from the configured default.
    ///
    /// [`Agent::new`](crate::Agent::new) sets it from
    /// [`crate::AgentConfig::command_retention_window`], and the frontend re-resolves it
    /// on a config reload: the next `drain_background` prunes by the window the
    /// file now names, which is where the policy is read — the agent's
    /// `drain_background` holds no window of its own. Public for tests too, which
    /// need a short window without waiting one out.
    pub fn set_command_retention_window(&self, window: std::time::Duration) {
        *self
            .command_retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = window;
    }

    /// Why `key` has nothing left to steer, for the message a refused prompt
    /// (`PromptDelivery::Declined`) leaves behind. The end and, when a window
    /// closed it, the duration that message quotes are read off the entry — the
    /// window its own wait armed — so the two callers that word a refusal cannot
    /// name different ends or quote a different window for the same state. Only
    /// an entry that armed no wait reads the live window, and only to tell the
    /// never-release sentinel from an ordinary one.
    ///
    /// `None` when the key names no entry. Call it for a prompt that was
    /// refused; a run that still waits ([`Retention::linger`]) took the prompt
    /// instead.
    pub fn decline_reason(&self, key: u64) -> Option<DeclineReason> {
        let live = self.retention_window();
        let now = std::time::SystemTime::now();
        self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            // The window its wait armed, not whatever the config says by now: a
            // reload after the settle must not reclassify a wait that is already
            // over.
            let Some(window) = e.retention.armed_window else {
                // Nothing armed a wait, so no window can have released it: a
                // failed turn settles with no wait behind it, and the live window
                // must not type it — a reload that shortens the window would
                // otherwise turn that failed turn into a closed one. The
                // never-release sentinel still answers for itself.
                return Some(if live == std::time::Duration::MAX {
                    DeclineReason::NoWindow
                } else {
                    DeclineReason::NothingWaiting
                });
            };
            Some(if window == std::time::Duration::MAX {
                DeclineReason::NoWindow
            } else if e.retention.finished_at.is_none() {
                // Nothing settled here, so no window released it:
                // `retention_expired` reads a missing stamp as long expired.
                DeclineReason::NothingWaiting
            } else if crate::turn_state::retention_expired(e.retention.finished_at, now, window) {
                DeclineReason::WindowClosed(crate::turn_loop::format_duration(window))
            } else {
                DeclineReason::NothingWaiting
            })
        })
    }

    /// The transcript file stems (`<dir>/<stem>`, without a suffix) of every run
    /// this process still holds, so the retention sweep can leave them alone.
    ///
    /// A finished run's `End` frame is not final while the run can still be
    /// steered: a prompt inside the window runs another stretch, which appends to
    /// the same file. Compressing or purging it then unlinks the plaintext the
    /// writer still holds, and the stretch is lost. An entry is held while it is
    /// `running`, while its task waits ([`Retention::linger`]), or while its
    /// settle is still inside the live window; past that it is history the sweep
    /// owns.
    pub fn retained_transcript_stems(&self) -> std::collections::HashSet<std::path::PathBuf> {
        let window = self.retention_window();
        let now = std::time::SystemTime::now();
        self.with(|v| {
            v.iter()
                .filter(|e| {
                    e.bg_id.is_some()
                        && (e.running
                            || e.retention.linger.is_some()
                            || !crate::turn_state::retention_expired(
                                e.retention.finished_at,
                                now,
                                window,
                            ))
                })
                .filter_map(|e| {
                    Some(
                        e.transcript_dir
                            .as_ref()?
                            .dir()
                            .join(e.transcript_stem.as_ref()?.as_str()),
                    )
                })
                .collect()
        })
    }

    /// After a turn ends: if another message is already queued for `key`, keep the
    /// agent running (the next `run` drains it as the opening) and return
    /// `TurnEnd::Continue`; otherwise mark it idle (running = false, clock
    /// stopped, finished at now, owed a fresh report) and hand back the retention
    /// marker the run's task waits on — `TurnEnd::Retained`.
    ///
    /// It does NOT pop (a queue-driven `run` drains the opening itself), it only
    /// decides continue-vs-settle under the entry lock — so a steer arriving
    /// concurrently (via `send_prompt`, which takes the same lock) can neither be
    /// lost nor spin the loop. Both this and `send_prompt` lock the entry before
    /// its queue, so a prompt cannot be accepted after the worker decides it is
    /// finished.
    ///
    /// Marking the entry idle here, rather than in a second pass, is what makes the
    /// retention window exact: `send_prompt` accepts a finished agent only through
    /// the marker this stamps, and the same lock is what decides which of the two
    /// it is.
    ///
    /// A settle also stamps the run's persisted record
    /// ([`Self::finish_subagent_run`]) with the same time: the run waits out its
    /// retention window from here, and a process that exits during that wait
    /// must still leave a record saying when it settled, or a resume would read
    /// it as interrupted and give it a fresh window.
    pub fn continue_or_finish(&self, key: u64) -> TurnEnd {
        let (end, settled) = self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return (TurnEnd::Gone, None);
            };
            // Poison-free by construction: the mailbox recovers a poisoned lock.
            let has_more = !e.mailbox.is_empty();
            if has_more {
                return (TurnEnd::Continue, None);
            }
            e.running = false;
            e.turn.end();
            e.done = true;
            e.peer_access = false;
            // A settle always means a report for this row is about to be
            // published, so the entry is owed again. Without this a delivery from
            // an earlier stretch (the parent draining while the steered turn ran)
            // would leave it "delivered", and `AgentEntry::disposable` could prune
            // the pane whose fresh report nobody has read.
            e.delivered = false;
            let at = std::time::SystemTime::now();
            e.retention.finished_at = Some(at);
            let notify = Arc::clone(
                e.retention
                    .linger
                    .get_or_insert_with(|| Arc::new(tokio::sync::Notify::new())),
            );
            (TurnEnd::Retained(notify), e.bg_id.map(|id| (id, at)))
        });
        if let Some((id, at)) = settled {
            self.finish_subagent_run(id, at);
        }
        end
    }

    /// How much of `key`'s retention window is left, counted from the settle the
    /// entry stamped rather than from the moment a wait started.
    ///
    /// `None` when the entry is gone. A missing stamp is read as "now", so such a
    /// run still gets a full window; a stamp in the future (a clock that stepped
    /// back) is clamped to "now" for the same reason, instead of being read as a
    /// wait that already ran out. A window that runs past any representable
    /// settle-plus-window instant comes back whole — the config's never-release
    /// sentinel is one, and so is any window too long to add — and
    /// [`Self::await_steer`] arms no deadline for it.
    pub(super) fn retention_remaining(
        &self,
        key: u64,
        window: std::time::Duration,
    ) -> Option<std::time::Duration> {
        self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            let now = std::time::SystemTime::now();
            let at = e.retention.finished_at.map_or(now, |at| at.min(now));
            Some(match at.checked_add(window) {
                Some(end) => end.duration_since(now).unwrap_or_default(),
                None => window,
            })
        })
    }

    /// Wait for a prompt to land on settled agent `key` before `window` closes.
    ///
    /// `notify` is the marker [`Self::continue_or_finish`] handed back with
    /// `TurnEnd::Retained`; [`Self::send_prompt`] fires it, so a prompt arriving
    /// the instant before this starts waiting still wakes it. Returns `true` when a
    /// message is queued to run as the next turn, `false` when the window closed
    /// (the marker is dropped, so a later prompt is refused rather than queued into
    /// a task that is leaving) or the entry was released underneath it.
    ///
    /// A never-release window has no deadline: the wait ends only when a prompt
    /// lands (or the entry leaves), which is what "the run stays steerable until
    /// the process ends" means.
    pub async fn await_steer(
        &self,
        key: u64,
        notify: &tokio::sync::Notify,
        window: std::time::Duration,
    ) -> bool {
        // Record the window this wait runs to, so a refusal after it reads the
        // boundary the wait had rather than a config that moved in the meantime.
        self.update(key, |e| e.retention.armed_window = Some(window));
        // The window is counted from the settle the entry stamped — the same
        // boundary the prune's `disposable` reads — not from when this wait
        // started, so the prune and this wait cannot disagree about when the run
        // is over.
        let remaining = self.retention_remaining(key, window).unwrap_or_default();
        // No deadline for the never-release sentinel, and none for a finite window
        // no clock can reach: `checked_add` reports that before the addition
        // panics.
        let deadline = if remaining == std::time::Duration::MAX {
            None
        } else {
            tokio::time::Instant::now().checked_add(remaining)
        };
        loop {
            // Register interest BEFORE reading the queue: a `send_prompt` between
            // the two stores a permit in the `Notify`, and the select below then
            // resolves at once instead of missing it.
            let woken = notify.notified();
            tokio::pin!(woken);
            match self.retained_prompt(key) {
                // The entry is gone: nothing is waiting here any more.
                None => return false,
                Some(true) => return true,
                Some(false) => {}
            }
            match deadline {
                Some(deadline) => tokio::select! {
                    _ = &mut woken => {}
                    _ = tokio::time::sleep_until(deadline) => {
                        // Decided under the entry lock, exactly like the queue check
                        // above, so a prompt that lands in the same instant is run
                        // rather than reported as accepted into nothing.
                        return self.stop_retaining(key);
                    }
                },
                None => woken.await,
            }
        }
    }

    /// Whether a prompt is waiting on `key`'s queue; `None` when the entry is
    /// gone.
    fn retained_prompt(&self, key: u64) -> Option<bool> {
        self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            Some(!e.mailbox.is_empty())
        })
    }

    /// The retention window has closed: drop the marker so no further prompt is
    /// accepted, unless one is already queued (then it is this run's next turn —
    /// the marker is the caller's to clear with [`Self::reopen_retained`]).
    pub(super) fn stop_retaining(&self, key: u64) -> bool {
        self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return false;
            };
            let queued = !e.mailbox.is_empty();
            if !queued {
                e.retention.linger = None;
                e.peer_access = false;
            }
            queued
        })
    }

    /// Take a retained agent out of its wait and open it for another turn: the
    /// marker is consumed, the entry is running again, and it is owed a fresh
    /// result (a steered stretch is a new delivery, not a continuation of the one
    /// already handed over).
    ///
    /// `false` when the entry is gone or no longer retaining — the caller's task
    /// then exits instead of running a turn nobody asked for. The turn generation
    /// is bumped by the caller's [`RunGuard::begin_next_turn`], so this leaves the
    /// guard owning whatever it already owned until that call.
    pub fn reopen_retained(&self, key: u64) -> bool {
        let reopened = self.with(|v| {
            let e = v.iter_mut().find(|e| e.key == key)?;
            e.retention.linger.take()?;
            e.running = true;
            e.done = false;
            e.delivered = false;
            e.retention.finished_at = None;
            // The next settle arms its own window; this stretch is running.
            e.retention.armed_window = None;
            Some(e.bg_id)
        });
        let Some(bg_id) = reopened else {
            return false;
        };
        // The settle stamped the persisted record; the run is live again.
        if let Some(id) = bg_id {
            self.reopen_subagent_run(id);
        }
        true
    }

    /// Drop a settled, delivered background sub-agent from the registry on
    /// demand, ending its retention window immediately.
    ///
    /// Refuses a run that is still active (running, unsettled, or waking on a
    /// queued steer) with [`ReleaseOutcome::Running`], and refuses one whose
    /// report has not been delivered yet (`report_owed || !e.delivered`) with
    /// [`ReleaseOutcome::ReportOwed`]. Non-background entries (including
    /// [`MAIN_KEY`] and restored history) and unknown keys return
    /// [`ReleaseOutcome::NotFound`].
    ///
    /// On [`ReleaseOutcome::Released`], the entry (its `Agent`, mailbox,
    /// transcript handle, and retention bookkeeping) is dropped outside the
    /// entries lock, any lingering [`Self::await_steer`] wait is woken so its
    /// worker exits promptly, and the transcript file on disk, persisted run
    /// pointer, and session cost totals remain untouched. This method leaves the
    /// persisted run pointer alone; `agent_release` (`TaskReleaseTool`) then
    /// marks that record `released: true` via [`Self::mark_subagent_released`]
    /// so a resume skips it.
    pub fn release(&self, key: u64, report_owed: bool) -> ReleaseOutcome {
        let removed = self.with(|v| {
            let Some(pos) = v.iter().position(|e| e.key == key) else {
                return Err(ReleaseOutcome::NotFound);
            };
            let e = &v[pos];
            if e.owns_session() || e.bg_id.is_none() || e.is_view_only_restored() {
                return Err(ReleaseOutcome::NotFound);
            }
            if e.running || !e.done || (e.retention.linger.is_some() && !e.mailbox.is_empty()) {
                return Err(ReleaseOutcome::Running);
            }
            if report_owed || !e.delivered {
                return Err(ReleaseOutcome::ReportOwed);
            }
            Ok(v.remove(pos))
        });
        match removed {
            Ok(mut entry) => {
                entry.peer_access = false;
                if let Some(linger) = entry.retention.linger.take() {
                    linger.notify_one();
                }
                self.turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&key);
                drop(entry);
                ReleaseOutcome::Released
            }
            Err(outcome) => outcome,
        }
    }

    /// Drop every entry whose work is over and that nobody is reading: a **live**
    /// agent that is finished, delivered and unpinned, once its retention window
    /// (for a delegated run) has passed. Called by the agent at turn end, so a
    /// frontend that never pins cannot leak sub-agents.
    ///
    /// A row restored from a saved session is never dropped: it is history, not
    /// work (`AgentEntry::disposable`), and nothing re-registers it until the
    /// next adopt.
    pub fn prune(&self) {
        let window = self.retention_window();
        let pruned = self.with(|v| {
            let mut pruned = Vec::new();
            v.retain(|e| {
                if e.disposable(window) {
                    pruned.push(e.key);
                    false
                } else {
                    true
                }
            });
            pruned
        });
        let mut turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        for key in pruned {
            turns.remove(&key);
        }
    }
}
