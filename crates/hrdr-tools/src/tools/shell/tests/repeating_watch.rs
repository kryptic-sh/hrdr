//! Watches: the repeating kind, and what a watch says when it ends.

use std::sync::{
    Arc,
    Mutex,
    Weak,
};
use std::time::Instant;

use super::super::background::{
    RunFollowUp,
    RunSupervisor,
    run_outcome,
};
use super::*;
use crate::{
    BackgroundKind,
    BackgroundTask,
    CancelOutcome,
    ShellCommandType,
    WATCH_KEPT_OUTPUTS,
    WATCH_REPEAT_MIN_INTERVAL,
    cancel_background_task,
    deliver_watch_run,
    report_is_owed,
};

/// How long a test waits for a process before it calls the watch stuck.
const PATIENCE: Duration = Duration::from_secs(30);

/// An interval no test outlasts: a watch in it only leaves by being cancelled.
const AN_HOUR: Duration = Duration::from_secs(3600);

fn sleep_command(shell: Shell) -> &'static str {
    if shell.is_powershell() {
        "Start-Sleep -Seconds 60"
    } else {
        "sleep 60"
    }
}

/// A started repeating watch whose supervisor drops `alive` when it stops.
struct Started {
    id: u64,
    alive: Weak<()>,
    /// When each run after the first was started.
    restarts: Arc<Mutex<Vec<Instant>>>,
}

/// Start a repeating watch whose n-th run is `commands[n]`; runs past the end
/// repeat the last one.
fn start(
    ctx: &ToolContext,
    shell: Shell,
    commands: &[&str],
    timeout: Duration,
    min_interval: Duration,
) -> Started {
    let commands: Vec<String> = commands.iter().map(ToString::to_string).collect();
    let alive = Arc::new(());
    let weak = Arc::downgrade(&alive);
    let restarts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&restarts);
    let started = start_background_command(
        ctx,
        BackgroundCommand {
            cmd: shell.command(&commands[0]),
            command: "listen".to_string(),
            timeout,
            raised_from: None,
            keep_ansi: false,
            command_type: ShellCommandType::Watch,
            repeat: Some(RepeatingWatch {
                next_command: Box::new(move || {
                    let _alive = &alive;
                    let mut restarts = recorded.lock().unwrap();
                    restarts.push(Instant::now());
                    shell.command(&commands[restarts.len().min(commands.len() - 1)])
                }),
                min_interval,
            }),
            tool_id: None,
            user_started: false,
        },
    );
    Started {
        id: started.id,
        alive: weak,
        restarts,
    }
}

/// The context of an agent that is woken by a report, the only one a repeating
/// watch starts in.
fn woken_ctx(dir: &std::path::Path) -> ToolContext {
    let mut ctx = ToolContext::new(dir);
    ctx.after_turn_end = crate::AfterTurnEnd::Woken;
    ctx
}

fn rows(ctx: &ToolContext) -> Vec<BackgroundTask> {
    ctx.background_tasks.lock().unwrap().clone()
}

fn runs_of(ctx: &ToolContext, watch: u64) -> Vec<BackgroundTask> {
    rows(ctx)
        .into_iter()
        .filter(|t| t.kind == BackgroundKind::WatchRun { watch })
        .collect()
}

fn row(ctx: &ToolContext, id: u64) -> BackgroundTask {
    rows(ctx)
        .into_iter()
        .find(|t| t.id == id)
        .expect("the row is in the registry")
}

async fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !holds() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn repeat_is_refused_on_anything_but_a_background_watch() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = woken_ctx(dir.path());
    for args in [
        json!({"command": "echo hi", "repeat": true}),
        json!({"command": "echo hi", "repeat": true, "background": true}),
        json!({"command": "echo hi", "repeat": true, "type": "watch"}),
        json!({"command": "echo hi", "repeat": true, "background": true, "type": "verify"}),
    ] {
        let err = ShellTool::new(shell)
            .execute(args.clone(), &ctx)
            .await
            .expect_err("the combination is refused")
            .to_string();
        assert!(
            err.contains("`background: true`") && err.contains("`type: \"watch\"`"),
            "{args}: {err}"
        );
    }
    assert!(rows(&ctx).is_empty(), "a refused call starts nothing");
}

