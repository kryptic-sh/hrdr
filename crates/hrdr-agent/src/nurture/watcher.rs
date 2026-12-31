//! The armed native watcher: one background poll loop per armed watch, its
//! `WatchRun` reports, and the in-process coordination a live watcher shares
//! with `nurture_ack`.
//!
//! The loop owns the watch's per-watch lock for its whole life, so a second
//! session cannot poll the same spec and double-emit. While it runs, `nurture_ack`
//! from the same process coordinates through [`ArmedState::state_lock`] instead
//! of taking the file lock the watcher already holds, and a stopping watcher
//! wakes same-process re-arm/poll callers once its file lock is released.

use std::collections::BTreeMap;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::atomic::{
    AtomicBool,
    Ordering,
};
use std::sync::{
    Arc,
    LazyLock,
    Mutex as StdMutex,
};
use std::time::{
    Duration,
    SystemTime,
};

use anyhow::{
    Result,
    bail,
};
use tokio::sync::Notify;
use tokio::sync::oneshot;

use hrdr_tools::{
    BackgroundKind,
    BackgroundTask,
    RepeatSpec,
    ShellCommandType,
    ToolContext,
    WatchId,
    WatchRunOutcome,
    deliver_watch_run,
};

use super::events::NurtureEvent;
use super::gh::GhRunner;
use super::poll::{
    events_jsonl,
    poll_watch_locked,
};
use super::state::load_watch;
use crate::store_lock::StoreLock;

/// Cap on the random jitter added to the poll interval, in seconds.
const POLL_JITTER_MAX_SECS: u64 = 5;

/// The poll interval is jittered by up to this divisor of itself, so a short
/// test interval adds no delay while the default interval spreads watches out.
const POLL_JITTER_DIVISOR: u64 = 10;

/// How long a same-process arm or one-shot poll waits for a stopping watcher
/// to release its per-watch lock before reporting that it is still stopping.
pub(super) const STOPPING_WAIT: Duration = Duration::from_secs(5);

/// A live armed watcher's in-process coordination state.
pub(super) struct ArmedState {
    /// Serialises state reads/writes between the watcher and `nurture_ack`
    /// while the watcher holds the cross-process lock.
    state_lock: tokio::sync::Mutex<()>,
    /// Cleared once the watcher is stopping; after that, callers fall back to
    /// the file lock.
    live: AtomicBool,
    /// Signalled once the watcher's file lock has been released.
    released: Notify,
    /// Set when the watcher's file lock is released, so a same-process re-arm
    /// or poll can wait briefly instead of racing the stop.
    lock_released: AtomicBool,
    /// The background row id the watcher runs as.
    row_id: u64,
}

impl ArmedState {
    /// The background watch row id (`agent_cancel <id>` stops it).
    pub(super) fn row_id(&self) -> u64 {
        self.row_id
    }

    /// Whether the watcher is still live (not stopping).
    pub(super) fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    /// Lock the watch state if the watcher is still live; `None` once it is
    /// stopping and the caller should take the file lock instead.
    pub(super) async fn lock_live(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let guard = self.state_lock.lock().await;
        if !self.live.load(Ordering::Acquire) {
            return None;
        }
        Some(guard)
    }

    /// Wait up to `timeout` for the watcher's file lock to be released.
    pub(super) async fn wait_lock_released(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.lock_released.load(Ordering::Acquire) {
                return true;
            }
            let notified = self.released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock_released.load(Ordering::Acquire) {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.lock_released.load(Ordering::Acquire);
            }
        }
    }
}

type ArmedKey = (PathBuf, String);

static ARMED: LazyLock<StdMutex<BTreeMap<ArmedKey, Arc<ArmedState>>>> =
    LazyLock::new(|| StdMutex::new(BTreeMap::new()));

fn armed_key(state_dir: &Path, watch_id: &str) -> ArmedKey {
    (state_dir.to_path_buf(), watch_id.to_string())
}

/// The live armed watcher's state for `watch_id` in this process, if one is
/// registered.
pub(super) fn armed_state(state_dir: &Path, watch_id: &str) -> Option<Arc<ArmedState>> {
    ARMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&armed_key(state_dir, watch_id))
        .cloned()
}

/// Removes its [`ArmedState`] from the in-process registry when dropped, so a
/// dropped or aborted watcher task can never leave `nurture_ack` bypassing the
/// file lock.
pub(super) struct ArmedGuard {
    state_dir: PathBuf,
    watch_id: String,
    armed: Arc<ArmedState>,
}

impl ArmedGuard {
    /// Register a live armed watcher for `watch_id` running as row `row_id`.
    pub(super) fn register(state_dir: &Path, watch_id: &str, row_id: u64) -> Self {
        let armed = Arc::new(ArmedState {
            state_lock: tokio::sync::Mutex::new(()),
            live: AtomicBool::new(true),
            released: Notify::new(),
            lock_released: AtomicBool::new(false),
            row_id,
        });
        ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(armed_key(state_dir, watch_id), Arc::clone(&armed));
        Self {
            state_dir: state_dir.to_path_buf(),
            watch_id: watch_id.to_string(),
            armed,
        }
    }

