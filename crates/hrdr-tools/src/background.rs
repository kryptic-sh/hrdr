use std::path::Path;
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};

use crate::watch::RepeatSpec;

#[cfg(doc)]
use crate::{
    Tool,
    ToolContext,
};

/// Whether a background-task list still takes new rows. It sits beside the list
/// in a [`ToolContext`], and each holder, a tool call's context among them,
/// keeps the round it was taken in. A stop moves the round on under the list's
/// lock, so the calls made before it add nothing more, and [`Self::close`]
/// refuses every holder for good. Commands and parked calls read it under that
/// lock. A sub-agent spawn reads it as it starts, after it builds the agent and
/// under the lock, and once more after publishing, when it takes the run back.
/// A `!command` has a gate of its own.
#[derive(Debug, Clone, Default)]
pub struct BackgroundGate {
    round: Arc<AtomicU64>,
    taken: u64,
}

/// The round of a gate closed for good.
const CLOSED_ROUND: u64 = u64::MAX;

impl BackgroundGate {
    /// Refuse every later row, whoever asks. Call with the list's lock held.
    pub fn close(&self) {
        self.round.store(CLOSED_ROUND, Ordering::SeqCst);
    }

    /// Refuse the rows of the holders taken so far; [`Self::current`] gives one
    /// that is accepted again. Call with the list's lock held.
    pub fn advance(&self) {
        // One update, so a close is never overwritten; `CLOSED_ROUND` is the
        // highest round, where the count stays.
        self.round
            .update(Ordering::SeqCst, Ordering::SeqCst, |round| {
                round.saturating_add(1)
            });
    }

    /// The same gate, taken now.
    pub fn current(&self) -> Self {
        Self {
            round: Arc::clone(&self.round),
            taken: self.round.load(Ordering::SeqCst),
        }
    }

    /// Whether this holder's rows are refused: by a close, or by an advance
    /// since it was taken.
    pub fn is_closed(&self) -> bool {
        let round = self.round.load(Ordering::SeqCst);
        round == CLOSED_ROUND || round != self.taken
    }
}

/// UX label for a background `shell` command (`type` parameter on `shell`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellCommandType {
    #[default]
    Normal,
    Watch,
    Verify,
}

impl ShellCommandType {
    pub fn as_str(self) -> &'static str {
        match self {
            ShellCommandType::Normal => "normal",
            ShellCommandType::Watch => "watch",
            ShellCommandType::Verify => "verify",
        }
    }

    /// Short prefix used in [`BackgroundTask::label`].
    pub fn label_prefix(self) -> &'static str {
        match self {
            ShellCommandType::Normal => "shell",
            ShellCommandType::Watch => "watch",
            ShellCommandType::Verify => "verify",
        }
    }
}

/// Longest command text a compact display row carries, in characters; the row's
/// own columns cut it further.
const COMPACT_COMMAND_MAX_CHARS: usize = 40;

/// Commands whose first argument is a script they run: the script's own name is
/// what a row shows in place of the interpreter. Anything else (`cd`, `cat`,
/// `env`) keeps its words as written — its argument is not a script, and
/// renaming it would read as a command of its own.
const COMMAND_INTERPRETERS: [&str; 13] = [
    "bash", "sh", "zsh", "dash", "fish", "python", "python2", "python3", "node", "ruby", "perl",
    "php", "lua",
];

/// A background row's label in its compact display form, for the live panel and
/// the `/background` list: the `<type>: ` prefix is kept and the command after it
/// is compacted ([`compact_command`]). A running command's
/// [`BackgroundTask::label`] itself stays full for the detail popup and the
/// opened pane; a watch run's own label is already compact (`deliver_watch_run`).
pub fn compact_background_label(label: &str) -> String {
    compact_background_label_with_home(label, crate::sandbox::home_dir().as_deref())
}

/// [`compact_background_label`] over an explicit home directory.
fn compact_background_label_with_home(label: &str, home: Option<&Path>) -> String {
    match label.split_once(": ") {
        Some((kind, command)) => format!("{kind}: {}", compact_command_with_home(command, home)),
        None => compact_command_with_home(label, home),
    }
}