#[tokio::test]
async fn repeat_is_refused_where_a_report_does_not_wake_an_idle_agent() {
    use crate::AfterTurnEnd;

    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for after_turn_end in [AfterTurnEnd::NotWoken, AfterTurnEnd::WaitedFor] {
        let mut ctx = ToolContext::new(dir.path());
        assert_eq!(
            ToolContext::new(dir.path()).after_turn_end,
            AfterTurnEnd::NotWoken,
            "the default is not to be woken"
        );
        ctx.after_turn_end = after_turn_end;
        let err = ShellTool::new(shell)
            .execute(
                json!({"command": "echo hi", "background": true, "type": "watch", "repeat": true}),
                &ctx,
            )
            .await
            .expect_err("nobody would read the reports once the turn ends")
            .to_string();
        assert!(
            err.contains("main agent of an interactive session")
                && err.contains(
                    "a sub-agent is not woken once its turn ends, so the watch would run unread"
                )
                && err.contains(
                    "`hrdr run` takes another turn for each report, so a repeating watch could keep it from ending"
                )
                && err.contains("in the foreground"),
            "{after_turn_end:?}: {err}"
        );
        assert!(
            rows(&ctx).is_empty(),
            "a refused call starts nothing ({after_turn_end:?})"
        );
    }
}

#[test]
fn repeat_description_names_the_default_timeout_and_minimum_interval() {
    let tool = ShellTool::new(test_env::shell().unwrap_or(crate::Shell::Bash));
    let desc = tool.parameters()["properties"]["repeat"]["description"]
        .as_str()
        .expect("repeat description is a string")
        .to_string();
    assert!(
        desc.contains(&format!(
            "default {}s, which ends the watch on a longer quiet spell",
            crate::DEFAULT_TOOL_TIMEOUT_SECS
        )),
        "{desc}"
    );
    assert!(
        desc.contains(&format!(
            "Two starts are at least {}s apart",
            WATCH_REPEAT_MIN_INTERVAL.as_secs()
        )),
        "{desc}"
    );
    assert!(
        desc.contains("a sub-agent is not woken once its turn ends, so the watch would run unread")
            && desc.contains(
                "`hrdr run` takes another turn for each report, so a repeating watch could keep it from ending"
            ),
        "{desc}"
    );
}

#[tokio::test]
async fn a_successful_run_is_reported_while_its_watch_stays_running() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = woken_ctx(dir.path());
    let ack = ShellTool::new(shell)
        .execute(
            json!({
                "command": "echo one-message",
                "description": "Listen for messages",
                "background": true,
                "type": "watch",
                "repeat": true,
            }),
            &ctx,
        )
        .await
        .unwrap();
    let id = parse_bg_id(&ack);
    assert!(ack.contains("starts again by itself"), "{ack}");
    assert!(
        ack.contains(&format!(
            "no more often than every {}s",
            WATCH_REPEAT_MIN_INTERVAL.as_secs()
        )),
        "{ack}"
    );

    wait_until("the first run is reported", || {
        !runs_of(&ctx, id).is_empty()
    })
    .await;
    let run = runs_of(&ctx, id).remove(0);
    assert!(report_is_owed(&run), "the report wakes the model: {run:?}");
    assert!(run.done && run.finished_at.is_some(), "{run:?}");
    assert_ne!(run.id, id, "a report has an id of its own");
    assert_eq!(run.label, format!("watch #{id} run 1: echo one-message"));
    let report = run.result.as_deref().unwrap_or_default();
    assert!(report.contains("one-message"), "{report}");
    assert!(report.contains("[exit status: 0]"), "{report}");
    assert!(
        report.contains(&format!("watch #{id} is still listening")),
        "{report}"
    );

    let watch = row(&ctx, id);
    assert!(!watch.done && watch.result.is_none(), "{watch:?}");
    cancel_background_task(&ctx.background_tasks, id, std::time::SystemTime::now());
}