    /// The shared state of the watcher this guard keeps registered.
    pub(super) fn armed(&self) -> &Arc<ArmedState> {
        &self.armed
    }

    /// Mark the watcher stopped: callers fall back to the file lock, waiters
    /// wake, and the registry entry is removed.
    fn mark_stopped(&self) {
        self.armed.live.store(false, Ordering::Release);
        self.armed.lock_released.store(true, Ordering::Release);
        self.armed.released.notify_waiters();
        unregister_armed(&self.state_dir, &self.watch_id, &self.armed);
    }
}

impl Drop for ArmedGuard {
    fn drop(&mut self) {
        self.mark_stopped();
    }
}

/// Remove `armed` from the registry, leaving a newer arm's entry in place.
fn unregister_armed(state_dir: &Path, watch_id: &str, armed: &Arc<ArmedState>) {
    let mut map = ARMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if map
        .get(&armed_key(state_dir, watch_id))
        .is_some_and(|current| Arc::ptr_eq(current, armed))
    {
        map.remove(&armed_key(state_dir, watch_id));
    }
}

/// The watcher's per-watch file lock paired with its registration guard. The
/// fields drop in declaration order, so a panicking or aborted task releases
/// the file lock before the guard wakes waiters and unregisters.
struct ArmedLock {
    lock: StoreLock,
    guard: ArmedGuard,
}

/// Start the native poll loop for `watch_id` as a background watch row owned by
/// `ctx`, handing it the per-watch lock and the events its initial poll found.
///
/// Returns the row id (`agent_cancel <id>` stops the watcher). Fails when the
/// background registry no longer takes rows.
pub(super) fn start_native_watcher(
    ctx: &ToolContext,
    state_dir: PathBuf,
    watch_id: String,
    lock: StoreLock,
    runner: Arc<dyn GhRunner>,
    initial_pending: Vec<NurtureEvent>,
) -> Result<u64> {
    let id = ctx.ids.next();
    let cancel = Arc::new(Notify::new());
    let label = format!("watch: nurture {watch_id}");
    {
        let mut v = ctx
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ctx.background_gate.is_closed() {
            bail!(
                "background tasks for this session are stopped; cannot arm nurture watch \
                 {watch_id:?}"
            );
        }
        v.push(BackgroundTask {
            id,
            kind: BackgroundKind::Command,
            command_type: ShellCommandType::Watch,
            repeat: Some(RepeatSpec::Watch(WatchId::new(watch_id.clone()))),
            label,
            cancel_notify: Some(Arc::clone(&cancel)),
            started_at: Some(std::time::Instant::now()),
            ..Default::default()
        });
    }
    let mut bg_ctx = ctx.clone();
    // Detached work reports its own failure; it must not write into the per-call
    // slot the arm call's result is read from, and it must not keep the call's
    // live-output channel open after the call returns.
    bg_ctx.shell_failure = Default::default();
    bg_ctx.stream = None;
    let guard = ArmedGuard::register(&state_dir, &watch_id, id);
    tokio::spawn(run_native_watcher(NativeWatcher {
        ctx: bg_ctx,
        state_dir,
        watch_id,
        armed_lock: ArmedLock { lock, guard },
        runner,
        id,
        cancel,
        pending: initial_pending,
    }));
    Ok(id)
}

struct NativeWatcher {
    ctx: ToolContext,
    state_dir: PathBuf,
    watch_id: String,
    armed_lock: ArmedLock,
    runner: Arc<dyn GhRunner>,
    id: u64,
    cancel: Arc<Notify>,
    pending: Vec<NurtureEvent>,
}

