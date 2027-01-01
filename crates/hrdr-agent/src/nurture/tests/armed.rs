//! Armed native watchers: wake on event, quiet silence, cancellation and stop
//! paths, the pending journal delivery contract and the lock.

use std::time::{
    Duration,
    Instant,
};

use hrdr_tools::{
    AfterTurnEnd,
    BackgroundKind,
    BackgroundTask,
    Narrowing,
    RepeatSpec,
    WatchId,
    report_owed_to_model,
    stop_repeating_watches,
};

use super::super::state::{
    acquire_watch_lock,
    lock_holder,
};
use super::super::watcher::{
    ArmedGuard,
    armed_state,
};
use super::*;
use crate::Agent;
use crate::AgentConfig;
use crate::delegation::TaskCancelTool;

/// How long a test waits for the watcher before calling it stuck.
const PATIENCE: Duration = Duration::from_secs(10);

/// Poll interval armed tests use so one quiet tick is quick without jitter.
const TEST_POLL_INTERVAL_SECS: u64 = 1;

pub(super) fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(future)
}

/// A woken interactive context with a short poll interval.
pub(super) fn armed_ctx(root: &Path) -> ToolContext {
    let mut ctx = test_ctx(root);
    ctx.after_turn_end = AfterTurnEnd::Woken;
    ctx.nurture.poll_interval_secs = TEST_POLL_INTERVAL_SECS;
    ctx
}

fn tools_for(fake: &Arc<FakeGh>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(NurtureArmTool::with_runner(fake_runner(fake))));
    registry.register(Arc::new(NurturePollTool::with_runner(fake_runner(fake))));
    registry.register(Arc::new(NurtureStatusTool));
    registry.register(Arc::new(NurtureAckTool));
    registry
}

pub(super) fn issue_poll_target() -> Value {
    json!([{"kind": "issue", "repo": "o/r", "number": 7}])
}

pub(super) fn script_issue_baseline(fake: &FakeGh) {
    script_viewer(fake);
    fake.script(
        "repos/o/r/issues/7",
        json_http(
            issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
            "\"i1\"",
        ),
    );
    script_events(fake, "o/r", 7, json!([]));
    fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
}

pub(super) fn script_quiet_tick(fake: &FakeGh, since: Option<&str>) {
    fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
    fake.script_list(&comments_page("o/r", 7, since, 1), json!([]));
}

pub(super) fn script_comment_tick(fake: &FakeGh, since: Option<&str>, actor: &str, body: &str) {
    script_comment_tick_at(fake, since, 100, actor, body, COMMENT_AT);
}

fn script_comment_tick_at(
    fake: &FakeGh,
    since: Option<&str>,
    id: u64,
    actor: &str,
    body: &str,
    at: &str,
) {
    fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
    fake.script_list(
        &comments_page("o/r", 7, since, 1),
        json!([comment_json(id, actor, body, at)]),
    );
}

/// The comment tick's timestamp, which the comment stream stores as its `since`
/// cursor.
pub(super) const COMMENT_AT: &str = "2026-01-02T00:00:00Z";

fn rows(ctx: &ToolContext) -> Vec<BackgroundTask> {
    ctx.background_tasks.lock().unwrap().clone()
}

pub(super) fn watch_runs(ctx: &ToolContext, watch: u64) -> Vec<BackgroundTask> {
    rows(ctx)
        .into_iter()
        .filter(|t| t.kind == BackgroundKind::WatchRun { watch })
        .collect()
}

fn watch_row(ctx: &ToolContext, id: u64) -> BackgroundTask {
    rows(ctx)
        .into_iter()
        .find(|t| t.id == id)
        .expect("the watch row is in the registry")
}

pub(super) async fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if holds() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(super) async fn arm(
    registry: &ToolRegistry,
    ctx: &ToolContext,
    watch_id: &str,
    targets: Option<Value>,
) -> Value {
    let args = match targets {
        Some(targets) => json!({"watch_id": watch_id, "targets": targets}),
        None => json!({"watch_id": watch_id}),
    };
    let out = registry
        .execute("nurture_arm", args, ctx)
        .await
        .unwrap_or_else(|err| panic!("arming {watch_id}: {err:#}"));
    serde_json::from_str(&out).unwrap_or_else(|err| panic!("arm output is JSON: {err}: {out}"))
}