/// A command in its compact display form: the script's own name when an
/// interpreter runs one (`python3 /a/b/watch.py --repo x` → `watch.py --repo
/// x`), else the command's first words, cut to `COMPACT_COMMAND_MAX_CHARS`
/// characters with an ellipsis. The home directory is shortened to `~`
/// ([`shorten_home`]).
pub fn compact_command(command: &str) -> String {
    compact_command_with_home(command, crate::sandbox::home_dir().as_deref())
}

/// [`compact_command`] over an explicit home directory.
fn compact_command_with_home(command: &str, home: Option<&Path>) -> String {
    let shortened = shorten_home_with(command, home);
    let mut words = shortened.split_whitespace();
    let Some(first) = words.next() else {
        return String::new();
    };
    // A command that is itself a path shows as its own name; its arguments stay
    // as written, absolute paths and all.
    let head = path_basename(first).unwrap_or(first);
    let rest: Vec<&str> = words.collect();
    // An interpreter running a script: the script's own name is what runs, and
    // the interpreter in front of it says nothing a row needs. Only an
    // interpreter, so `cd ~/project && make` keeps its words.
    let (head, tail) = match rest.split_first() {
        Some((script, tail)) if is_command_interpreter(head) => match path_basename(script) {
            Some(name) => (name, tail),
            None => (head, rest.as_slice()),
        },
        _ => (head, rest.as_slice()),
    };
    let mut compact = head.to_string();
    for word in tail {
        compact.push(' ');
        compact.push_str(word);
    }
    crate::output::truncate_inline(&compact, COMPACT_COMMAND_MAX_CHARS)
}

/// Whether `word` is a command that runs a script named by its first argument
/// ([`COMMAND_INTERPRETERS`]).
fn is_command_interpreter(word: &str) -> bool {
    COMMAND_INTERPRETERS.contains(&word)
}

/// `word`'s own file name when it names a path (it has a separator and a name
/// after it), so `~/bin/run.sh` shows as `run.sh`.
fn path_basename(word: &str) -> Option<&str> {
    let name = word.rsplit(['/', '\\']).next()?;
    (!name.is_empty() && name.len() < word.len()).then_some(name)
}

/// `text` with the home directory shortened to `~`, so a row reads
/// `~/.cache/x` instead of `/home/me/.cache/x`. Only a whole path component
/// matches: `/home/me` shortens, `/home/me2` does not.
pub fn shorten_home(text: &str) -> String {
    shorten_home_with(text, crate::sandbox::home_dir().as_deref())
}

