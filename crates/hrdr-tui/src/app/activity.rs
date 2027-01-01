//! What is busy: running, compacting and pending input, the spinner, background
//! tasks, and refreshing the live `/background` popup.

use super::*;

/// How often the run loop wakes without input or a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickRate {
    /// Nothing moves and nothing can finish.
    Off,
    /// Only a repeating watch is listening: every [`LISTENING_TICK`].
    Listening,
    /// Every spinner frame.
    Animated,
}

/// The tick while a listening repeating watch is all there is. It listens for as
/// long as the session is open, so spinner frames would redraw an idle terminal
/// for days. The tick is still what notices its next report: a second is the
/// longest that one waits.
pub(crate) const LISTENING_TICK: std::time::Duration = std::time::Duration::from_secs(1);

impl App {
    /// Whether the session's agent has a turn in flight.
    ///
    /// Read from the agent, not remembered here: the agent is the one that knows,
    /// and every other agent's `running` already came from the registry. A copy in
    /// the frontend is a copy that can be wrong.
    pub(crate) fn running(&self) -> bool {
        self.registry.is_running(hrdr_agent::MAIN_KEY)
    }

    /// Whether a turn of the session's agent runs, or has ended and that end is not
    /// handled yet: the agent is idle a moment earlier, and a command in between
    /// would act on what the end is about. A compaction's handle does not count, as
    /// it can be a sub-agent's.
    pub(super) fn turn_unsettled(&self) -> bool {
        self.running() || (self.turn_handle.is_some() && !self.turn_handle_is_compaction())
    }

    /// Whether anything the user can interrupt is in flight: a running turn, or
    /// a user `!command` (a detached command can run alongside a turn, so this
    /// can mean either or both).
    pub(crate) fn in_flight(&self) -> bool {
        self.running() || self.user_command_running()
    }

    /// Whether Esc has something to stop: what is in flight, or a failed turn that
    /// waits.
    pub(crate) fn interruptible(&self) -> bool {
        self.in_flight() || self.waits_for_provider()
    }

    /// Whether a model switch, a session's own included, has not settled yet.
    pub(super) fn switch_in_flight(&self) -> bool {
        self.adoption_switch.is_some() || self.switches_in_flight.load(Ordering::Relaxed) > 0
    }