pub(super) fn background_id(armed: &Value) -> u64 {
    armed["background_task_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("arm names its background task id: {armed}"))
}

/// The events in one WatchRun report's JSONL body.
pub(super) fn report_events(row: &BackgroundTask) -> Vec<Value> {
    row.result
        .as_deref()
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

async fn stop_via_agent_cancel(ctx: &ToolContext, id: u64) -> String {
    let tool = TaskCancelTool {
        bg_handles: Arc::default(),
        live: crate::AgentRegistry::new(),
    };
    <TaskCancelTool as hrdr_tools::Tool>::execute(&tool, json!({"id": id}), ctx)
        .await
        .unwrap_or_else(|err| panic!("agent_cancel {id}: {err:#}"))
}

pub(super) async fn stop_watcher(ctx: &ToolContext, state_dir: &Path, watch_id: &str, id: u64) {
    let out = stop_via_agent_cancel(ctx, id).await;
    assert!(
        out.contains("Cancelled repeating watch") || out.contains("Stopped repeating watch"),
        "{out}"
    );
    wait_until("the watcher releases its lock", || {
        lock_holder(state_dir, watch_id).is_none()
    })
    .await;
}

#[test]
fn armed_watch_reports_a_new_event_and_wakes() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "wake", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            assert_eq!(armed["pending_count"], 0, "baseline emits nothing");
            assert_eq!(armed["armed"], true);
            let row = watch_row(&ctx, watch_id);
            assert_eq!(row.kind, BackgroundKind::Command);
            assert_eq!(row.command_type, hrdr_tools::ShellCommandType::Watch);
            assert_eq!(
                row.repeat,
                Some(RepeatSpec::Watch(WatchId::new("wake".to_string())))
            );
            assert!(lock_holder(&state_dir, "wake").is_some_and(|h| h.pid == std::process::id()));

            script_comment_tick(&fake, None, "bob", "please take a look");
            wait_until("the event is reported as a watch run", || {
                !watch_runs(&ctx, watch_id).is_empty()
            })
            .await;
            let run = watch_runs(&ctx, watch_id)[0].clone();
            assert!(run.done, "the report row is finished");
            assert!(
                report_owed_to_model(&run),
                "the WatchRun report wakes the model: {run:?}"
            );
            let events = report_events(&run);
            assert!(
                events.iter().any(|e| e["kind"] == "issue.comment"
                    && e["id"]
                        .as_str()
                        .is_some_and(|id| id.contains("comment:100"))),
                "{events:?}"
            );
            assert!(
                run.label.contains("nurture wake"),
                "the report names the watch: {}",
                run.label
            );
            assert_eq!(
                watch_runs(&ctx, watch_id).len(),
                1,
                "one unread report at a time"
            );

            // Leave the first report unread, script another event tick and wait
            // past an interval: the watcher must not poll or add a second row.
            let first_report_id = run.id;
            let calls_before_wait = fake.call_count();
            script_comment_tick_at(
                &fake,
                Some(COMMENT_AT),
                101,
                "bob",
                "second event while the first report is unread",
                "2026-01-02T00:00:05Z",
            );
            tokio::time::sleep(Duration::from_millis(TEST_POLL_INTERVAL_SECS * 1000 + 300)).await;
            let runs = watch_runs(&ctx, watch_id);
            assert_eq!(runs.len(), 1, "still exactly one unread report row");
            assert_eq!(runs[0].id, first_report_id);
            assert_eq!(
                fake.call_count(),
                calls_before_wait,
                "no poll starts while the report is unread"
            );

            stop_watcher(&ctx, &state_dir, "wake", watch_id).await;
        });
    });
}

#[test]
fn quiet_ticks_add_no_watch_run_row_and_no_wake() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "silence", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            let baseline_calls = fake.call_count();
            let before_tick = load_watch(&state_dir, "silence")
                .unwrap()
                .unwrap()
                .last_poll_at;
            for _ in 0..10 {
                script_quiet_tick(&fake, None);
            }
            wait_until("a quiet tick advanced last_poll_at", || {
                load_watch(&state_dir, "silence")
                    .ok()
                    .flatten()
                    .and_then(|state| state.last_poll_at)
                    .is_some_and(|at| before_tick.is_none_or(|before| at > before))
            })
            .await;
            assert!(
                fake.call_count() >= baseline_calls + 2,
                "the tick polled GitHub"
            );
            assert!(
                watch_runs(&ctx, watch_id).is_empty(),
                "a quiet tick adds no WatchRun row"
            );
            let state = load_watch(&state_dir, "silence").unwrap().unwrap();
            assert!(state.pending.is_empty());
            assert!(state.last_poll_at.is_some(), "the tick ran");
            let row = watch_row(&ctx, watch_id);
            assert!(!row.done, "the watch stays armed");
            assert!(!report_owed_to_model(&row), "nothing wakes the model");

            stop_watcher(&ctx, &state_dir, "silence", watch_id).await;
        });
    });
}