/// [`shorten_home`] over an explicit home directory.
fn shorten_home_with(text: &str, home: Option<&Path>) -> String {
    let Some(home) = home
        .and_then(Path::to_str)
        .map(|home| home.trim_end_matches(['/', '\\']))
        .filter(|home| !home.is_empty())
    else {
        return text.to_string();
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(home) {
        let (before, matched) = rest.split_at(at);
        let after = &matched[home.len()..];
        let boundary_before = before
            .chars()
            .next_back()
            .is_none_or(|c| !is_path_name_char(c));
        let boundary_after = after.chars().next().is_none_or(|c| !is_path_name_char(c));
        out.push_str(before);
        if boundary_before && boundary_after {
            out.push('~');
        } else {
            out.push_str(home);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Whether `c` can be part of a path's own name, which decides where a home
/// directory match may start and end.
fn is_path_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '~')
}

/// Which producer a [`BackgroundTask`] entry belongs to. One variant per kind
/// of background work in the shared registry (`task` sub-agents, detached
/// `shell` commands, and tool calls moved to the background); `task_cancel`
/// reads it to say what cancelling means for that kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundKind {
    #[default]
    Task,
    Command,
    /// A tool call moved to the background when the user interrupted the turn
    /// instead of being killed. A call to a [`Tool::detachable`] tool becomes
    /// one, and so does a call that is waited out instead (its entry is what
    /// says a call is still finishing). For now it is retained and pruned like
    /// [`BackgroundKind::Task`], is not counted as a running command, and does
    /// not appear in the command panel.
    Tool,
    /// The report of one finished run of the repeating watch `watch`, whose own
    /// [`BackgroundKind::Command`] row stays running. It is pushed finished,
    /// wakes the model like any owed report, and is pruned once delivered.
    WatchRun {
        watch: u64,
    },
}

/// A detached background sub-agent (every `task` runs detached), background
/// command, or a detached tool call: it runs concurrently with the main
/// agent, streaming into `log`; when `done`, its `result` is delivered into the
/// conversation and the entry is pruned — except a finished
/// [`BackgroundKind::Command`], which stays for the configured command retention
/// window (`retention_command_purge_after`, resolved by
/// `AgentConfig::command_retention_window`) so `/background` can still show it,
/// and a finished [`BackgroundKind::Task`], which stays for the configured
/// sub-agent retention window (`retention_subagent_purge_after`, resolved by
/// `AgentConfig::subagent_retention_window`) so one more prompt can be steered
/// to the agent that produced it.
/// Shared via [`ToolContext::background_tasks`] so the frontend can show live
/// progress.
#[derive(Debug, Clone, Default)]
pub struct BackgroundTask {
    /// Stable id for the run — shown to the model and used for delivery matching.
    pub id: u64,
    /// Which producer this entry belongs to ([`BackgroundKind::Task`],
    /// [`BackgroundKind::Command`], [`BackgroundKind::Tool`], or
    /// [`BackgroundKind::WatchRun`]); `task_cancel` reads it to describe what
    /// cancelling means for that kind. Defaults to `Task` so legacy
    /// constructions (tests) keep meaning "a sub-agent".
    pub kind: BackgroundKind,
    /// UX classification for [`BackgroundKind::Command`] entries (`normal`,
    /// `watch`, or `verify`); defaults to [`ShellCommandType::Normal`] for
    /// other kinds.
    pub command_type: ShellCommandType,
    /// What repeating watch this row is, `None` for everything else: a
    /// [`RepeatSpec::Command`] for a `shell` watch, which starts again after
    /// every run that exits 0, and a [`RepeatSpec::Watch`] for a native watch.
    /// The row stays running between runs, and each run's output is delivered
    /// as its own [`BackgroundKind::WatchRun`]. The spec also carries what a
    /// resumed session is told had stopped.
    pub repeat: Option<RepeatSpec>,
    /// Id of the `task` tool call that spawned it, matching its transcript
    /// entry. `None` when the spawn had no call context (tests, `/task`).
    pub tool_id: Option<String>,
    /// Short label (agent/description) for the panel and delivery notice.
    pub label: String,
    /// Accumulated live output (streamed answer text + tool-activity markers).
    pub log: String,
    /// Whether the sub-agent has finished.
    pub done: bool,
    /// The final result, once `done`.
    pub result: Option<String>,
    /// Whether the result has been injected into the conversation yet.
    pub delivered: bool,
    /// Whether the task was cancelled by the parent (`task_cancel`) — its result
    /// (if any) is discarded, not delivered.
    pub cancelled: bool,
    /// When this entry last became finished — `done` or `cancelled` — or `None`
    /// while it is still running. [`BackgroundKind::Command`] reads it to keep a
    /// finished command for the configured command retention window
    /// (`retention_command_purge_after`) so `/background` can still show its
    /// output; [`BackgroundKind::Task`] reads it to keep a finished
    /// sub-agent for the configured sub-agent retention window
    /// (`retention_subagent_purge_after`) so one more prompt can be steered to
    /// it. Every other kind is pruned on delivery.
    pub finished_at: Option<std::time::SystemTime>,
    /// Optional cancellation signal for producers not tracked in `hrdr-agent`'s
    /// `bg_handles` (such as [`BackgroundKind::Command`]). `task_cancel` and
    /// `abort_background_tasks` call `notify_waiters()` so the spawned task
    /// drops its running subprocess future and kills the process tree
    /// immediately.
    pub cancel_notify: Option<Arc<tokio::sync::Notify>>,
    /// When it started running, for kinds that say how long they have run: a
    /// detached [`BackgroundKind::Command`] and a [`BackgroundKind::Tool`] call
    /// moved out of its turn. `None` for every other kind.
    pub started_at: Option<std::time::Instant>,
    /// Set on a [`BackgroundKind::WatchRun`] while its report is unread: a cancel
    /// drops the sender, and otherwise it goes with the row. The watch learns by
    /// it that the report was delivered, discarded or cleared, and starts its
    /// next run only then. Nothing is ever sent on it.
    pub on_removed: Option<Arc<tokio::sync::oneshot::Sender<()>>>,
    /// The command line, on a row the user started (`!command`). The frontend
    /// delivers such a row's result itself — one transcript block plus a history
    /// note — so `drain_background` leaves it alone and it never wakes the model.
    pub user_command: Option<String>,
    /// Whether a [`BackgroundKind::Command`]'s run exited 0; `false` while it
    /// runs. Kept beside `result`, whose text a command's own output can mimic.
    pub passed: bool,
}

/// A background task's coarse state, derived from its flags for reporting by the
/// task-management tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundStatus {
    Running,
    Done,
    Cancelled,
}

