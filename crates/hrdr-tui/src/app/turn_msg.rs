//! The channel from background tasks to the UI loop: `TurnMsg`, its capacity
//! and the coalescing `EventSender`, and the save journal's `RoundCursor`.

use super::*;

/// What a "Continue with ChatGPT" task reports.
pub(crate) enum ChatGptEvent {
    /// A browser was asked to open a sign-in page.
    Page { login_id: u64, page: BrowserPage },
    /// The browser sign-in ended.
    SignedIn {
        login_id: u64,
        outcome: Result<hrdr_agent::chatgpt_sign_in::AccountSummary, String>,
    },
    /// The account signed in or switched to was taken up.
    Adopted {
        login_id: u64,
        outcome: Result<Box<hrdr_app::ChatGptAccount>, String>,
    },
    SignedOut {
        login_id: u64,
        /// The account was the active one when the sign-out started.
        was_active: bool,
        label: String,
        outcome: Result<hrdr_agent::chatgpt_sign_in::SignOut, String>,
    },
}

/// Messages from the background agent task back to the UI loop.
pub(crate) enum TurnMsg {
    Event(hrdr_agent::StampedEvent),
    /// An event emitted by model-switch compaction outside a turn, bound to the
    /// pane whose agent incurred it.
    SwitchEvent(hrdr_app::PaneId, AgentEvent),
    /// Switch preparation finished after releasing the pane's agent mutex.
    /// Carries the token the switch was given when it started (see
    /// [`App::switch_tokens`]), so a completion names the switch it ends.
    SwitchComplete(hrdr_app::PaneId, u64, hrdr_app::SwitchCompletion),
    /// A turn finished, with its error if it failed. It names the turn, because
    /// the agent is idle a moment before this is handled and another turn can
    /// have started by then.
    Done(hrdr_agent::TurnOutcome),
    /// One event streamed from the main session host, tagged with the attached
    /// host's generation.
    Session(u64, hrdr_agent::SessionEvent),
    /// A deferred submit's acknowledgement, carrying what the submit prepared.
    SubmitAck(SessionSubmitAck),
    /// A deferred launch's acknowledgement.
    LaunchAck(SessionLaunchAck),
    /// Session messaging started, publishing this registration; `true` when it
    /// is published under the provisional id of a session with none yet.
    MessagingStarted(
        messaging::Published,
        bool,
        Result<Arc<hrdr_agent::messaging::Messaging>, String>,
    ),
    /// This runtime's registration was republished (provisional flag as above).
    MessagingRefreshed(
        Arc<hrdr_agent::messaging::Messaging>,
        messaging::Published,
        bool,
        Result<(), String>,
    ),
    /// A peer message arrived; the loop iteration this wakes delivers it.
    PeerReady,
    /// A same-session sub-agent message reached the main mailbox; the loop
    /// iteration this wakes delivers it like `PeerReady`.
    MainMessageReady,
    /// The interactive frontend's `rebirth` tool asked to restart the session.
    Rebirth(Box<hrdr_tools::RebirthRequest>),
    /// A verified `Origin::User` command received from the remote-control hub.
    HubCommand(hrdr_agent::hub::VerifiedHubCommand),
    /// The hub command acknowledgement has been flushed; finish a deferred
    /// hub-originated `/remote-control off` if that connection is still current.
    HubDisconnect(u64),
    /// A failed messaging start is due a retry; the loop iteration this wakes
    /// makes it.
    MessagingRetry,
    /// An off-thread session save finished: `Ok(path)` once the snapshot is
    /// atomically on disk, or the error. Sent by the save task spawned by
    /// [`App::enqueue_save`]; `seq` tags the generation so a message drained
    /// after [`App::await_saves`] already consumed that save is ignored.
    SaveDone {
        seq: u64,
        result: Result<String, String>,
    },
    /// Out-of-band system line (e.g. async `/models` result).
    System(String),
    /// A [`Self::System`] line about the session's agent: the number is
    /// `App::agent_generation` when the work behind it started, and the line is
    /// dropped once another agent has replaced that one.
    AgentNote(u64, String),
    /// A slash command's data output (`/status`, `/usage`, `/help`, …) from a
    /// spawned line task — shown in an Esc-dismissible popup.
    Popup(String),
    /// Connected-provider usage, quota, and balance snapshots refreshed in the
    /// background for `/usage` and the per-focused-agent status bar.
    ProviderUsageRefreshed(Vec<hrdr_app::ProviderUsageSnapshot>),
    /// Out-of-band diff block (e.g. async `/diff` result).
    Diff(String),
    /// Compaction finished: `Ok((before, after))` message counts, or an error.
    /// Carries the pane whose agent was summarized — `/compact` acts on the
    /// conversation being viewed, so its clock and its stale context reading are
    /// that agent's, not the session's. `generation` names the pass as a turn of
    /// that agent: it can have been cancelled, and another turn started, by the
    /// time this is handled. `answered` is whether the model answered a request
    /// of it, which it can have done in a pass that failed or shrank nothing.
    /// `agent_generation` is `App::agent_generation` when the pass started: a
    /// resume into jail does not wait for a sub-agent's, and the pane can be
    /// another sub-agent's afterwards.
    Compacted {
        agent_generation: u64,
        pane: hrdr_app::PaneId,
        generation: u64,
        answered: bool,
        result: Result<hrdr_agent::CompactionReport, String>,
    },
    /// The idle cache-expiry check finished. `Some` when it actually compacted;
    /// `None` when the agent decided it was not due after all. `generation` as in
    /// [`Self::Compacted`].
    CacheExpiryCompacted {
        generation: u64,
        report: Option<hrdr_agent::CompactionReport>,
    },
    /// The endpoint's advertised context window, probed on a background task.
    /// Carries the pane whose agent was probed and the model it was on when it was
    /// asked: the answer describes that model only, so it is dropped if the agent
    /// has moved to another one (a startup auto-resume swapping a saved session
    /// in) by the time it lands.
    ///
    /// The number is `App::agent_generation` when the probe started.
    ContextWindow(u64, hrdr_app::PaneId, hrdr_agent::ModelRef, u32),
    /// A `/model` switch was ACCEPTED by the agent: adopt the identity it actually
    /// took — and the endpoint/window that moved with it — onto that pane's chrome.
    /// Sent by the switch task, never by the keystroke: settling a switch can need a
    /// network round-trip (confirming a ChatGPT entitlement), and a switch that is
    /// then refused must leave the status bar where the agent stayed.
    Identity(
        hrdr_app::PaneId,
        hrdr_agent::ModelRef,
        Option<String>,
        Option<u32>,
        Option<hrdr_agent::CompactionReport>,
    ),
    /// A browser OAuth login's exchange/save step finished. Carries the typed
    /// outcome (with its originating `login_id`) so the loop can reject a stale
    /// login and, on a match, run the live provider switch.
    BrowserLogin(hrdr_app::BrowserLoginOutcome),
    /// A "Continue with ChatGPT" sign-in, switch or sign-out made progress.
    ChatGpt(ChatGptEvent),
    /// An async ChatGPT catalog load finished. Carries the generation it was
    /// spawned at (a stale generation is dropped), the entitled rows, the source,
    /// and an optional warning.
    ModelCatalog {
        generation: u64,
        models: Vec<hrdr_agent::ChatGptModel>,
        source: hrdr_agent::CatalogSource,
        warning: Option<String>,
    },
    /// An async ACP model probe finished for one or more ACP providers.
    /// Successful probes populate the session cache even if the picker closed in
    /// the meantime; failed probes are left uncached so they can be retried, and
    /// only surface their `warning` when `generation` still matches the open
    /// picker.
    AcpModelCatalog {
        generation: u64,
        discovered: Vec<(
            hrdr_agent::acp::AcpServerSpec,
            Vec<hrdr_agent::acp::AcpModelInfo>,
        )>,
        warning: Option<String>,
    },
    /// A background provider model-list refresh finished (stale caches on
    /// `/model` open, or a forced refresh after login/key replacement). The open
    /// picker rebuilds its rows from the updated caches.
    ProviderModelsRefreshed,
    /// `@file` completion index built off-thread for `cwd` — each entry is
    /// `(path, lowercase_path)`, the lowercase half precomputed by the builder.
    FileIndex(std::path::PathBuf, Vec<(String, String)>),
    /// The watched cwd changed on disk (pathless event or watcher error).
    /// The `@file` index is stale; the frontend invalidates it.
    FileIndexDirty,
    /// Filtered per-path filesystem events from the recursive cwd watcher
    /// (entries under `WALK_SKIP_DIRS` already excluded). Invalidates the
    /// `@file` index and drives watched-file transcript notices and diffs
    /// during active turns.
    FileWatchEvents(Vec<std::path::PathBuf>),
    /// A background [`notify::RecommendedWatcher`] finished recursive
    /// registration for the cwd at `generation`; ignored if a newer
    /// [`App::arm_file_watcher`] call has since superseded it.
    FileWatcherReady {
        generation: u64,
        watcher: Box<notify::RecommendedWatcher>,
    },
    /// Startup MCP server connection finished; each string is a human-readable
    /// status line from [`hrdr_agent::Agent::connect_mcp`].
    /// The number is `App::agent_generation` when the connect started.
    McpConnected(u64, Vec<String>),
    /// Background command and skill discovery finished for `generation`;
    /// ignored if a newer discovery, `/cwd`, or `/reload` has superseded it.
    ExtensionsDiscovered {
        generation: u64,
        commands: Vec<hrdr_app::Command>,
        skills: hrdr_app::DiscoveredSkills,
    },
    /// Background startup `auto_resume` lookup finished for `generation`;
    /// ignored if a newer generation, active turn, or non-empty session has
    /// superseded it. Boxed payload keeps `TurnMsg` compact while avoiding a
    /// heap allocation when `None`.
    AutoResumeLoaded {
        generation: u64,
        loaded: Option<Box<hrdr_app::TailFirstSessionOpen>>,
    },
    /// Background prefix backfill for a tail-first resumed session; ignored if
    /// a newer session/resume generation has superseded it or the active
    /// session id no longer matches.
    TranscriptBackfill {
        generation: u64,
        session_id: String,
        older_entries: Vec<hrdr_agent::Entry>,
    },
    /// The config file changed on disk (from the shared watcher).
    ConfigChanged,
    /// A status-line command run finished, under the generation it started with:
    /// `Ok` is its parsed ANSI line, `Err` why there is none (it would not start,
    /// failed, said nothing, flooded stdout, or timed out). A failure keeps the
    /// previous line on screen.
    StatusLine(u64, Result<Vec<ratatui::text::Span<'static>>, String>),
}

/// A deferred `SessionCommand::Submit` result and the message context needed to
/// finish it when the host's turn lock frees. `Some(generation)` names the turn
/// reserved when the submit started one.
pub(crate) struct SessionSubmitAck {
    pub(crate) generation: u64,
    pub(crate) result: Result<(hrdr_agent::CommandAck, Option<u64>), hrdr_agent::SessionError>,
    pub(crate) sent: String,
    pub(crate) display: String,
    pub(crate) attachments: Vec<hrdr_tools::Attachment>,
    pub(crate) notices: Vec<String>,
    pub(crate) restore_on_refusal: bool,
}

/// A deferred `launch_main` result, carrying the reserved turn generation when
/// it started one.
pub(crate) struct SessionLaunchAck {
    pub(crate) generation: u64,
    pub(crate) result: Result<Option<u64>, hrdr_agent::SessionError>,
}

/// Capacity of the UI event channel ([`App::tx`] → the render loop).
///
/// The render loop drains the *entire* channel on every wake (a `recv` then a
/// `try_recv` loop, see `tui::run_loop`), so in steady state it sits near
/// empty. A bound is still needed for the window where the consumer is *not*
/// draining — a slow `terminal.draw`, or the seconds/minutes the loop is
/// suspended inside `$EDITOR` — while a fast local model streams tokens. The
/// old unbounded channel let that window queue without limit. The cap leaves
/// generous headroom for the control events (tool start/end, notices, usage)
/// that accrue during such a stall — the token deltas themselves are coalesced
/// by [`EventSender`] into O(1) messages — while capping worst-case memory.
/// Mirrors the agent's own `UI_STREAM_CAP` house value.
pub(super) const TUI_EVENT_CAP: usize = 1024;

/// Coalescing, bounded sink for a turn's [`AgentEvent`] stream.
///
/// The agent turn drives events through a **synchronous** `FnMut` callback, so
/// it cannot `await` backpressure inline. Feeding a fast token stream straight
/// into a bounded channel with `try_send` would force a choice between blocking
/// (impossible here) and dropping — and dropping a `ToolEnd`/error/state event
/// is not acceptable. This sink resolves that by keeping a FIFO backlog outside
/// the channel and draining it opportunistically:
///
/// * Adjacent streaming deltas of the same kind (`Text`, `Reasoning`, or
///   `ToolOutput` for one call id) **coalesce** into the backlog's tail message
///   before they ever reach the channel. This is exactly what the consumer
///   would render anyway — every delta is a `push_str` (see
///   `hrdr_app::apply_event`) — so it holds the token stream at O(1) queued
///   messages regardless of arrival rate.
/// * Every other event is **never dropped or merged**: it waits in the backlog,
///   in order, until the channel accepts it.
///
/// [`EventSender::drain`] flushes any backlog still outstanding when a turn ends
/// during a stall, applying real (async) backpressure at the turn boundary. A
/// closed receiver (the app shutting down) turns every send into a no-op error
/// rather than a block, so a producer awaiting capacity can never deadlock.
/// The on-disk position of the session's round journal: the `.json` holds the
/// first `base` messages (anchored by `base_anchor`), and the journal carries
/// them up to `written` (anchored by `written_anchor`). A mid-turn save whose
/// history extends exactly `written` appends only the new tail.
#[derive(Clone)]
pub(crate) struct RoundCursor {
    pub(super) id: String,
    pub(super) base: usize,
    pub(super) base_anchor: String,
    pub(super) written: usize,
    pub(super) written_anchor: String,
}

impl RoundCursor {
    /// The cursor once a full save has written `messages` for session `id`: the
    /// `.json` holds them all and no journal is open yet.
    pub(crate) fn after_full_save(id: &str, messages: &[hrdr_agent::Message]) -> Self {
        let anchor = hrdr_agent::journal_anchor(messages);
        Self {
            id: id.to_string(),
            base: messages.len(),
            base_anchor: anchor.clone(),
            written: messages.len(),
            written_anchor: anchor,
        }
    }
}

pub(super) struct EventSender {
    tx: mpsc::Sender<TurnMsg>,
    backlog: std::collections::VecDeque<TurnMsg>,
}

impl EventSender {
    pub(super) fn new(tx: mpsc::Sender<TurnMsg>) -> Self {
        Self {
            tx,
            backlog: std::collections::VecDeque::new(),
        }
    }