#[test]
fn own_events_do_not_wake_the_armed_watch() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "self", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            let before_tick = load_watch(&state_dir, "self")
                .unwrap()
                .unwrap()
                .last_poll_at;
            script_comment_tick(&fake, None, "me", "my own @me note");
            wait_until("the tick polled the own comment", || {
                load_watch(&state_dir, "self")
                    .ok()
                    .flatten()
                    .and_then(|state| state.last_poll_at)
                    .is_some_and(|at| before_tick.is_none_or(|before| at > before))
            })
            .await;
            assert!(
                watch_runs(&ctx, watch_id).is_empty(),
                "an own-authored event does not wake"
            );
            let state = load_watch(&state_dir, "self").unwrap().unwrap();
            assert!(state.pending.is_empty(), "no pending event was journaled");

            stop_watcher(&ctx, &state_dir, "self", watch_id).await;
        });
    });
}

#[test]
fn agent_cancel_stops_the_armed_loop_and_keeps_state() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "cancel", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            let initial_calls = fake.call_count();
            script_quiet_tick(&fake, None);
            wait_until("the watcher ran one quiet tick", || {
                fake.call_count() >= initial_calls + 2
            })
            .await;
            let calls_before_cancel = fake.call_count();

            let out = stop_via_agent_cancel(&ctx, watch_id).await;
            assert!(out.contains("Cancelled repeating watch"), "{out}");
            assert!(
                !out.contains("working directory"),
                "native watch cancellation is not shell-flavoured: {out}"
            );
            assert!(out.contains("saved spec"), "{out}");
            wait_until("the cancelled watcher releases its lock", || {
                lock_holder(&state_dir, "cancel").is_none()
            })
            .await;
            let row = watch_row(&ctx, watch_id);
            assert!(row.cancelled && row.done, "{row:?}");

            // A tick's worth of wait proves the loop really ended, not just
            // dropped its lock.
            script_comment_tick(&fake, None, "bob", "after cancel");
            tokio::time::sleep(Duration::from_millis(TEST_POLL_INTERVAL_SECS * 1000 + 300)).await;
            assert_eq!(
                fake.call_count(),
                calls_before_cancel,
                "a cancelled watcher polls no more"
            );
            assert!(watch_runs(&ctx, watch_id).is_empty());
            let state = load_watch(&state_dir, "cancel").unwrap().unwrap();
            assert!(!state.targets.is_empty(), "the spec is kept");
            assert!(state.viewer_login.is_some(), "cursors are kept");
        });
    });
}

#[test]
fn session_switch_or_clear_stop_path_keeps_spec_cursor_and_pending_journal() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "switch", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            script_comment_tick(&fake, None, "bob", "leave me pending");
            wait_until("the event is reported", || {
                !watch_runs(&ctx, watch_id).is_empty()
            })
            .await;
            let before = load_watch(&state_dir, "switch").unwrap().unwrap();
            assert!(!before.pending.is_empty(), "there is pending work to keep");
            let pending_ids: Vec<String> = before
                .pending
                .iter()
                .map(|event| event.id.clone())
                .collect();

            // What `/clear`, `/new` and a session switch call.
            stop_repeating_watches(&ctx.background_tasks);
            assert!(
                rows(&ctx).is_empty(),
                "the watch row and its unread report are dropped"
            );
            wait_until("the stopped watcher releases its lock", || {
                lock_holder(&state_dir, "switch").is_none()
            })
            .await;

            let after = load_watch(&state_dir, "switch").unwrap().unwrap();
            assert_eq!(after.targets, before.targets, "the spec is kept");
            assert_eq!(after.pending, before.pending, "the pending journal is kept");
            assert_eq!(
                after.targets_state, before.targets_state,
                "cursors and ETags are kept"
            );
            assert_eq!(after.viewer_login, before.viewer_login);

            // The next one-shot poll re-emits the kept pending events.
            script_quiet_tick(&fake, Some(COMMENT_AT));
            let out = registry
                .execute("nurture_poll", json!({"watch_id": "switch"}), &ctx)
                .await
                .expect("one-shot poll after stop");
            let polled: Vec<Value> = out
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(polled.len(), pending_ids.len(), "{out}");
            for id in &pending_ids {
                assert!(polled.iter().any(|e| e["id"] == *id), "{id} in {out}");
            }
        });
    });
}