impl BackgroundTask {
    /// The task's reportable status.
    pub fn status(&self) -> BackgroundStatus {
        if self.cancelled {
            BackgroundStatus::Cancelled
        } else if self.done {
            BackgroundStatus::Done
        } else {
            BackgroundStatus::Running
        }
    }
}

/// Whether this entry still owes the conversation a report nobody has read: a
/// result exists, and neither a delivery nor a cancellation has taken it.
///
/// `task_cancel`, the prune and the frontend's `!command` delivery read this;
/// whoever hands reports to the model reads [`report_owed_to_model`]. It is
/// deliberately independent of `done`: a steered continuation clears `done`
/// while the earlier stretch's answer is still owed, and `done` is only set
/// again when the new stretch settles.
pub fn report_is_owed(task: &BackgroundTask) -> bool {
    !task.delivered && !task.cancelled && task.result.is_some()
}

/// Whether the model is owed this entry's report: [`report_is_owed`], less the
/// user's own `!command`, which the frontend delivers. What delivers to the
/// model or wakes it reads this, so none of them can disagree.
pub fn report_owed_to_model(task: &BackgroundTask) -> bool {
    task.user_command.is_none() && report_is_owed(task)
}

/// A background row a cancel found already ended with nothing left to take:
/// what produced it, and how it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishedBackground {
    /// What produced the row.
    pub kind: BackgroundKind,
    /// It ended by being cancelled, so it holds no undelivered result: a run
    /// stopped mid-flight never produced one, and one whose report had already
    /// reached the parent had done so before the cancel arrived. (A steered
    /// continuation still carries that earlier, delivered result on its row.)
    pub cancelled: bool,
}

impl From<&BackgroundTask> for FinishedBackground {
    fn from(task: &BackgroundTask) -> Self {
        Self {
            kind: task.kind,
            cancelled: task.cancelled,
        }
    }
}

/// A background row a cancel marked cancelled: what produced it, and whether
/// the work it was there to stop had already ended by then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelledBackground {
    /// What produced the row.
    pub kind: BackgroundKind,
    /// The row had already ended with a result, which this cancel then took
    /// away: nothing was running when it arrived, so no subprocess was stopped.
    /// Read under the same lock that marked the row — a cancelled row never
    /// gains a result, so the value cannot drift after the fact.
    pub finished_on_its_own: bool,
}

/// What [`cancel_background_task`] did to the entry it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// There was still something to take — a running process, or a report
    /// nobody has read — so the entry is marked cancelled, and a running one is
    /// stamped with the time it ended.
    Cancelled(CancelledBackground),
    /// The entry had already finished with no report owed, so nothing was
    /// changed: it keeps the state and the finish time it had.
    AlreadyFinished(FinishedBackground),
}