/// Wait for the unread report of `watch` and take it with its row, as a delivery
/// does.
async fn take_report(ctx: &ToolContext, watch: u64) -> String {
    wait_until("a run is reported", || !runs_of(ctx, watch).is_empty()).await;
    let mut tasks = ctx.background_tasks.lock().unwrap();
    let at = tasks
        .iter()
        .position(|t| t.kind == BackgroundKind::WatchRun { watch })
        .expect("the report is in the registry");
    tasks.remove(at).result.unwrap_or_default()
}

#[tokio::test]
async fn a_repeating_watch_reports_every_run_and_ends_aloud_at_the_first_failure() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let watch = start(
        &ctx,
        shell,
        &["echo first", "echo second", "exit 3"],
        PATIENCE,
        Duration::ZERO,
    );
    for text in ["first", "second"] {
        let report = take_report(&ctx, watch.id).await;
        assert!(
            !report.contains("saved output"),
            "nothing was saved: {report}"
        );
        assert!(report.contains(text), "{report}");
    }
    let ended = wait_bg_done(&ctx, watch.id, PATIENCE).await;
    let last = ended.result.as_deref().unwrap_or_default();
    assert!(last.contains("[exit status: 3]"), "{last}");
    assert!(
        last.contains(&format!(
            "watch #{} has ended and is no longer listening",
            watch.id
        )),
        "{last}"
    );
    assert!(report_is_owed(&ended), "the end wakes the model: {ended:?}");
    assert!(runs_of(&ctx, watch.id).is_empty(), "the failure is no run");
    wait_until("the supervisor stops", || watch.alive.upgrade().is_none()).await;
    assert_eq!(watch.restarts.lock().unwrap().len(), 2, "no fourth run");
}

/// Reports would pile up during a long foreground call or a compaction, each as
/// large as a background command's.
#[tokio::test]
async fn the_next_run_starts_only_when_the_last_report_was_delivered() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let watch = start(
        &ctx,
        shell,
        &["echo first", "echo second"],
        PATIENCE,
        Duration::ZERO,
    );
    wait_until("the first run is reported", || {
        !runs_of(&ctx, watch.id).is_empty()
    })
    .await;
    // Nothing marks a start that does not happen, so give one time to.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        watch.restarts.lock().unwrap().is_empty(),
        "the first report is still unread"
    );

    take_report(&ctx, watch.id).await;
    let second = take_report(&ctx, watch.id).await;
    assert!(second.contains("second"), "{second}");
    cancel_background_task(
        &ctx.background_tasks,
        watch.id,
        std::time::SystemTime::now(),
    );
}

#[tokio::test]
async fn a_repeating_watch_that_times_out_or_cannot_start_ends_aloud() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let slow = start(
        &ctx,
        shell,
        &[sleep_command(shell)],
        Duration::from_secs(1),
        Duration::ZERO,
    );
    let missing = start_background_command(
        &ctx,
        BackgroundCommand {
            cmd: tokio::process::Command::new(dir.path().join("no-such-program")),
            command: "listen".to_string(),
            timeout: PATIENCE,
            raised_from: None,
            keep_ansi: false,
            command_type: ShellCommandType::Watch,
            repeat: Some(RepeatingWatch {
                next_command: Box::new(move || shell.command("echo again")),
                min_interval: Duration::ZERO,
            }),
            tool_id: None,
            user_started: false,
        },
    );
    for (id, cause) in [(slow.id, "timed out after 1s"), (missing.id, "spawning")] {
        let ended = wait_bg_done(&ctx, id, PATIENCE).await;
        let report = ended.result.as_deref().unwrap_or_default();
        assert!(report.contains(cause), "{report}");
        assert!(
            report.contains("has ended and is no longer listening"),
            "{report}"
        );
        assert!(runs_of(&ctx, id).is_empty(), "{:?}", rows(&ctx));
    }
}

#[tokio::test]
async fn two_starts_of_a_repeating_watch_are_an_interval_apart() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let interval = Duration::from_millis(1500);
    let before = Instant::now();
    let watch = start(&ctx, shell, &["echo hi", "exit 1"], PATIENCE, interval);
    take_report(&ctx, watch.id).await;
    wait_bg_done(&ctx, watch.id, PATIENCE * 2).await;
    let restarts = watch.restarts.lock().unwrap();
    assert_eq!(restarts.len(), 1);
    let waited = restarts[0].duration_since(before);
    assert!(waited >= interval, "started again after only {waited:?}");
}