#[test]
fn one_live_watcher_per_watch_names_the_holder_and_reaps_a_stale_lock() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "locked", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);

            let status = registry
                .execute("nurture_status", json!({"watch_id": "locked"}), &ctx)
                .await
                .expect("status stays readable while armed");
            let status: Value = serde_json::from_str(&status).unwrap();
            assert_eq!(
                status["watches"][0]["lock_holder"]["pid"],
                std::process::id()
            );

            let calls_before_poll = fake.call_count();
            let poll_err = registry
                .execute("nurture_poll", json!({"watch_id": "locked"}), &ctx)
                .await
                .expect_err("polling is refused while this session has the watch armed")
                .to_string();
            assert!(poll_err.contains("armed in this session"), "{poll_err}");
            assert!(
                poll_err.contains(&format!("agent_cancel {watch_id}")),
                "{poll_err}"
            );
            assert!(poll_err.contains("nurture_ack"), "{poll_err}");
            assert_eq!(
                fake.call_count(),
                calls_before_poll,
                "the refused poll made no request"
            );

            let err = registry
                .execute(
                    "nurture_arm",
                    json!({"watch_id": "locked", "targets": issue_poll_target()}),
                    &ctx,
                )
                .await
                .expect_err("a second watcher on the same watch is refused")
                .to_string();
            assert!(err.contains("already armed in this session"), "{err}");
            assert!(err.contains("held by live process"), "{err}");
            assert!(err.contains(&std::process::id().to_string()), "{err}");
            assert_eq!(rows(&ctx).len(), 1, "no second row was started");
            assert_eq!(
                lock_holder(&state_dir, "locked").map(|h| h.pid),
                Some(std::process::id())
            );

            stop_watcher(&ctx, &state_dir, "locked", watch_id).await;

            // A lock written by a dead process is stale: arm reaps it and runs.
            script_issue_baseline(&fake);
            let out = registry
                .execute(
                    "nurture_poll",
                    json!({"watch_id": "stale", "targets": issue_poll_target()}),
                    &ctx,
                )
                .await
                .expect("baseline the stale-lock watch");
            assert_eq!(out, "");
            let mut lock_path = watch_path(&state_dir, "stale").into_os_string();
            lock_path.push(".lock");
            let lock_path = PathBuf::from(lock_path);
            let old = hrdr_tools::unix_now().saturating_sub(3600);
            std::fs::write(&lock_path, format!("4294967294 {old}")).unwrap();
            assert!(
                lock_holder(&state_dir, "stale").is_none(),
                "the dead holder is not live"
            );

            script_quiet_tick(&fake, None);
            let armed = arm(&registry, &ctx, "stale", None).await;
            let stale_id = background_id(&armed);
            assert!(
                lock_holder(&state_dir, "stale").is_some_and(|h| h.pid == std::process::id()),
                "the stale lock was reaped and re-claimed"
            );
            stop_watcher(&ctx, &state_dir, "stale", stale_id).await;
        });
    });
}