/// Cancel registry entry `id` at `at`: mark it cancelled — its result is then
/// never delivered — record when it ended, and notify its supervisor so a
/// running command's process tree dies now rather than at its deadline.
///
/// A cancel takes away only what is still there. A report that already reached
/// the caller is out of its reach, and an entry whose work is over has nothing
/// else to take, so it is handed back untouched
/// ([`CancelOutcome::AlreadyFinished`]) rather than marked cancelled — which
/// would rewrite what `/background` shows — and its finish time is never
/// re-stamped, which would slide its retention window forward for work that
/// already reported. An entry that finished while its report is still owed
/// stays cancellable: that report is what the cancel discards, and the outcome
/// says the row had already ended ([`CancelledBackground::finished_on_its_own`])
/// so a caller can describe a discarded result rather than a stopped process.
///
/// Cancelling a repeating watch also discards the report of its last run when
/// nobody has read it, under the same lock, so a run that finishes at that
/// moment either finds the watch cancelled and reports nothing, or has its
/// report discarded here. Cancelling that report alone lets the watch go on.
///
/// Returns `None` when no such entry exists (it was already pruned). The caller
/// decides what cancelling means for that kind.
pub fn cancel_background_task(
    tasks: &Mutex<Vec<BackgroundTask>>,
    id: u64,
    at: std::time::SystemTime,
) -> Option<CancelOutcome> {
    let mut v = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = v.iter_mut().find(|t| t.id == id)?;
    if entry.done && entry.delivered {
        return Some(CancelOutcome::AlreadyFinished(FinishedBackground::from(
            &*entry,
        )));
    }
    // Read before the marks below: this cancel sets `done` too, so afterwards
    // there is no telling a row it stopped from one that had ended already.
    let outcome = CancelledBackground {
        kind: entry.kind,
        finished_on_its_own: entry.done && entry.result.is_some(),
    };
    entry.cancelled = true;
    entry.done = true;
    // A finished entry keeps the time it ended at; only a running one is
    // stamped with the cancel. A worker's own terminal stamp carries no time,
    // so a done entry without one gets it filled in here.
    if entry.finished_at.is_none() {
        entry.finished_at = Some(at);
    }
    if let Some(notify) = entry.cancel_notify.clone() {
        notify.notify_waiters();
    }
    // A watch waiting for this report to be read goes on now, not at the next
    // drain, which an idle session may be long in reaching.
    entry.on_removed = None;
    if entry.repeat.is_some() {
        for run in v
            .iter_mut()
            .filter(|t| t.kind == BackgroundKind::WatchRun { watch: id } && report_is_owed(t))
        {
            run.cancelled = true;
            run.on_removed = None;
        }
    }
    Some(CancelOutcome::Cancelled(outcome))
}

/// End every repeating watch in `tasks` and drop its rows, an unread report
/// included, for a frontend that leaves the session they belong to: its events
/// must not wake the next one, and a watch must not outlive the sandbox it was
/// started under. Other background work is left alone.
///
/// The session that is left still names the watch in its saved
/// `active_background_tasks`, so its next resume says that it stopped.
pub fn stop_repeating_watches(tasks: &Mutex<Vec<BackgroundTask>>) {
    let mut v = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    v.retain(|t| {
        if t.repeat.is_some()
            && let Some(notify) = &t.cancel_notify
        {
            notify.notify_waiters();
        }
        t.repeat.is_none() && !matches!(t.kind, BackgroundKind::WatchRun { .. })
    });
}

impl BackgroundStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            BackgroundStatus::Running => "running",
            BackgroundStatus::Done => "done",
            BackgroundStatus::Cancelled => "cancelled",
        }
    }
}

/// What an aborted turn does with the tool calls it still has in flight.
///
/// [`ToolContext::park_intent`] carries the choice as an `AtomicU8` so the
/// frontend that aborts the turn can set it immediately before the abort,
/// without taking the agent's lock. A call to a [`Tool::detachable`] tool is
/// moved into the background registry; one that cannot detach keeps running and
/// is counted in [`ToolContext::park_waitouts`], so the frontend that issued the
/// flush can wait for it before launching the turn it interrupted for. Both
/// only apply to a `Park` abort; every other abort kills, as it always did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParkIntent {
    /// Abort the in-flight call. The default, and what every abort did before
    /// parking existed.
    #[default]
    Kill,
    /// Take back each in-flight call: a detachable one moves into the background
    /// registry ([`BackgroundKind::Tool`]) and finishes there, and one that
    /// cannot detach is left running and counted as a wait-out.
    Park,
}