    /// Whether this instance is actively running a turn, compaction, `!command`,
    /// session save, sub-agent, or background task — used to defer the
    /// background retention sweep until the session is quiet.
    pub(crate) fn is_retention_busy(&self) -> bool {
        if self.turn_handle.is_some()
            || self.user_command_running()
            || self.save_in_flight
            || self.queued_commands() > 0
        {
            return true;
        }
        let any_agent_busy = self.registry.with(|entries| {
            entries
                .iter()
                .any(|e| e.running || e.compacting || (!e.owns_session() && !e.done))
        });
        if any_agent_busy {
            return true;
        }
        // A repeating watch listens for as long as the session is open, so counting
        // it would put the sweep off for good. The sweep touches only the sessions
        // directory, and there it skips a session whose open-lock is held: nothing
        // the watch runs in or writes its output to.
        self.background_task_sources().iter().any(|(_, tasks)| {
            tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|t| !t.done && !t.cancelled && t.repeat.is_none())
        })
    }

    /// Whether a turn is in flight on any pane — the main agent's, or a
    /// sub-agent still working under an idle main.
    ///
    /// Shared by the spinner and the status-line command's interval ticker: a
    /// delegated sub-agent is exactly when a renderer that animates wants to keep
    /// re-running, and the two must not disagree about whether anything is busy.
    pub(super) fn any_pane_running(&self) -> bool {
        self.panes.main().status == hrdr_app::PaneStatus::Running
            || self
                .panes
                .subs()
                .iter()
                .any(|p| p.status == hrdr_app::PaneStatus::Running)
    }

    /// Whether any animated element is on screen: the inference loader (the
    /// visible pane's model is generating, its turn is running, or the agent is
    /// compacting), a turn in flight on any pane (running tool blocks, streaming
    /// reasoning, and the agent switcher's running rows), a running `!command`
    /// (its open tool block), a running detached `shell` command (its live
    /// panel row and the status count), a finished background entry that has
    /// not been delivered yet, or logo glyphs in the last viewport. An
    /// in-progress todo row is not one: its mark turns only while its pane's
    /// turn runs, which [`Self::any_pane_running`] already covers, and an idle
    /// list must not keep the ticker awake.
    ///
    /// A listening repeating watch is left out: see [`Self::tick_rate`].
    fn animates(&self) -> bool {
        if self.logo_visible {
            return true;
        }
        if self.auto_resume_in_flight && self.panes.active().is_main() {
            return true;
        }
        let pane = self.panes.active_pane();
        // The loader on the visible pane — the one animated element that can be
        // live while the registry reports nothing running: a `/compact` on an
        // idle agent is not a turn.
        if pane.compacting || pane.turn.inferring() {
            return true;
        }
        // A turn in flight on any pane — the visible transcript's running tool
        // blocks and streaming reasoning, a running row in the switcher (a
        // delegated sub-agent still working under an idle main), and the
        // visible pane's one-row working line.
        if self.any_pane_running() {
            return true;
        }
        // A detached command still running anywhere in the session (main or any
        // sub-agent) paints an animated row, the status count, and any open
        // live `/background` popup. And a row whose report is still owed keeps
        // the ticker armed even with nothing running — a steered continuation
        // clears `done` while an earlier answer is unread, so `done` alone
        // would disarm it. The wake is what runs
        // [`Self::maybe_deliver_background`], and without it a completion
        // landing between the draw and the select would sit there until the
        // next keypress.
        if self.any_running_command(|task| task.repeat.is_none()) {
            return true;
        }
        self.background_tasks
            .lock()
            .map(|tasks| tasks.iter().any(hrdr_tools::report_is_owed))
            .unwrap_or(false)
    }

    /// Whether a detached command matching `pred` is running anywhere in the
    /// session.
    fn any_running_command(&self, pred: impl Fn(&hrdr_tools::BackgroundTask) -> bool) -> bool {
        self.background_task_sources().iter().any(|(_, tasks)| {
            tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|task| hrdr_app::is_running_command(task) && pred(task))
        })
    }

    /// How often the run loop wakes by itself: what is on screen decides, and a
    /// repeating watch that only listens needs far less than an animation.
    pub(crate) fn tick_rate(&self) -> TickRate {
        if self.animates() {
            TickRate::Animated
        } else if self.any_running_command(|task| task.repeat.is_some()) {
            TickRate::Listening
        } else {
            TickRate::Off
        }
    }

    /// Whether the run loop wakes by itself at all.
    pub(crate) fn spinner_live(&self) -> bool {
        self.tick_rate() != TickRate::Off
    }

    /// Snapshot every live agent's background-task registry in this session
    /// (main agent first, followed by live delegated sub-agents). Always
    /// includes `self.background_tasks` even if the main agent was not yet
    /// attached to the registry (e.g. in isolated tests).
    pub(crate) fn background_task_sources(&self) -> Vec<hrdr_app::BackgroundSource> {
        let mut sources = self.registry.background_task_sources();
        if !sources
            .iter()
            .any(|(_, reg)| Arc::ptr_eq(reg, &self.background_tasks))
        {
            sources.insert(0, (None, Arc::clone(&self.background_tasks)));
        }
        sources
    }

    /// Refresh an open live background popup (`BackgroundDetail` or
    /// `BackgroundList`) from the session's background-task registries before
    /// rendering, without holding any registry lock during draw and without
    /// resetting the user's scroll position.
    pub(crate) fn refresh_live_popup(&mut self) {
        let Some(kind) = self.popup.as_ref().map(|p| p.kind.clone()) else {
            return;
        };
        match kind {
            PopupKind::BackgroundDetail { id, owner, .. } => {
                let sources = self.background_task_sources();
                if let Some(entry) =
                    hrdr_app::background_command_across(&sources, id, Some(owner.as_deref()))
                    && let Some(popup) = &mut self.popup
                {
                    popup.text = hrdr_app::background_detail_text_with_owner(
                        &entry.task,
                        entry.owner.as_deref(),
                    );
                }
            }
            PopupKind::BackgroundList { selected, items } => {
                let prev = items.get(selected).cloned();
                let sources = self.background_task_sources();
                let entries = hrdr_app::command_tasks_across(&sources);
                let new_items: Vec<(u64, Option<String>)> = entries
                    .iter()
                    .map(|e| (e.task.id, e.owner.clone()))
                    .collect();
                let new_selected = prev
                    .and_then(|target| new_items.iter().position(|item| item == &target))
                    .unwrap_or_else(|| selected.min(new_items.len().saturating_sub(1)));
                let text = hrdr_app::background_list_text_entries(&entries);
                if let Some(popup) = &mut self.popup {
                    popup.text = text;
                    popup.kind = PopupKind::BackgroundList {
                        selected: new_selected,
                        items: new_items,
                    };
                }
            }
            PopupKind::Usage => {
                // The page's bars were sized for the width it was rendered at;
                // a resize re-renders at the new width instead of re-wrapping
                // them mid-bar.
                let cols = self.usage_page_cols();
                if self.popup.as_ref().is_some_and(|p| p.cols != cols) {
                    let text = self.render_usage_page();
                    if let Some(popup) = &mut self.popup {
                        popup.text = text;
                        popup.cols = cols;
                    }
                }
            }
            PopupKind::Diff => {}
            PopupKind::Notice => {}
        }
    }

    /// How many detached `shell` commands are still running across the whole
    /// session — what the status bar counts. Sub-agents are not
    /// counted: they have rows of their own, and this number is the way into
    /// the command list. The predicate is [`hrdr_app::running_count_across`] so
    /// the count and the panel cannot disagree.
    pub(crate) fn running_background_commands(&self) -> usize {
        hrdr_app::running_count_across(&self.background_task_sources())
    }

    /// Whether [`Self::turn_handle`] is a compaction's.
    pub(crate) fn turn_handle_is_compaction(&self) -> bool {
        self.compaction_turn.is_some()
    }

    /// Whether the session's agent is summarizing its own context.
    pub(crate) fn compacting(&self) -> bool {
        self.registry.is_compacting(hrdr_agent::MAIN_KEY)
    }

    /// What the user has said to the session's agent that has not reached it yet.
    /// (The renderer reads the *active* pane's queue; this is main's, for tests.)
    #[cfg(test)]
    pub(crate) fn pending(&self) -> Vec<String> {
        self.registry.pending(hrdr_agent::MAIN_KEY)
    }
}