#[tokio::test]
async fn a_cancel_between_two_runs_stops_the_watch_and_discards_its_unread_report() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    // It waits for its report to be read, and then for the interval to pass.
    for delivered in [false, true] {
        let watch = start(&ctx, shell, &["echo hi"], PATIENCE, AN_HOUR);
        wait_until("the first run is reported", || {
            !runs_of(&ctx, watch.id).is_empty()
        })
        .await;
        if delivered {
            take_report(&ctx, watch.id).await;
        }

        let outcome = cancel_background_task(
            &ctx.background_tasks,
            watch.id,
            std::time::SystemTime::now(),
        );
        assert!(
            matches!(outcome, Some(CancelOutcome::Cancelled(_))),
            "{outcome:?}"
        );
        assert!(
            !rows(&ctx).iter().any(report_is_owed),
            "nothing is left to deliver: {:?}",
            rows(&ctx)
        );
        wait_until("the supervisor stops", || watch.alive.upgrade().is_none()).await;
        assert!(watch.restarts.lock().unwrap().is_empty(), "no further run");
    }
}

/// A turn that ends right after the cancel drains nothing, and the row stays: the
/// watch must not wait for it.
#[tokio::test]
async fn cancelling_one_report_lets_its_watch_start_the_next_run() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let watch = start(
        &ctx,
        shell,
        &["echo first", "echo second"],
        PATIENCE,
        Duration::ZERO,
    );
    wait_until("the first run is reported", || {
        !runs_of(&ctx, watch.id).is_empty()
    })
    .await;
    let report = runs_of(&ctx, watch.id)[0].id;
    let now = std::time::SystemTime::now();
    cancel_background_task(&ctx.background_tasks, report, now);
    wait_until("the second run is reported", || {
        runs_of(&ctx, watch.id).iter().any(report_is_owed)
    })
    .await;
    assert!(row(&ctx, report).cancelled, "nothing drained the first row");

    // Through the watch the sender goes too, though the row stays.
    cancel_background_task(&ctx.background_tasks, watch.id, now);
    assert!(
        runs_of(&ctx, watch.id)
            .iter()
            .all(|run| run.on_removed.is_none())
    );
}

/// Each context's start acknowledgement carries only its own instruction.
#[tokio::test]
async fn the_acknowledgement_gives_each_after_turn_end_its_own_instruction() {
    use crate::AfterTurnEnd;

    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for (after_turn_end, own, others) in [
        (
            AfterTurnEnd::Woken,
            "you'll be woken with its output and exit status when it finishes",
            [
                "`hrdr run` waits for it",
                "you are not woken once your turn ends",
            ]
            .as_slice(),
        ),
        (
            AfterTurnEnd::WaitedFor,
            "`hrdr run` waits for it after your turn ends and gives its report a turn",
            ["you'll be woken", "you are not woken once your turn ends"].as_slice(),
        ),
        (
            AfterTurnEnd::NotWoken,
            "you are not woken once your turn ends",
            ["you'll be woken", "`hrdr run` waits for it"].as_slice(),
        ),
    ] {
        let mut ctx = ToolContext::new(dir.path());
        ctx.after_turn_end = after_turn_end;
        let ack = ShellTool::new(shell)
            .execute(json!({"command": "echo hi", "background": true}), &ctx)
            .await
            .unwrap();
        assert!(ack.contains(own), "{after_turn_end:?}: {ack}");
        if after_turn_end == AfterTurnEnd::NotWoken {
            assert!(
                ack.contains("in the foreground with a larger `timeout_secs`"),
                "{ack}"
            );
        }
        for other in others {
            assert!(
                !ack.contains(other),
                "{after_turn_end:?} got another context's instruction ({other:?}): {ack}"
            );
        }
        wait_bg_done(&ctx, parse_bg_id(&ack), PATIENCE).await;
    }
}