impl ParkIntent {
    /// This intent as stored in [`ToolContext::park_intent`].
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Kill => 0,
            Self::Park => 1,
        }
    }

    /// The intent `value` in [`ToolContext::park_intent`] names. Anything but
    /// [`Park`](Self::Park)'s value is [`Kill`](Self::Kill), so a flag nobody
    /// set can only ever kill.
    pub fn from_u8(value: u8) -> Self {
        if value == Self::Park.as_u8() {
            Self::Park
        } else {
            Self::Kill
        }
    }
}

/// The live tool calls a `Park` abort let finish instead of killing.
///
/// A call to a tool that is not [`detachable`](Tool::detachable) is kept running
/// by the turn's batch guard and counted here, because the turn that owned it is
/// gone and the frontend that interrupted the turn is about to start another
/// one. The frontend waits on [`wait`](Self::wait) so the next turn never
/// overlaps the tree the call may still be writing — a `write` or an `edit`
/// mid-flight, say.
#[derive(Debug, Default)]
pub struct ParkWaitOuts {
    /// How many waited-out calls are still running.
    live: Mutex<usize>,
    /// Signalled when `live` returns to zero.
    idle: tokio::sync::Notify,
}

impl ParkWaitOuts {
    /// Record one call that will be waited out. Called before the call's task is
    /// watched, so a `wait` after the abort cannot miss it.
    pub fn begin(&self) {
        *self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
    }

    /// One waited-out call finished. Wakes every waiter once the last one does.
    pub fn end(&self) {
        let mut live = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *live = live.saturating_sub(1);
        if *live == 0 {
            self.idle.notify_waiters();
        }
    }

    /// Wait until no waited-out call is running.
    pub async fn wait(&self) {
        loop {
            // Registering before the count is read is what makes a completion
            // between the two a wakeup rather than a missed message:
            // `notify_waiters` stores no permit to be consumed later.
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if *self
                .live
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                == 0
            {
                return;
            }
            notified.await;
        }
    }