    /// Enqueue one event — coalescing streaming deltas into the backlog tail —
    /// then push as much of the backlog into the channel as it will accept.
    pub(super) fn send(&mut self, ev: impl Into<hrdr_agent::StampedEvent>) {
        let ev = ev.into();
        if !self.coalesce_into_tail(&ev) {
            self.backlog.push_back(TurnMsg::Event(ev));
        }
        self.pump();
    }

    /// If `ev` is a streaming delta whose kind (and, for tool output, call id)
    /// matches the current backlog tail, append its text there and report
    /// `true`. Only the tail is eligible: any earlier message may have an
    /// order-sensitive event queued behind it.
    fn coalesce_into_tail(&mut self, ev: &hrdr_agent::StampedEvent) -> bool {
        let Some(TurnMsg::Event(tail)) = self.backlog.back_mut() else {
            return false;
        };
        match (tail.event_mut(), ev.event()) {
            (AgentEvent::Text(acc), AgentEvent::Text(delta)) => {
                acc.push_str(delta);
                true
            }
            (AgentEvent::Reasoning(acc), AgentEvent::Reasoning(delta)) => {
                acc.push_str(delta);
                true
            }
            (
                AgentEvent::ToolOutput {
                    id: acc_id,
                    chunk: acc,
                },
                AgentEvent::ToolOutput {
                    id: delta_id,
                    chunk: delta,
                },
            ) if *acc_id == *delta_id => {
                acc.push_str(delta);
                true
            }
            _ => false,
        }
    }