/// The directory is often memory, and a watch can run for days.
#[tokio::test]
async fn a_repeating_watch_keeps_only_its_last_saved_outputs() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ToolContext::new(dir.path());
    // Two lines are over the cap, so every run saves its output.
    ctx.max_output_lines = 1;
    let (other, _file) = crate::create_overflow_file(&crate::tool_output_dir(), "shell").unwrap();
    let watch = start(
        &ctx,
        shell,
        &["echo one; echo two"],
        PATIENCE,
        Duration::ZERO,
    );
    let mut saved = Vec::new();
    for _ in 0..WATCH_KEPT_OUTPUTS + 2 {
        wait_until("a run is reported", || !runs_of(&ctx, watch.id).is_empty()).await;
        let path = ctx
            .spooled_output_for("listen")
            .expect("the run saved its output");
        saved.push(path);
        let report = take_report(&ctx, watch.id).await;
        assert!(
            report.contains(&format!("has saved {WATCH_KEPT_OUTPUTS} newer ones")),
            "the report says how long its file stays: {report}"
        );
    }
    cancel_background_task(
        &ctx.background_tasks,
        watch.id,
        std::time::SystemTime::now(),
    );
    wait_until("the supervisor stops", || watch.alive.upgrade().is_none()).await;

    // One more run may have ended before the cancel, and taken the third with it.
    let (gone, kept) = saved.split_at(2);
    assert!(gone.iter().all(|path| !path.exists()), "{gone:?}");
    assert!(kept[1..].iter().all(|path| path.exists()), "{kept:?}");
    assert!(other.exists(), "another command's output is not touched");
    std::fs::remove_file(other).unwrap();
}

/// What a session switch does: the next session shares the registry.
#[tokio::test]
async fn stopping_repeating_watches_leaves_other_commands_running() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let one_shot = ctx.ids.next();
    ctx.background_tasks.lock().unwrap().push(BackgroundTask {
        id: one_shot,
        kind: BackgroundKind::Command,
        command_type: ShellCommandType::Watch,
        ..Default::default()
    });
    let watch = start(&ctx, shell, &["echo hi"], PATIENCE, Duration::ZERO);
    wait_until("the first run is reported", || {
        !runs_of(&ctx, watch.id).is_empty()
    })
    .await;

    crate::stop_repeating_watches(&ctx.background_tasks);
    assert_eq!(
        rows(&ctx).iter().map(|t| t.id).collect::<Vec<_>>(),
        [one_shot],
        "the watch and its unread report are gone"
    );
    wait_until("the supervisor stops", || watch.alive.upgrade().is_none()).await;
    assert!(watch.restarts.lock().unwrap().is_empty(), "no further run");
}

#[tokio::test]
async fn a_cancel_during_a_run_stops_the_watch_without_a_report() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let marker = dir.path().join("started");
    let quoted = shell.quote(&marker.to_string_lossy());
    let command = if shell.is_powershell() {
        format!(
            "New-Item -ItemType File -Path {quoted} | Out-Null; {}",
            sleep_command(shell)
        )
    } else {
        format!("touch {quoted}; {}", sleep_command(shell))
    };
    let watch = start(&ctx, shell, &[command.as_str()], AN_HOUR, Duration::ZERO);
    wait_until("the run has started", || marker.exists()).await;
    cancel_background_task(
        &ctx.background_tasks,
        watch.id,
        std::time::SystemTime::now(),
    );
    wait_until("the supervisor stops", || watch.alive.upgrade().is_none()).await;
    assert!(runs_of(&ctx, watch.id).is_empty());
    assert!(row(&ctx, watch.id).result.is_none());
    assert!(watch.restarts.lock().unwrap().is_empty(), "no further run");
}