#[test]
fn acking_while_armed_then_re_arming_does_not_replay_acked_events() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);

            script_issue_baseline(&fake);
            assert_eq!(
                registry
                    .execute(
                        "nurture_poll",
                        json!({"watch_id": "ack", "targets": issue_poll_target()}),
                        &ctx,
                    )
                    .await
                    .expect("baseline poll"),
                ""
            );
            // The arm's own first poll reports an event immediately.
            script_comment_tick(&fake, None, "bob", "needs an ack");
            let armed = arm(&registry, &ctx, "ack", None).await;
            let watch_id = background_id(&armed);
            assert_eq!(armed["pending_count"], 1, "{armed}");
            let pending_ids: Vec<Value> = armed["pending_ids"]
                .as_array()
                .expect("pending ids")
                .clone();
            wait_until("the pending event is reported", || {
                !watch_runs(&ctx, watch_id).is_empty()
            })
            .await;

            // Ack works while the armed watcher holds its file lock.
            let ack_out = registry
                .execute(
                    "nurture_ack",
                    json!({"watch_id": "ack", "event_ids": pending_ids}),
                    &ctx,
                )
                .await
                .expect("ack works while the watch is armed");
            let ack: Value = serde_json::from_str(&ack_out).unwrap();
            assert_eq!(ack["acknowledged"], json!(pending_ids));
            assert_eq!(ack["pending_count"], 0);

            stop_watcher(&ctx, &state_dir, "ack", watch_id).await;

            // Re-arm the same saved spec: no replay, even after a tick.
            let before_rearm = fake.call_count();
            for _ in 0..4 {
                script_quiet_tick(&fake, Some(COMMENT_AT));
            }
            let rearmed = arm(&registry, &ctx, "ack", None).await;
            assert_eq!(rearmed["pending_count"], 0, "{rearmed}");
            let rearmed_id = background_id(&rearmed);
            wait_until("the re-armed watch ticked once", || {
                fake.call_count() >= before_rearm + 2
            })
            .await;
            assert!(
                watch_runs(&ctx, rearmed_id).is_empty(),
                "acked events are not replayed after re-arming"
            );
            let state = load_watch(&state_dir, "ack").unwrap().unwrap();
            assert!(state.pending.is_empty());

            stop_watcher(&ctx, &state_dir, "ack", rearmed_id).await;
        });
    });
}

#[test]
fn a_dropped_report_is_re_emitted_by_the_next_armed_run() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);

            script_issue_baseline(&fake);
            assert_eq!(
                registry
                    .execute(
                        "nurture_poll",
                        json!({"watch_id": "dropped", "targets": issue_poll_target()}),
                        &ctx,
                    )
                    .await
                    .expect("baseline poll"),
                ""
            );
            script_comment_tick(&fake, None, "bob", "report me twice");
            let armed = arm(&registry, &ctx, "dropped", None).await;
            let watch_id = background_id(&armed);
            assert_eq!(armed["pending_count"], 1, "{armed}");
            let event_id = armed["pending_ids"][0].clone();
            wait_until("the event is reported", || {
                !watch_runs(&ctx, watch_id).is_empty()
            })
            .await;
            let first_report = watch_runs(&ctx, watch_id)[0].clone();
            assert_eq!(report_events(&first_report).len(), 1);

            // Discard the unread report, then stop the watch before its next
            // tick. The pending journal still holds the event.
            let discard = stop_via_agent_cancel(&ctx, first_report.id).await;
            assert!(discard.contains("Discarded report"), "{discard}");
            stop_watcher(&ctx, &state_dir, "dropped", watch_id).await;
            let kept = load_watch(&state_dir, "dropped").unwrap().unwrap();
            assert_eq!(kept.pending.len(), 1);
            assert_eq!(kept.pending[0].id, event_id.as_str().unwrap());

            // Re-arming's first poll still sees the pending event and reports
            // it again as a fresh WatchRun row.
            script_quiet_tick(&fake, Some(COMMENT_AT));
            let rearmed = arm(&registry, &ctx, "dropped", None).await;
            assert_eq!(rearmed["pending_count"], 1, "{rearmed}");
            assert_eq!(rearmed["pending_ids"][0], event_id);
            let rearmed_id = background_id(&rearmed);
            wait_until("the kept event is reported again", || {
                !watch_runs(&ctx, rearmed_id).is_empty()
            })
            .await;
            let second_report = watch_runs(&ctx, rearmed_id)[0].clone();
            assert_ne!(second_report.id, first_report.id);
            let events = report_events(&second_report);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["id"], event_id);

            stop_watcher(&ctx, &state_dir, "dropped", rearmed_id).await;
        });
    });
}