    /// Whether every waited-out call has finished.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many waited-out calls are still running.
    pub fn len(&self) -> usize {
        *self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An advance refuses the holders taken before it and no later one; a close
    /// refuses every one, later ones included.
    #[test]
    fn a_gate_refuses_earlier_holders_on_an_advance_and_all_on_a_close() {
        let first = BackgroundGate::default();
        let held = first.clone();
        first.advance();
        assert!(held.is_closed());
        let second = held.current();
        assert!(!second.is_closed());

        second.close();
        assert!(second.is_closed());
        first.advance();
        assert!(first.current().is_closed());
    }

    /// A cancel takes away what is still there: a running process, or a report
    /// nobody has read. An entry that finished with nothing owed has neither, so
    /// it keeps its state and its finish time — re-stamping it would read
    /// cancelled in `/background` and slide its expiry forward for work that
    /// already reported.
    #[test]
    fn a_cancel_leaves_an_entry_with_nothing_to_take_alone() {
        let tasks = std::sync::Mutex::new(Vec::new());
        let finished_at = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(60))
            .expect("the system clock is after 1970");
        let now = std::time::SystemTime::now();
        {
            let mut v = tasks.lock().unwrap();
            // Finished, and its result already reached the parent.
            v.push(BackgroundTask {
                id: 1,
                kind: BackgroundKind::Command,
                done: true,
                delivered: true,
                result: Some("report".to_string()),
                finished_at: Some(finished_at),
                ..Default::default()
            });
            // Finished with its report still owed: the report is what a cancel
            // discards, so that part still happens.
            v.push(BackgroundTask {
                id: 2,
                kind: BackgroundKind::Tool,
                done: true,
                result: Some("report".to_string()),
                finished_at: Some(finished_at),
                ..Default::default()
            });
            // Running: the ordinary cancel.
            v.push(BackgroundTask {
                id: 3,
                kind: BackgroundKind::Command,
                ..Default::default()
            });
            // Re-armed by a steered continuation: `done` is cleared while the
            // earlier stretch's answer is still on the row. It is running again,
            // so the cancel stops a live stretch — the same answer as row 3,
            // which is what separates reading `done` before the marks below from
            // reading it after.
            v.push(BackgroundTask {
                id: 4,
                kind: BackgroundKind::Task,
                done: false,
                result: Some("earlier stretch".to_string()),
                finished_at: Some(finished_at),
                ..Default::default()
            });
        }

        assert_eq!(
            cancel_background_task(&tasks, 1, now),
            Some(CancelOutcome::AlreadyFinished(FinishedBackground {
                kind: BackgroundKind::Command,
                cancelled: false,
            })),
            "a row with nothing owed is handed back untouched"
        );
        {
            let v = tasks.lock().unwrap();
            let untouched = v.iter().find(|t| t.id == 1).expect("the row survives");
            assert!(untouched.done, "{untouched:?}");
            assert!(
                !untouched.cancelled,
                "nothing was left to cancel: {untouched:?}"
            );
            assert_eq!(
                untouched.finished_at,
                Some(finished_at),
                "a finished entry's window is not slid forward"
            );
        }

        assert_eq!(
            cancel_background_task(&tasks, 2, now),
            Some(CancelOutcome::Cancelled(CancelledBackground {
                kind: BackgroundKind::Tool,
                finished_on_its_own: true,
            })),
            "it produced its result before the cancel took it"
        );
        {
            let v = tasks.lock().unwrap();
            let discarded = v.iter().find(|t| t.id == 2).expect("the row survives");
            assert!(discarded.cancelled && discarded.done, "{discarded:?}");
            assert_eq!(
                discarded.finished_at,
                Some(finished_at),
                "nor is the window of one cancelled after it finished"
            );
        }

        assert_eq!(
            cancel_background_task(&tasks, 3, now),
            Some(CancelOutcome::Cancelled(CancelledBackground {
                kind: BackgroundKind::Command,
                finished_on_its_own: false,
            })),
            "a running row was stopped, not finished"
        );
        {
            let v = tasks.lock().unwrap();
            let stopped = v.iter().find(|t| t.id == 3).expect("the row survives");
            assert!(stopped.cancelled && stopped.done, "{stopped:?}");
            assert_eq!(
                stopped.finished_at,
                Some(now),
                "a running entry is stamped with when it was stopped"
            );
        }

        assert_eq!(
            cancel_background_task(&tasks, 4, now),
            Some(CancelOutcome::Cancelled(CancelledBackground {
                kind: BackgroundKind::Task,
                finished_on_its_own: false,
            })),
            "a re-armed row was running again: `done` is set by the cancel, so reading it \
             after the mark would call this a row that had ended by itself"
        );
        {
            let v = tasks.lock().unwrap();
            let rearmed = v.iter().find(|t| t.id == 4).expect("the row survives");
            assert!(rearmed.cancelled && rearmed.done, "{rearmed:?}");
        }
    }