/// The two orders a finishing run and a cancel can take, each decided under the
/// registry lock.
#[tokio::test]
async fn a_run_that_finishes_beside_a_cancel_is_never_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let watch_row = |id| BackgroundTask {
        id,
        kind: BackgroundKind::Command,
        command_type: ShellCommandType::Watch,
        repeat: Some(crate::RepeatSpec::Command("listen".to_string())),
        ..Default::default()
    };
    let (first, second) = (ctx.ids.next(), ctx.ids.next());
    ctx.background_tasks
        .lock()
        .unwrap()
        .extend([watch_row(first), watch_row(second)]);
    let now = std::time::SystemTime::now();

    // The run is reported first, and the cancel takes the report.
    assert!(deliver_watch_run(&ctx, first, 1, "listen", "hi".into()).is_some());
    assert!(deliver_watch_run(&ctx, second, 1, "listen", "hi".into()).is_some());
    cancel_background_task(&ctx.background_tasks, first, now);
    assert!(!runs_of(&ctx, first).iter().any(report_is_owed));
    assert!(
        runs_of(&ctx, second).iter().all(report_is_owed),
        "another watch keeps its reports"
    );

    // The cancel comes first, and the run finds the watch gone.
    assert!(deliver_watch_run(&ctx, first, 2, "listen", "hi".into()).is_none());
    assert_eq!(runs_of(&ctx, first).len(), 1);
    // So does a run whose watch was cleared with the conversation.
    ctx.background_tasks.lock().unwrap().clear();
    assert!(deliver_watch_run(&ctx, second, 2, "listen", "hi".into()).is_none());
    assert!(rows(&ctx).is_empty());
}

#[tokio::test]
async fn a_one_shot_watch_says_it_has_ended_and_a_normal_command_does_not() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    use crate::AfterTurnEnd;
    for (kind, after_turn_end, ended, hint) in [
        ("watch", AfterTurnEnd::Woken, true, true),
        // `repeat: true` would be refused in both.
        ("watch", AfterTurnEnd::NotWoken, true, false),
        ("watch", AfterTurnEnd::WaitedFor, true, false),
        ("normal", AfterTurnEnd::Woken, false, false),
    ] {
        let mut ctx = ToolContext::new(dir.path());
        ctx.after_turn_end = after_turn_end;
        let ack = ShellTool::new(shell)
            .execute(
                json!({"command": "echo hi", "background": true, "type": kind}),
                &ctx,
            )
            .await
            .unwrap();
        let task = wait_bg_done(&ctx, parse_bg_id(&ack), PATIENCE).await;
        let report = task.result.as_deref().unwrap_or_default();
        assert_eq!(
            report.contains("has ended and is no longer listening"),
            ended,
            "{kind}, after_turn_end={after_turn_end:?}: {report}"
        );
        assert_eq!(
            report.contains("`repeat: true`"),
            hint,
            "{kind}, after_turn_end={after_turn_end:?}: {report}"
        );
    }
}

#[test]
fn a_later_run_is_built_like_the_first_whatever_the_session_changed() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ToolContext::new(dir.path());
    let build = super::super::command_builder(shell, "echo hi", &ctx);
    let describe = |cmd: tokio::process::Command| {
        let cmd = cmd.as_std();
        (
            cmd.get_program().to_owned(),
            cmd.get_args().map(ToOwned::to_owned).collect::<Vec<_>>(),
            cmd.get_current_dir().map(ToOwned::to_owned),
        )
    };
    let first = describe(build());
    assert_eq!(first.2.as_deref(), Some(ctx.cwd.as_path()));
    ctx.cwd = dir.path().join("elsewhere");
    assert_eq!(describe(build()), first);
}

/// One approval covers every run, so neither the question nor the button may read
/// as if it covered one.
#[tokio::test]
async fn approving_a_repeating_watch_allows_every_run_and_says_so() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = confined_ctx(dir.path());
    ctx.after_turn_end = crate::AfterTurnEnd::Woken;
    let (queue, mut rx) = crate::AskQueue::channel();
    ctx.ask = Some(queue);
    let responder = tokio::spawn(async move {
        for answer in ["Allow once", "Allow every run"] {
            let req = rx.recv().await.expect("an approval prompt");
            assert!(req.question.contains("runs again"), "{}", req.question);
            assert_eq!(req.options, ["Deny", "Allow every run"]);
            req.reply
                .expect("a guardrail ask waits for its reply")
                .send(crate::AskReply::Chosen {
                    option: 2,
                    text: answer.to_string(),
                })
                .unwrap();
        }
    });
    // Not a repository, so an allowed command fails at once and the watch ends.
    let args = json!({
        "command": "git branch -D task-x",
        "background": true,
        "type": "watch",
        "repeat": true,
    });
    let tool = ShellTool::new(shell);
    let err = tool
        .execute(args.clone(), &ctx)
        .await
        .expect_err("another label does not allow it")
        .to_string();
    assert!(err.contains("command blocked"), "{err}");
    assert!(rows(&ctx).is_empty(), "a refused call starts nothing");
    let ack = tool.execute(args, &ctx).await.expect("the user allowed it");
    wait_bg_done(&ctx, parse_bg_id(&ack), PATIENCE).await;
    responder.await.unwrap();
}

