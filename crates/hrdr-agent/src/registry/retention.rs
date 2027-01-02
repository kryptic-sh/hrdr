//! What keeps a finished delegated run and a background command's row: the
//! windows, the wait for one more prompt, and the release or prune of a run.

use std::sync::Arc;

use super::AgentRegistry;
#[cfg(doc)]
use super::{
    MAIN_KEY,
    PromptDelivery,
    RunGuard,
};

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
    /// Nothing queued. The agent is idle and still addressable; the `Notify`
    /// fires when [`AgentRegistry::send_prompt`] accepts a
    /// further prompt, which [`AgentRegistry::await_steer`] waits on.
    Retained(Arc<tokio::sync::Notify>),
    /// The entry was released while the turn ran.
    Gone,
}

/// What a finished delegated run keeps so it stays addressable: when it settled,
/// and — while its own task is still waiting — the handle that wakes that wait.
///
/// Default is "not a finished run": no time, no wait. A run stamps
/// [`Retention::finished_at`] the moment its report is published.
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
    /// Set while the run's own task waits for one more prompt
    /// ([`AgentRegistry::await_steer`]). [`AgentRegistry::send_prompt`] accepts an
    /// idle agent **only** when this is `Some`, and fires it; an entry that is
    /// finished without one — its turn failed, or it was cancelled or released —
    /// has nothing behind it to run a turn.
    pub linger: Option<Arc<tokio::sync::Notify>>,
}

impl AgentRegistry {
    /// How long a finished delegated run can be resumed from disk: a resume
    /// refuses an older one, and its finished row may be pruned after it.
    /// Nothing in this process stops accepting prompts because of it.
    pub fn retention_window(&self) -> std::time::Duration {
        *self
            .retention_window
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Move the retention window away from the configured default.
    ///
    /// [`Agent::new`](crate::Agent::new) sets it from
    /// [`crate::AgentConfig::subagent_retention_window`], and the frontend
    /// re-resolves it on a config reload.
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

    /// The transcript file stems (`<dir>/<stem>`, without a suffix) of every run
    /// this process still holds, so the retention sweep can leave them alone.
    ///
    /// A finished run's `End` frame is not final while the session holds the run:
    /// a further prompt runs another stretch, which appends to the same file,
    /// and reads the run's state file beside it. Compressing or purging them
    /// then would lose the run.
    pub fn retained_transcript_stems(&self) -> std::collections::HashSet<std::path::PathBuf> {
        self.with(|v| {
            v.iter()
                .filter(|e| e.bg_id.is_some())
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
    /// Marking the entry idle here, rather than in a second pass, matters:
    /// `send_prompt` accepts a finished agent only through the marker this
    /// stamps, and the same lock is what decides which of the two it is.
    ///
    /// A settle also stamps the run's persisted record
    /// ([`Self::finish_subagent_run`]) with the same time: its retention window
    /// on disk counts from here, and a process that exits while it waits must
    /// still leave a record saying when it settled, or a resume would read it as
    /// interrupted and give it a fresh window.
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

    /// Wait for a prompt to land on settled agent `key`.
    ///
    /// `notify` is the marker [`Self::continue_or_finish`] handed back with
    /// `TurnEnd::Retained`; [`Self::send_prompt`] fires it, so a prompt arriving
    /// the instant before this starts waiting still wakes it. Returns `true` when
    /// a message is queued to run as the next turn, `false` when the entry was
    /// released underneath it.
    pub async fn await_steer(&self, key: u64, notify: &tokio::sync::Notify) -> bool {
        loop {
            // Register interest BEFORE reading the queue: a `send_prompt` between
            // the two stores a permit in the `Notify`, and the await below then
            // resolves at once instead of missing it.
            let woken = notify.notified();
            tokio::pin!(woken);
            match self.retained_prompt(key) {
                // The entry is gone: nothing is waiting here any more.
                None => return false,
                Some(true) => return true,
                Some(false) => {}
            }
            woken.await;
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
    /// demand.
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
            if e.owns_session() || e.bg_id.is_none() || e.is_view_only() {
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

    /// Drop every entry whose work is over and that nobody is reading: one that
    /// is finished, delivered and unpinned. A delegated run that has ended stays
    /// for the session. Called by the agent at turn end, so a frontend that never
    /// pins cannot leak other entries.
    ///
    /// A row restored from a saved session is never dropped: it is history, not
    /// work (`AgentEntry::disposable`), and nothing re-registers it until the
    /// next adopt.
    pub fn prune(&self) {
        let pruned = self.with(|v| {
            let mut pruned = Vec::new();
            v.retain(|e| {
                if e.disposable() {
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