#[test]
fn arm_refuses_non_woken_narrowed_stopped_and_bad_requests() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let state_dir = root.join("state");
            let registry = tools_for(&fake);

            // NotWoken: headless run/mcp/acp and sub-agents stay on one-shot poll.
            let ctx = test_ctx(root);
            let err = registry
                .execute(
                    "nurture_arm",
                    json!({"watch_id": "headless", "targets": issue_poll_target()}),
                    &ctx,
                )
                .await
                .expect_err("a non-woken agent cannot arm")
                .to_string();
            assert!(err.contains("nurture_arm"), "{err}");
            assert!(err.contains("nurture_poll"), "{err}");

            let mut narrowed = armed_ctx(root);
            narrowed.narrowing = Narrowing {
                no_watches: true,
                ..Default::default()
            };
            for narrowing in [
                narrowed.narrowing,
                Narrowing {
                    no_background: true,
                    ..Default::default()
                },
            ] {
                let mut trial = armed_ctx(root);
                trial.narrowing = narrowing;
                let err = registry
                    .execute(
                        "nurture_arm",
                        json!({"watch_id": "narrowed", "targets": issue_poll_target()}),
                        &trial,
                    )
                    .await
                    .expect_err("narrowing refuses arming")
                    .to_string();
                assert!(err.contains("disabled"), "{err}");
                assert!(err.contains("nurture_poll"), "{err}");
            }

            let stopped = armed_ctx(root);
            stopped.background_gate.close();
            let err = registry
                .execute(
                    "nurture_arm",
                    json!({"watch_id": "stopped", "targets": issue_poll_target()}),
                    &stopped,
                )
                .await
                .expect_err("a stopped background registry refuses arming")
                .to_string();
            assert!(err.contains("stopped"), "{err}");

            let ctx = armed_ctx(root);
            for (args, expected) in [
                (
                    json!({"watch_id": "../escape", "targets": issue_poll_target()}),
                    "invalid watch_id",
                ),
                (json!({"watch_id": "no-spec"}), "no saved watch"),
                (
                    json!({"watch_id": "dup", "targets": [
                        {"kind": "issue", "repo": "o/r", "number": 7},
                        {"kind": "issue", "repo": "o/r", "number": 7},
                    ]}),
                    "duplicate target",
                ),
                (
                    json!({"watch_id": "bad-org", "targets": [{"kind": "org", "org": "not an org"}]}),
                    "is invalid",
                ),
                (
                    json!({"watch_id": "bad-kind", "targets": [{"kind": "wat", "repo": "o/r"}]}),
                    "unknown nurture target kind",
                ),
            ] {
                let err = registry
                    .execute("nurture_arm", args, &ctx)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(err.contains(expected), "{expected}: {err}");
            }
            assert!(rows(&ctx).is_empty(), "no broken watcher row was started");
            assert!(lock_holder(&state_dir, "dup").is_none());
            assert!(lock_holder(&state_dir, "bad-org").is_none());
            assert_eq!(
                fake.call_count(),
                0,
                "refusals happened before any GitHub request"
            );
        });
    });
}

#[test]
fn arm_fails_clearly_when_gh_is_unauthorized_or_missing() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);

            fake.script("user", http(401, &[], "{\"message\":\"Bad credentials\"}"));
            let err = registry
                .execute(
                    "nurture_arm",
                    json!({"watch_id": "auth", "targets": issue_poll_target()}),
                    &ctx,
                )
                .await
                .expect_err("a fatal auth failure does not start a watcher")
                .to_string();
            assert!(
                err.contains("authentication") || err.contains("401"),
                "{err}"
            );
            assert!(rows(&ctx).is_empty(), "no broken watcher row is left");
            assert!(
                lock_holder(&state_dir, "auth").is_none(),
                "the watch lock is released"
            );
            let state = load_watch(&state_dir, "auth").unwrap().unwrap();
            assert!(
                state.last_error.as_deref().is_some_and(|message| {
                    message.contains("authentication") || message.contains("401")
                }),
                "{:?}",
                state.last_error
            );

            // Unavailable `gh` through an explicit program path: no PATH change.
            let missing = NurtureArmTool::with_runner(Arc::new(SandboxedGhRunner::with_program(
                "definitely-missing-gh",
            )));
            let err = <NurtureArmTool as hrdr_tools::Tool>::execute(
                &missing,
                json!({"watch_id": "missing", "targets": issue_poll_target()}),
                &ctx,
            )
            .await
            .expect_err("a missing gh program does not start a watcher")
            .to_string();
            assert!(err.contains("definitely-missing-gh"), "{err}");
            assert!(err.contains("not found"), "{err}");
            assert!(rows(&ctx).is_empty());
            assert!(lock_holder(&state_dir, "missing").is_none());
        });
    });
}