#[tokio::test]
async fn a_repeating_watch_is_not_told_to_read_saved_output_instead_of_running() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    let saved = dir.path().join("saved-output");
    std::fs::write(&saved, "an earlier event").unwrap();
    ctx.note_spooled_command("listen", &saved);
    assert!(
        ctx.spooled_output_for("listen").is_some(),
        "an earlier run of the same command left its output"
    );
    let watch = start(&ctx, shell, &["echo hi"], PATIENCE, AN_HOUR);
    let report = take_report(&ctx, watch.id).await;
    assert!(!report.contains("instead of re-running"), "{report}");
    cancel_background_task(
        &ctx.background_tasks,
        watch.id,
        std::time::SystemTime::now(),
    );
}

/// A shell run maps exit 0 to a report the model is woken for, and any other
/// end to a stop; a quiet tick is a native-watch outcome.
#[test]
fn a_zero_exit_maps_to_report_and_any_other_end_to_stop() {
    assert_eq!(
        run_outcome(true, "output".to_string()),
        crate::WatchRunOutcome::Report("output".to_string())
    );
    assert_eq!(
        run_outcome(false, "error".to_string()),
        crate::WatchRunOutcome::Stop("error".to_string())
    );
}

/// A quiet run is not a report: a repeating watch keeps listening with no
/// `WatchRun` row and nothing owed, and a row that does not repeat settles
/// instead of staying `Running` forever.
#[test]
fn a_quiet_run_adds_no_watch_run_row_keeps_the_watch_running_and_settles_a_oneshot_row() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = woken_ctx(dir.path());
    let watch = ctx.ids.next();
    ctx.background_tasks.lock().unwrap().push(BackgroundTask {
        id: watch,
        kind: BackgroundKind::Command,
        command_type: ShellCommandType::Watch,
        label: "watch: listen".to_string(),
        repeat: Some(crate::RepeatSpec::Command("listen".to_string())),
        ..Default::default()
    });
    let mut supervisor = RunSupervisor::new(&ctx, watch, "listen", ShellCommandType::Watch, true);
    let follow_up = supervisor.apply(None, crate::WatchRunOutcome::Quiet);
    assert!(
        matches!(follow_up, RunFollowUp::RunAgain),
        "a repeating watch runs again after a quiet tick"
    );
    assert!(
        runs_of(&ctx, watch).is_empty(),
        "a quiet run adds no WatchRun row"
    );
    let staying = row(&ctx, watch);
    assert!(
        !staying.done && !staying.cancelled,
        "the repeating watch keeps listening: {staying:?}"
    );
    assert!(
        rows(&ctx).iter().all(|t| !crate::report_owed_to_model(t)),
        "nothing is owed to the model, so nothing wakes it"
    );

    // A row with no next run must not be left `Running` with no report coming.
    let one_shot = ctx.ids.next();
    ctx.background_tasks.lock().unwrap().push(BackgroundTask {
        id: one_shot,
        kind: BackgroundKind::Command,
        command_type: ShellCommandType::Normal,
        label: "shell: true".to_string(),
        ..Default::default()
    });
    let mut supervisor =
        RunSupervisor::new(&ctx, one_shot, "true", ShellCommandType::Normal, false);
    let follow_up = supervisor.apply(None, crate::WatchRunOutcome::Quiet);
    assert!(matches!(follow_up, RunFollowUp::Done));
    let settled = row(&ctx, one_shot);
    assert!(
        settled.done && !settled.cancelled,
        "a non-repeating row is settled by a quiet outcome: {settled:?}"
    );
}