    /// Push backlog messages into the channel until it is full or the backlog is
    /// empty. Non-blocking: a full channel leaves the remainder queued for the
    /// next call; a closed channel discards it (the receiver is gone).
    fn pump(&mut self) {
        while let Some(msg) = self.backlog.pop_front() {
            if let Err(e) = self.tx.try_send(msg) {
                match e {
                    mpsc::error::TrySendError::Full(msg) => {
                        self.backlog.push_front(msg);
                        break;
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        self.backlog.clear();
                        break;
                    }
                }
            }
        }
    }

    /// Flush any remaining backlog, awaiting channel capacity. Called once a turn
    /// ends: if the stall that backed the queue up outlived the turn, this is
    /// where the tail events finally land. A closed receiver ends the drain at
    /// once instead of blocking.
    #[cfg(test)]
    pub(super) async fn drain(mut self) {
        while let Some(msg) = self.backlog.pop_front() {
            if self.tx.send(msg).await.is_err() {
                break;
            }
        }
    }

    /// Take everything still queued, so a caller can await those sends without
    /// holding the lock this sink is shared behind — the turn's event hook and its
    /// completion hook are separate closures over the same sink.
    pub(super) fn take_backlog(&mut self) -> Vec<TurnMsg> {
        self.backlog.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrdr_agent::{
        AgentEvent,
        StampSource,
    };

    /// Coalescing two streamed deltas into the backlog tail mutates the first
    /// message's payload but keeps that message's `StampedEvent` stamp (kind
    /// `Text`, `Reasoning` and same-id `ToolOutput` alike), not the later
    /// delta's.
    #[test]
    fn coalescing_deltas_keeps_the_first_stamped_events_stamp() {
        let cases = [
            (
                "text",
                AgentEvent::Text("Hello".into()),
                AgentEvent::Text(" world".into()),
                AgentEvent::Text("Hello world".into()),
            ),
            (
                "reasoning",
                AgentEvent::Reasoning("thin".into()),
                AgentEvent::Reasoning("king".into()),
                AgentEvent::Reasoning("thinking".into()),
            ),
            (
                "tool_output",
                AgentEvent::ToolOutput {
                    id: "call-1".into(),
                    chunk: "out".into(),
                },
                AgentEvent::ToolOutput {
                    id: "call-1".into(),
                    chunk: "put".into(),
                },
                AgentEvent::ToolOutput {
                    id: "call-1".into(),
                    chunk: "output".into(),
                },
            ),
        ];
        for (kind, first_ev, second_ev, merged_ev) in cases {
            let source = StampSource::new();
            let first = source.stamp(first_ev);
            let second = source.stamp(second_ev);
            assert_ne!(first.stamp(), second.stamp(), "{kind}: distinct stamps");

            let (tx, _rx) = mpsc::channel::<TurnMsg>(1);
            let mut sender = EventSender::new(tx);
            // Fill the channel so both deltas sit in the backlog and coalesce.
            sender.send(AgentEvent::TurnDone);
            sender.send(first.clone());
            sender.send(second.clone());

            assert_eq!(
                sender.backlog.len(),
                1,
                "{kind}: the second delta coalesced into the tail"
            );
            let TurnMsg::Event(coalesced) = &sender.backlog[0] else {
                panic!("{kind}: expected an event message");
            };
            let same_payload = match (coalesced.event(), &merged_ev) {
                (AgentEvent::Text(got), AgentEvent::Text(want)) => got == want,
                (AgentEvent::Reasoning(got), AgentEvent::Reasoning(want)) => got == want,
                (
                    AgentEvent::ToolOutput {
                        id: got_id,
                        chunk: got,
                    },
                    AgentEvent::ToolOutput {
                        id: want_id,
                        chunk: want,
                    },
                ) => got == want && got_id == want_id,
                _ => false,
            };
            assert!(
                same_payload,
                "{kind}: deltas concatenated: {:?}",
                coalesced.event()
            );
            assert_eq!(
                coalesced.stamp(),
                first.stamp(),
                "{kind}: coalescing keeps the first StampedEvent's stamp"
            );
            assert_ne!(
                coalesced.stamp(),
                second.stamp(),
                "{kind}: not the second delta's stamp"
            );
        }
    }
}