#[test]
fn armed_watcher_drops_the_arm_calls_stream_sender() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let mut ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);
            ctx.stream = Some(tx);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "stream", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            // Drop the caller's sender: the detached watcher must not still hold
            // one, or the tool batch's stream drain would wait and panic.
            ctx.stream = None;
            let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("the stream receiver closes promptly after the arm call returns");
            assert!(received.is_none(), "no sender remains: {received:?}");
            assert!(
                lock_holder(&state_dir, "stream").is_some(),
                "the watch is still armed"
            );
            assert!(!watch_row(&ctx, watch_id).done);
            stop_watcher(&ctx, &state_dir, "stream", watch_id).await;
        });
    });
}

#[test]
fn poll_refuses_while_this_sessions_watch_is_armed() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "poll-refusal", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            let before = fake.call_count();
            let err = registry
                .execute("nurture_poll", json!({"watch_id": "poll-refusal"}), &ctx)
                .await
                .expect_err("one-shot polling refuses while the watch is armed")
                .to_string();
            assert!(err.contains("armed in this session"), "{err}");
            assert!(err.contains("nurture_ack"), "{err}");
            assert!(err.contains(&format!("agent_cancel {watch_id}")), "{err}");
            assert_eq!(
                fake.call_count(),
                before,
                "the refused poll made no request"
            );
            stop_watcher(&ctx, &state_dir, "poll-refusal", watch_id).await;
        });
    });
}

#[test]
fn immediate_rearm_after_cancel_waits_for_the_stopped_watcher_lock() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "rearm", Some(issue_poll_target())).await;
            let old_id = background_id(&armed);
            let cancelled = stop_via_agent_cancel(&ctx, old_id).await;
            assert!(
                cancelled.contains("Cancelled repeating watch"),
                "{cancelled}"
            );

            // No lock wait before re-arming: the arm call itself waits briefly
            // for the cancelled watcher to release its per-watch lock.
            script_quiet_tick(&fake, None);
            let rearmed = arm(&registry, &ctx, "rearm", None).await;
            let new_id = background_id(&rearmed);
            assert_ne!(new_id, old_id);
            assert!(
                lock_holder(&state_dir, "rearm").is_some_and(|h| h.pid == std::process::id()),
                "the re-armed watcher owns the lock"
            );
            stop_watcher(&ctx, &state_dir, "rearm", new_id).await;
        });
    });
}

#[test]
fn armed_guard_drop_unregisters_so_ack_cannot_bypass_the_file_lock() {
    with_root(|root| {
        run(async {
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&FakeGh::new());
            let held = acquire_watch_lock(&state_dir, "guard", true).expect("held file lock");
            let guard = ArmedGuard::register(&state_dir, "guard", 42);
            let shared = Arc::clone(guard.armed());
            assert_eq!(shared.row_id(), 42);
            assert!(shared.is_live());
            drop(guard);
            assert!(
                !shared.is_live(),
                "the dropped guard marks the watcher stopped"
            );
            assert!(
                armed_state(&state_dir, "guard").is_none(),
                "the dropped guard unregisters"
            );
            let err = registry
                .execute(
                    "nurture_ack",
                    json!({"watch_id": "guard", "event_ids": ["event"]}),
                    &ctx,
                )
                .await
                .expect_err("ack falls back to the held file lock")
                .to_string();
            assert!(err.contains("held by live process"), "{err}");
            drop(held);

            // An aborted watcher task drops its guard too, unregistering.
            let aborted_dir = state_dir.clone();
            let handle = tokio::spawn(async move {
                let guard = ArmedGuard::register(&aborted_dir, "aborted", 43);
                guard
                    .armed()
                    .wait_lock_released(Duration::from_secs(60))
                    .await;
                drop(guard);
            });
            wait_until("the aborted task's guard is registered", || {
                armed_state(&state_dir, "aborted").is_some()
            })
            .await;
            handle.abort();
            let _ = handle.await;
            assert!(
                armed_state(&state_dir, "aborted").is_none(),
                "an aborted task unregisters its guard"
            );
        });
    });
}