async fn run_native_watcher(watcher: NativeWatcher) {
    let NativeWatcher {
        ctx,
        state_dir,
        watch_id,
        armed_lock,
        runner,
        id,
        cancel,
        mut pending,
    } = watcher;
    let armed = Arc::clone(armed_lock.guard.armed());
    let notified = cancel.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    // Register for cancellation before the active check so a cancel that
    // landed right after the row was pushed cannot be missed.
    let active = ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|t| t.id == id && !t.cancelled);
    if !active {
        finish_watcher(armed_lock).await;
        return;
    }

    let report_label = format!("nurture {watch_id}");
    let mut run_number = 1u64;
    loop {
        // Report pending events (if any) as one `WatchRun` row, then wait until
        // the model's side removed it before the next interval: one unread
        // report per watch at a time.
        let outcome = pending_outcome(&pending);
        match outcome {
            WatchRunOutcome::Report(text) => {
                let Some(removed) = deliver_watch_run(&ctx, id, run_number, &report_label, text)
                else {
                    break;
                };
                run_number += 1;
                tokio::select! {
                    biased;
                    () = &mut notified => break,
                    () = wait_removed(removed) => {}
                }
            }
            // A quiet tick adds no row and wakes nothing.
            WatchRunOutcome::Quiet => {}
            WatchRunOutcome::Stop(text) => {
                settle_native_watch(&ctx, id, &watch_id, &text);
                break;
            }
        }

        // No more often than the configured poll interval, plus jitter and any
        // rate-limit pause the stored state already carries.
        let delay = poll_delay(&ctx, &state_dir, &watch_id).await;
        tokio::select! {
            biased;
            () = &mut notified => break,
            () = tokio::time::sleep(delay) => {}
        }

        let polled = tokio::select! {
            biased;
            () = &mut notified => None,
            polled = async {
                let _state_guard = armed.state_lock.lock().await;
                poll_watch_locked(
                    runner.as_ref(),
                    &ctx,
                    &state_dir,
                    &watch_id,
                    None,
                    hrdr_tools::unix_now(),
                )
                .await
            } => Some(polled),
        };
        let Some(polled) = polled else {
            break;
        };
        let outcome = match polled {
            Ok(pending_now) => {
                pending = pending_now;
                pending_outcome(&pending)
            }
            Err(err) => WatchRunOutcome::Stop(format!("{err:#}")),
        };
        match outcome {
            WatchRunOutcome::Quiet | WatchRunOutcome::Report(_) => {}
            WatchRunOutcome::Stop(text) => {
                settle_native_watch(&ctx, id, &watch_id, &text);
                break;
            }
        }
    }

    finish_watcher(armed_lock).await;
}

/// Release the armed watcher's file lock and in-process registration.
async fn finish_watcher(armed_lock: ArmedLock) {
    let ArmedLock { lock, guard } = armed_lock;
    // Release the file lock while no `nurture_ack` coordinated through the
    // watcher can still be mid-write, then clear `live` and wake waiters so
    // later callers take the file lock themselves.
    let _state_guard = guard.armed().state_lock.lock().await;
    let _ = tokio::task::spawn_blocking(move || drop(lock)).await;
    guard.mark_stopped();
    drop(_state_guard);
}

/// Wait for a report row to be delivered, discarded or cleared. Nothing is
/// sent on the channel: it ends when the row goes.
async fn wait_removed(removed: oneshot::Receiver<()>) {
    let _ = removed.await;
}

/// One run's outcome from the watch's pending events: quiet with nothing to
/// report, otherwise their JSONL body as a report.
fn pending_outcome(pending: &[NurtureEvent]) -> WatchRunOutcome {
    if pending.is_empty() {
        return WatchRunOutcome::Quiet;
    }
    match events_jsonl(pending) {
        Ok(text) => WatchRunOutcome::Report(text),
        Err(err) => WatchRunOutcome::Stop(format!("serializing pending events: {err:#}")),
    }
}

/// The delay before the next poll: the configured interval with jitter, raised
/// to a stored rate-limit or backoff pause when one reaches further out.
async fn poll_delay(ctx: &ToolContext, state_dir: &Path, watch_id: &str) -> Duration {
    let base = ctx.nurture.poll_interval_secs.max(1);
    let jitter_max = (base / POLL_JITTER_DIVISOR).min(POLL_JITTER_MAX_SECS);
    let jitter = if jitter_max == 0 {
        0
    } else {
        rand::random_range(0..=jitter_max)
    };
    let mut delay = Duration::from_secs(base.saturating_add(jitter));
    let state_dir = state_dir.to_path_buf();
    let watch_id = watch_id.to_string();
    let paused_until = tokio::task::spawn_blocking(move || {
        load_watch(&state_dir, &watch_id)
            .ok()
            .flatten()
            .and_then(|state| state.rate_limit.paused_until)
    })
    .await
    .ok()
    .flatten();
    if let Some(until) = paused_until {
        let now = hrdr_tools::unix_now();
        if until > now {
            delay = delay.max(Duration::from_secs(until - now));
        }
    }
    delay
}

/// Record a fatal stop on the watch row: its own `Command` report settles with
/// the error, ending the watch clearly rather than going quiet forever.
fn settle_native_watch(ctx: &ToolContext, id: u64, watch_id: &str, error: &str) {
    let mut report = error.to_string();
    if !report.is_empty() && !report.ends_with('\n') {
        report.push('\n');
    }
    report.push_str(&format!(
        "[watch #{id} (`nurture` watch {watch_id}) has ended and is no longer listening: a fatal \
         error stopped it. Its saved spec, cursors and pending events are kept — fix the problem \
         and arm it again with `nurture_arm`; unacknowledged events are re-emitted by the next \
         `nurture_poll`, `nurture_arm` or armed run.]"
    ));
    let mut v = ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = v.iter_mut().find(|t| t.id == id)
        && !entry.cancelled
    {
        entry.done = true;
        entry.passed = false;
        entry.result = Some(report);
        entry.finished_at = Some(SystemTime::now());
    }
}