    /// A wait-out is not over until every started call has ended, and a call
    /// started while one is already running is counted too — the flush that
    /// awaits it must not launch a turn on top of either.
    #[tokio::test]
    async fn wait_outs_wait_for_every_live_call() {
        let waitouts = ParkWaitOuts::default();
        assert!(waitouts.is_empty(), "nothing is running yet");

        waitouts.begin();
        waitouts.begin();
        assert!(!waitouts.is_empty(), "two calls are in flight");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), waitouts.wait())
                .await
                .is_err(),
            "wait returns only once both have finished"
        );

        waitouts.end();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), waitouts.wait())
                .await
                .is_err(),
            "one call is still running"
        );

        waitouts.end();
        tokio::time::timeout(std::time::Duration::from_secs(1), waitouts.wait())
            .await
            .expect("the last completion releases the wait");
        assert!(waitouts.is_empty());
    }

    /// A watch's absolute script path compacts to the script's own name, so the
    /// panel and the `/background` list show what is running rather than the
    /// whole command line; a path outside those first words has its home
    /// directory shortened to `~`.
    #[test]
    fn a_compact_command_names_the_script_and_shortens_the_home_directory() {
        let home = Some(Path::new("/home/me"));
        assert_eq!(
            compact_command_with_home(
                "python3 /home/me/.cache/hrdr-issue-watch/watch_issue.py --repo x",
                home
            ),
            "watch_issue.py --repo x"
        );
        assert_eq!(
            compact_command_with_home("/home/me/bin/run.sh --flag", home),
            "run.sh --flag"
        );
        assert_eq!(
            compact_command_with_home("cargo watch -x test", home),
            "cargo watch -x test"
        );
        assert_eq!(
            compact_command_with_home("python3 watch_issue.py --repo /home/me/x", home),
            "python3 watch_issue.py --repo ~/x"
        );
        assert_eq!(compact_command_with_home("", home), "");
    }

    /// Only an interpreter makes the second word a script: another command's
    /// path argument, and `cd`'s directory, stay as they were written.
    #[test]
    fn a_non_interpreter_keeps_its_arguments_as_written() {
        let home = Some(Path::new("/home/me"));
        assert_eq!(
            compact_command_with_home("~/bin/run.sh /etc/nginx/nginx.conf", home),
            "run.sh /etc/nginx/nginx.conf"
        );
        assert_eq!(
            compact_command_with_home("cd /home/me/project && make", home),
            "cd ~/project && make"
        );
        assert_eq!(
            compact_command_with_home("cat /etc/hosts", home),
            "cat /etc/hosts"
        );
    }

    /// A long command keeps its first words, cut to the row's budget with an
    /// ellipsis.
    #[test]
    fn a_long_compact_command_keeps_its_first_words() {
        let long = format!("cargo test {}", "x".repeat(80));
        let compact = compact_command_with_home(&long, None);
        assert!(compact.starts_with("cargo test xxxx"), "{compact}");
        assert!(compact.ends_with('…'), "{compact}");
        assert_eq!(
            compact.chars().count(),
            COMPACT_COMMAND_MAX_CHARS + 1,
            "{compact}"
        );
    }

    /// The `<type>: ` prefix stays, and the command after it is the compact
    /// form; the full label the detail popup shows is not touched here.
    #[test]
    fn a_compact_label_keeps_its_command_type_prefix() {
        let home = Some(Path::new("/home/me"));
        assert_eq!(
            compact_background_label_with_home(
                "watch: python3 /home/me/.cache/w/watch_prs.py",
                home
            ),
            "watch: watch_prs.py"
        );
        assert_eq!(
            compact_background_label_with_home("shell: cargo test --workspace", home),
            "shell: cargo test --workspace"
        );
        assert_eq!(
            compact_background_label_with_home("verify: cargo test -p hrdr-app", home),
            "verify: cargo test -p hrdr-app"
        );
        assert_eq!(
            compact_background_label_with_home("watch: listen", home),
            "watch: listen"
        );
    }

    /// The home directory shortens only as a whole path component: a sibling
    /// directory that merely starts with the same name is left as it is.
    #[test]
    fn the_home_directory_shortens_only_as_a_whole_path_component() {
        let home = Some(Path::new("/home/me/"));
        assert_eq!(shorten_home_with("/home/me/x", home), "~/x");
        assert_eq!(shorten_home_with("/home/me", home), "~");
        assert_eq!(shorten_home_with("/home/me2/x", home), "/home/me2/x");
        assert_eq!(shorten_home_with("see /home/me", home), "see ~");
        assert_eq!(
            shorten_home_with("\"/home/me/a\":\"/home/me/b\"", home),
            "\"~/a\":\"~/b\""
        );
        assert_eq!(shorten_home_with("/home/me/x", None), "/home/me/x");
        assert_eq!(
            shorten_home_with("/home/me/x", Some(Path::new(""))),
            "/home/me/x"
        );
    }

    /// A Windows home path shortens the same way and keeps the backslash after
    /// `~`: only the home prefix is replaced, the remainder is left as written.
    #[test]
    fn a_windows_home_path_keeps_its_backslash_after_the_tilde() {
        let home = Some(Path::new(r"C:\Users\me"));
        assert_eq!(shorten_home_with(r"C:\Users\me\x.py", home), r"~\x.py");
        assert_eq!(shorten_home_with(r"C:\Users\me", home), "~");
        assert_eq!(
            shorten_home_with(r"C:\Users\me2\x.py", home),
            r"C:\Users\me2\x.py"
        );
        assert_eq!(
            shorten_home_with(r#"{"path": "C:\Users\me\x.py"}"#, home),
            r#"{"path": "~\x.py"}"#
        );
    }
}