#[test]
fn rate_limited_tick_stays_armed_and_pauses_further_requests() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "ratelimit", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            let calls_before_tick = fake.call_count();
            fake.script(
                "repos/o/r/issues/7",
                http(
                    429,
                    &[("retry-after", "30")],
                    "{\"message\":\"rate limit exceeded\"}",
                ),
            );
            wait_until("the rate-limited tick was recorded", || {
                load_watch(&state_dir, "ratelimit")
                    .ok()
                    .flatten()
                    .and_then(|state| state.last_error)
                    .is_some_and(|error| error.contains("429"))
            })
            .await;
            assert_eq!(
                fake.call_count(),
                calls_before_tick + 1,
                "the 429 stopped the tick's further requests"
            );
            assert!(
                watch_runs(&ctx, watch_id).is_empty(),
                "a rate-limited tick reports no row"
            );
            let row = watch_row(&ctx, watch_id);
            assert!(
                !row.done && !row.cancelled,
                "the watch stays armed: {row:?}"
            );
            let state = load_watch(&state_dir, "ratelimit").unwrap().unwrap();
            assert!(
                state.rate_limit.paused_until.is_some(),
                "the retry-after pause is stored"
            );
            // Past the poll interval but well inside the 30 s pause.
            tokio::time::sleep(Duration::from_millis(1200)).await;
            assert_eq!(
                fake.call_count(),
                calls_before_tick + 1,
                "no further gh call before the stored pause ends"
            );
            stop_watcher(&ctx, &state_dir, "ratelimit", watch_id).await;
        });
    });
}

#[test]
fn fatal_failure_mid_loop_settles_the_row_with_an_error_and_releases_the_lock() {
    with_root(|root| {
        run(async {
            let fake = FakeGh::new();
            let ctx = armed_ctx(root);
            let state_dir = root.join("state");
            let registry = tools_for(&fake);
            script_issue_baseline(&fake);
            let armed = arm(&registry, &ctx, "fatal", Some(issue_poll_target())).await;
            let watch_id = background_id(&armed);
            fake.script(
                "repos/o/r/issues/7",
                http(401, &[], "{\"message\":\"Bad credentials\"}"),
            );
            wait_until("the watch settles with the fatal error", || {
                watch_row(&ctx, watch_id).done
            })
            .await;
            let row = watch_row(&ctx, watch_id);
            let result = row.result.as_deref().unwrap_or_default();
            assert!(
                result.contains("authentication") || result.contains("401"),
                "{result}"
            );
            assert!(result.contains("no longer listening"), "{result}");
            assert!(result.contains("saved spec"), "{result}");
            assert!(
                report_owed_to_model(&row),
                "the settled row wakes the model with the error"
            );
            assert!(
                watch_runs(&ctx, watch_id).is_empty(),
                "a fatal stop is the row's own report, not a WatchRun"
            );
            // `finish_watcher` drops the file lock before it marks the watcher
            // stopped, so the registration outlives the lock: wait on the
            // registration, which is the later step.
            wait_until("the stopped watcher drops its registration", || {
                armed_state(&state_dir, "fatal").is_none()
            })
            .await;
            assert!(
                lock_holder(&state_dir, "fatal").is_none(),
                "the stopped watcher released its lock"
            );
            let state = load_watch(&state_dir, "fatal").unwrap().unwrap();
            assert!(
                state.last_error.as_deref().is_some_and(|error| {
                    error.contains("authentication") || error.contains("401")
                }),
                "{:?}",
                state.last_error
            );
        });
    });
}

#[test]
fn nurture_arm_is_registered_only_where_the_other_nurture_tools_are() {
    with_root(|root| {
        let cfg = AgentConfig {
            cwd: root.to_path_buf(),
            ..Default::default()
        };
        let tools_of = |config: AgentConfig| -> Vec<String> {
            Agent::new(config)
                .unwrap()
                .tools()
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        let main = tools_of(cfg.clone());
        for tool in [
            "nurture_arm",
            "nurture_poll",
            "nurture_status",
            "nurture_ack",
        ] {
            assert!(
                main.iter().any(|name| name == tool),
                "{tool} missing from the main agent: {main:?}"
            );
        }

        let mut delegated = cfg.clone();
        delegated.delegated = true;
        let sub = tools_of(delegated);
        let mut jailed = cfg;
        jailed.sandbox = hrdr_tools::SandboxMode::Jail;
        let prisoner = tools_of(jailed);
        for names in [sub, prisoner] {
            for tool in [
                "nurture_arm",
                "nurture_poll",
                "nurture_status",
                "nurture_ack",
            ] {
                assert!(
                    !names.iter().any(|name| name == tool),
                    "{tool} must not be registered here: {names:?}"
                );
            }
        }
    });
}
