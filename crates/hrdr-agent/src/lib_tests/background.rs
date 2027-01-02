use super::*;

/// Every delivered background result carries the "additional work, not a
/// replacement" reminder, and carries it LAST — after the sub-agent's own
/// report, which is data from another agent and must not get the final word
/// on what the parent does next.
#[tokio::test]
async fn a_delivered_background_result_ends_with_the_mid_task_reminder() {
    let cfg = AgentConfig::default();
    let mut agent = Agent::new(cfg).unwrap();
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        v.push(hrdr_tools::BackgroundTask {
            id: 1,
            label: "read-only".to_string(),
            done: true,
            result: Some("the read-only answer".to_string()),
            ..Default::default()
        });
        v.push(hrdr_tools::BackgroundTask {
            id: 2,
            label: "write".to_string(),
            done: true,
            result: Some("branch is ready".to_string()),
            ..Default::default()
        });
    }
    let before = agent.message_count();
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(agent.message_count(), before + 2);

    for body in agent
        .messages()
        .iter()
        .rev()
        .take(2)
        .filter_map(|m| m.content.as_deref())
    {
        assert!(
            body.contains("ADDITIONAL work, not a replacement"),
            "{body}"
        );
        assert!(
            body.contains("finish what you were already doing"),
            "{body}"
        );
        // Last word: the arrival reminder comes after the report, and the
        // sub-agent retention reminder closes the message, so the
        // sub-agent's own text is never what the parent reads last.
        let report_pos = body
            .find("the read-only answer")
            .or_else(|| body.find("branch is ready"))
            .unwrap_or_else(|| panic!("the report itself must survive: {body}"));
        let arrival_end = body
            .find("it is a report to read.]")
            .unwrap_or_else(|| panic!("arrival reminder must be present: {body}"));
        let retention_start = body
            .find("[Keep this sub-agent only while you still need it:")
            .unwrap_or_else(|| panic!("retention reminder must be present: {body}"));
        assert!(
            report_pos < arrival_end && arrival_end < retention_start,
            "order must be report -> arrival reminder -> retention reminder: {body}"
        );
        assert!(
            body.trim_end()
                .ends_with("a retained agent keeps its context alive.]"),
            "retention reminder must close the sub-agent report: {body}"
        );
    }
}

/// A `!command` whose end fell in a long turn stays until the frontend has
/// delivered it, however short the command window is.
#[tokio::test]
async fn an_undelivered_users_command_outlives_the_command_window() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    agent
        .registry
        .set_command_retention_window(std::time::Duration::ZERO);
    let tasks = agent.background_tasks();
    tasks.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id: 1,
        kind: hrdr_tools::BackgroundKind::Command,
        user_command: Some("make".to_string()),
        done: true,
        result: Some("built".to_string()),
        finished_at: Some(std::time::SystemTime::UNIX_EPOCH),
        ..Default::default()
    });
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(tasks.lock().unwrap().len(), 1, "kept while owed");
    tasks.lock().unwrap()[0].delivered = true;
    agent.drain_background(&mut |_| {}).await;
    assert!(tasks.lock().unwrap().is_empty(), "then pruned");
}

#[tokio::test]
async fn drain_background_delivers_finished_and_prunes() {
    let cfg = AgentConfig::default();
    let mut agent = Agent::new(cfg).unwrap();
    let before = agent.message_count();
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        v.push(hrdr_tools::BackgroundTask {
            id: 1,
            tool_id: None,
            label: "explorer: x".to_string(),
            log: "…".to_string(),
            done: true,
            result: Some("found it".to_string()),
            delivered: false,
            ..Default::default()
        });
        v.push(hrdr_tools::BackgroundTask {
            id: 2,
            tool_id: None,
            label: "y".to_string(),
            log: "…".to_string(),
            done: false,
            result: None,
            delivered: false,
            ..Default::default()
        });
    }
    let mut events = Vec::new();
    agent.drain_background(&mut |e| events.push(e)).await;
    // The finished task is delivered as one user message + a Notice…
    assert_eq!(agent.message_count(), before + 1);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n == "background task #1 (explorer: x) finished")),
        "a settled, done row is reported as finished: {events:?}"
    );
    assert!(
        agent
            .messages()
            .last()
            .and_then(|m| m.content.as_deref())
            .unwrap_or_default()
            .contains("found it")
    );
    // …and it's pruned, while the still-running one stays.
    let reg = agent.background_tasks();
    let v = reg.lock().unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].id, 2);
}

/// A sub-agent's (`BackgroundKind::Task`) delivered report carries the
/// retention reminder naming `session_message`/`agent_release`, while a
/// command's (`BackgroundKind::Command`) report does not.
#[tokio::test]
async fn drain_background_appends_retention_note_only_for_subagent_reports() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        v.push(hrdr_tools::BackgroundTask {
            id: 1,
            kind: hrdr_tools::BackgroundKind::Task,
            label: "explorer".to_string(),
            done: true,
            result: Some("subagent answer".to_string()),
            delivered: false,
            ..Default::default()
        });
        v.push(hrdr_tools::BackgroundTask {
            id: 2,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "cargo test".to_string(),
            done: true,
            result: Some("command output".to_string()),
            delivered: false,
            ..Default::default()
        });
    }
    let before = agent.message_count();
    agent.drain_background(&mut |_| {}).await;
    let bodies: Vec<&str> = agent.messages()[before..]
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect();
    assert_eq!(bodies.len(), 2, "both background reports delivered");
    let task_msg = bodies
        .iter()
        .find(|b| b.contains("subagent answer"))
        .expect("sub-agent report was delivered");
    let cmd_msg = bodies
        .iter()
        .find(|b| b.contains("command output"))
        .expect("command report was delivered");

    assert!(
        task_msg.contains("agent_release")
            && task_msg.contains("session_message")
            && task_msg.contains("task#<id>"),
        "sub-agent report carries the retention note: {task_msg}"
    );
    assert!(
        !cmd_msg.contains("agent_release") && !cmd_msg.contains("Keep this sub-agent"),
        "command report must not carry the sub-agent retention note: {cmd_msg}"
    );
}

/// A background report travels the messaging seam as `Origin::Tool`: it lands
/// in history as tool provenance, with no `user_prompt` hook, no memory
/// recall and no `Steered` — it is context, not a turn.
#[tokio::test]
async fn a_background_report_is_context_without_user_processing() {
    let dir = tempfile::tempdir().unwrap();
    let memory = dir.path().join("memory");
    std::fs::create_dir(&memory).unwrap();
    std::fs::write(
        memory.join("deploy.md"),
        "---\nname: deploy\ndescription: deploy the widget service\ntype: project\n---\n\
             RECALLED_SECRET_MARKER: run ./deploy.sh --prod.\n",
    )
    .unwrap();
    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    agent.ctx.memory_project = Some(memory);
    // The test replaces the derived project root, so drop the claimer that
    // would keep resolving the original one.
    agent.ctx.memory_project_claim = None;
    // A `user_prompt` hook that blocks, so the direct case below proves the
    // tool arm skips it rather than relying on `opening = false`.
    agent.event_hooks = std::sync::Arc::new(vec![hrdr_tools::EventHook {
        event: hrdr_tools::HookEvent::UserPrompt,
        on: "*".into(),
        run: "exit 2".into(),
        timeout_secs: 10,
    }]);
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        v.push(hrdr_tools::BackgroundTask {
            id: 1,
            label: "explorer: deploy the widget service".to_string(),
            done: true,
            result: Some("deploy the widget service now".to_string()),
            ..Default::default()
        });
    }
    let before = agent.message_count();
    let mut events = Vec::new();
    agent.drain_background(&mut |e| events.push(e)).await;

    assert_eq!(agent.message_count(), before + 1, "the report is delivered");
    let delivered = agent.messages().last().unwrap();
    assert_eq!(delivered.origin, MessageOrigin::Tool);
    let body = delivered.content.as_deref().unwrap_or_default();
    assert!(
        body.contains("explorer: deploy the widget service"),
        "{body}"
    );
    assert!(
        !body.contains("[hook context]"),
        "a report runs no hook: {body}"
    );
    assert!(
        !body.contains("[relevant memory]"),
        "a report recalls nothing: {body}"
    );
    assert!(!body.contains("RECALLED_SECRET_MARKER"), "{body}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("#1"))),
        "the delivery still notices: {events:?}"
    );

    // The tool arm, not `opening = false`, is what keeps a report out of
    // human processing: delivered directly with `opening` true, it still
    // reaches neither the blocking hook above nor relevance recall.
    agent
        .deliver_user_message(
            crate::Envelope {
                from: crate::Origin::Tool(1),
                body: crate::Steer::plain("deploy the widget service"),
                content_type: None,
                peer_attachments: Vec::new(),
            },
            /*opening*/ true,
            &mut |e| events.push(e),
        )
        .await
        .expect("a tool origin never reaches the blocking hook");
    let direct = agent.messages().last().unwrap();
    assert_eq!(direct.origin, MessageOrigin::Tool);
    let body = direct.content.as_deref().unwrap_or_default();
    assert!(
        !body.contains("[hook context]"),
        "a report runs no hook even opening a turn: {body}"
    );

    // With the hook out of the way, relevance recall is the remaining
    // user-path effect — and it still does not run.
    agent.event_hooks = Default::default();
    agent
        .deliver_user_message(
            crate::Envelope {
                from: crate::Origin::Tool(1),
                body: crate::Steer::plain("deploy the widget service"),
                content_type: None,
                peer_attachments: Vec::new(),
            },
            /*opening*/ true,
            &mut |e| events.push(e),
        )
        .await
        .unwrap();
    let direct = agent.messages().last().unwrap();
    let body = direct.content.as_deref().unwrap_or_default();
    assert!(
        !body.contains("[relevant memory]"),
        "a report recalls nothing even opening a turn: {body}"
    );
    assert!(!body.contains("RECALLED_SECRET_MARKER"), "{body}");
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::Steered(_))),
        "a report is not shown as a human turn: {events:?}"
    );

    // Control: with the claimer cleared above the fixture is reachable, so a
    // human-origin opening turn does recall it — the assertions above are not
    // vacuous.
    agent
        .deliver_user_message(
            crate::Envelope::user(crate::Steer::plain("deploy the widget service")),
            /*opening*/ true,
            &mut |_| {},
        )
        .await
        .unwrap();
    let human = agent.messages().last().unwrap();
    let content = human.content.as_deref().unwrap_or_default();
    assert!(
        content.contains("[relevant memory]") && content.contains("RECALLED_SECRET_MARKER"),
        "control: a human turn recalls the fixture: {content}"
    );
}

/// A report delivered while the run has already started another stretch is one
/// the earlier stretch **settled**, not a finished task: a steered continuation
/// clears the row's `done` while that answer is still owed, so the notice must
/// not tell the parent the run is over.
#[tokio::test]
async fn drain_background_words_a_steered_continuation_as_a_settled_stretch() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        v.push(hrdr_tools::BackgroundTask {
            id: 7,
            label: "reviewer".to_string(),
            // The earlier stretch's answer, still owed; the continuation has
            // already cleared `done`.
            done: false,
            result: Some("the first stretch's answer".to_string()),
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
    }
    let mut events = Vec::new();
    agent.drain_background(&mut |e| events.push(e)).await;

    let notice = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Notice(n) => Some(n.clone()),
            _ => None,
        })
        .expect("a delivery notice");
    assert_eq!(notice, "background task #7 (reviewer) settled a stretch");
    assert!(
        !notice.contains("finished"),
        "the run is still going: {notice}"
    );
    let body = agent
        .messages()
        .last()
        .and_then(|m| m.content.as_deref())
        .unwrap_or_default();
    assert!(body.contains("settled a stretch"), "{body}");
    assert!(body.contains("the first stretch's answer"), "{body}");
    assert!(
        !body.contains("finished — its result"),
        "the body must not call a settled stretch a finished task: {body}"
    );
}

/// A detached tool call is retained and pruned like a task: a delivered
/// result folds into the conversation and the entry is dropped, and a
/// cancelled one is dropped without delivering anything.
#[tokio::test]
async fn drain_background_prunes_detached_tool_calls_like_tasks() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let before = agent.message_count();
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        v.push(hrdr_tools::BackgroundTask {
            id: 11,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "shell: cargo test".to_string(),
            done: true,
            result: Some("tests passed".to_string()),
            ..Default::default()
        });
        v.push(hrdr_tools::BackgroundTask {
            id: 12,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "github_search: crash".to_string(),
            done: true,
            cancelled: true,
            ..Default::default()
        });
    }
    let mut events = Vec::new();
    agent.drain_background(&mut |e| events.push(e)).await;

    assert_eq!(
        agent.message_count(),
        before + 1,
        "only the finished call is delivered"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("#11")))
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("#12"))),
        "a cancelled call's result is never delivered"
    );
    assert!(
        agent.background_tasks().lock().unwrap().is_empty(),
        "delivered and cancelled tool entries are pruned like tasks"
    );
}

/// A finished background watch command is delivered exactly like a finished
/// sub-agent — the entry flips done, `drain_background` folds its result in
/// as a message — but it is *retained* for the configured command retention
/// window so `/background` can still show it: a second drain delivers
/// nothing and keeps it, and only a finish time past the window expires it.
#[tokio::test]
async fn a_finished_watch_delivers_once_and_is_retained_until_it_expires() {
    let Some(shell) = hrdr_tools::Shell::detect() else {
        return;
    };
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    agent.ctx.enforce_timeout_floor = false;
    let cmd = match shell {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => "true",
        hrdr_tools::Shell::PowerShell => "$true",
    };
    let ack = hrdr_tools::ShellTool::new(shell)
        .execute(
            serde_json::json!({"command": cmd, "background": true, "type": "watch"}),
            &agent.ctx,
        )
        .await
        .unwrap();
    let id: u64 = ack
        .split('#')
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|s| s.parse().ok())
        .expect("an id in the ack");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let done = agent
            .background_tasks()
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == id && t.done);
        if done {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "background command #{id} never finished"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let before = agent.message_count();
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(agent.message_count(), before + 1, "one delivery");
    assert!(
        agent
            .messages()
            .last()
            .and_then(|m| m.content.as_deref())
            .unwrap_or_default()
            .contains("[exit status: 0]"),
        "the background command result was delivered"
    );
    // Retained: the entry is delivered, so it stays for the retention
    // window rather than being pruned at delivery.
    assert!(
        agent
            .background_tasks()
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == id && t.delivered && t.finished_at.is_some()),
        "the delivered entry is retained with its finish time"
    );
    let before = agent.message_count();
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(
        agent.message_count(),
        before,
        "the second drain adds nothing"
    );
    assert!(
        agent
            .background_tasks()
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == id),
        "an entry inside the window survives the second drain"
    );
    // A finish time past the window is what expires it (no sleeping).
    let past_window = crate::turn_state::settled_past(agent.registry.command_retention_window());
    for t in agent.background_tasks().lock().unwrap().iter_mut() {
        t.finished_at = Some(past_window);
    }
    agent.drain_background(&mut |_| {}).await;
    assert!(
        !agent
            .background_tasks()
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == id),
        "an entry past the window was pruned"
    );
}

/// A repeating watch and one report of it, as the shell tool leaves them. The
/// receiver resolves when the report's row goes.
fn push_watch_with_a_report(agent: &Agent) -> tokio::sync::oneshot::Receiver<()> {
    let (on_removed, removed) = tokio::sync::oneshot::channel();
    let tasks = agent.background_tasks();
    let mut v = tasks.lock().unwrap();
    v.push(hrdr_tools::BackgroundTask {
        id: 81,
        kind: hrdr_tools::BackgroundKind::Command,
        command_type: hrdr_tools::ShellCommandType::Watch,
        repeat: Some(hrdr_tools::RepeatSpec::Command("listen".to_string())),
        label: "watch: listen".to_string(),
        ..Default::default()
    });
    v.push(hrdr_tools::BackgroundTask {
        id: 82,
        kind: hrdr_tools::BackgroundKind::WatchRun { watch: 81 },
        label: "watch #81 run 1: listen".to_string(),
        done: true,
        result: Some("a message arrived".to_string()),
        finished_at: Some(std::time::SystemTime::now()),
        on_removed: Some(Arc::new(on_removed)),
        ..Default::default()
    });
    removed
}

/// The report's row goes at delivery: kept for the command retention window, a
/// busy watch would fill the registry with reports already in the conversation.
#[tokio::test]
async fn a_watch_run_is_delivered_once_and_pruned_while_its_watch_runs_on() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let mut removed = push_watch_with_a_report(&agent);
    assert_eq!(
        removed.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    let before = agent.message_count();
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(agent.message_count(), before + 1, "one delivery");
    assert!(
        agent
            .messages()
            .last()
            .and_then(|m| m.content.as_deref())
            .unwrap_or_default()
            .contains("a message arrived")
    );
    assert_eq!(background_ids(&agent), vec![81], "only the watch is left");
    assert!(agent.has_running_background_work(), "and it still runs");
    assert_eq!(
        removed.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed),
        "the delivery lets the watch start its next run"
    );
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(agent.message_count(), before + 1, "delivered once");
}

#[tokio::test]
async fn cancelling_a_repeating_watch_ends_it_and_its_unread_report() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let _removed = push_watch_with_a_report(&agent);
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: agent.registry(),
    };
    let out = tool
        .execute(serde_json::json!({"id": 81}), &agent.ctx)
        .await
        .unwrap();
    assert!(out.contains("Cancelled repeating watch #81"), "{out}");
    let before = agent.message_count();
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(agent.message_count(), before, "nothing is delivered");
    assert!(!agent.has_running_background_work());
}

#[tokio::test]
async fn cancelling_one_report_names_the_watch_that_goes_on() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let _removed = push_watch_with_a_report(&agent);
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: agent.registry(),
    };
    let out = tool
        .execute(serde_json::json!({"id": 82}), &agent.ctx)
        .await
        .unwrap();
    assert!(out.contains("`agent_cancel 81`"), "{out}");
    assert!(agent.has_running_background_work(), "the watch runs on");
}

/// Records under its name when it is woken.
struct WakeLog {
    name: &'static str,
    woken: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl std::task::Wake for WakeLog {
    fn wake(self: Arc<Self>) {
        self.woken.lock().unwrap().push(self.name);
    }
}

/// Released first, the watch could start one more run on another thread before
/// the cancel reached it. Both signals wake synchronously, so their order is
/// read off the wakers.
#[tokio::test]
async fn an_abort_cancels_a_repeating_watch_before_it_releases_it() {
    use std::future::Future as _;
    use std::task::{
        Context,
        Waker,
    };

    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let mut removed = push_watch_with_a_report(&agent);
    let cancel = Arc::new(tokio::sync::Notify::new());
    agent.background_tasks().lock().unwrap()[0].cancel_notify = Some(Arc::clone(&cancel));

    let woken = Arc::new(std::sync::Mutex::new(Vec::new()));
    let waker = |name| {
        Waker::from(Arc::new(WakeLog {
            name,
            woken: Arc::clone(&woken),
        }))
    };
    let (on_cancel, on_release) = (waker("cancelled"), waker("released"));
    let mut cancelled = std::pin::pin!(cancel.notified());
    assert!(
        cancelled
            .as_mut()
            .poll(&mut Context::from_waker(&on_cancel))
            .is_pending()
    );
    assert!(
        std::pin::Pin::new(&mut removed)
            .poll(&mut Context::from_waker(&on_release))
            .is_pending()
    );

    agent.abort_background_tasks();
    assert_eq!(*woken.lock().unwrap(), ["cancelled", "released"]);
}

/// Push a finished, already-delivered command row — the shape
/// `drain_background` prunes by the command retention window and nothing
/// else, so a test can age it without sleeping.
fn push_finished_command(agent: &Agent, id: u64, finished_at: std::time::SystemTime) {
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Command,
            label: format!("shell: #{id}"),
            done: true,
            delivered: true,
            result: Some("done".to_string()),
            finished_at: Some(finished_at),
            ..Default::default()
        });
}

fn background_ids(agent: &Agent) -> Vec<u64> {
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect()
}

fn ago(secs: u64) -> std::time::SystemTime {
    std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(secs))
        .expect("the system clock is after 1970")
}

/// The finished-command window is the configured one: a row older than the
/// ten minutes it used to be fixed at is kept under the shipped default, and
/// a short configured window prunes a row that default would still hold.
#[tokio::test]
async fn a_command_row_is_pruned_only_past_the_configured_window() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    assert_eq!(
        agent.registry.command_retention_window(),
        std::time::Duration::from_secs(crate::DEFAULT_RETENTION_COMMAND_PURGE_AFTER),
        "startup resolves the window from the config"
    );
    push_finished_command(&agent, 1, ago(11 * 60));
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(
        background_ids(&agent),
        vec![1],
        "the default week holds a row that outlived the old ten minutes"
    );

    let mut agent = Agent::new(AgentConfig {
        retention_command_purge_after: Some(60),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        agent.registry.command_retention_window(),
        std::time::Duration::from_secs(60)
    );
    push_finished_command(&agent, 2, ago(61));
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(
        background_ids(&agent),
        Vec::<u64>::new(),
        "a row older than the configured window is pruned"
    );
}

/// `0` and an unset `retention_command_purge_after` both disable the purge: a
/// finished command's row stays however old it is.
#[tokio::test]
async fn a_zero_or_unset_command_window_keeps_the_row() {
    for never in [Some(0), None] {
        let mut agent = Agent::new(AgentConfig {
            retention_command_purge_after: never,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            agent.registry.command_retention_window(),
            std::time::Duration::MAX,
            "a disabled purge ({never:?}) is the never-purge sentinel"
        );
        push_finished_command(&agent, 1, ago(10 * 365 * 24 * 60 * 60));
        agent.drain_background(&mut |_| {}).await;
        assert_eq!(
            background_ids(&agent),
            vec![1],
            "a disabled purge ({never:?}) never drops the row"
        );
    }
}

/// The registry prune applies each kind's window: a cancelled command stays
/// inside it, a running command is never pruned however stale its timestamp,
/// a delivered command without one goes as before, a finished sub-agent stays
/// inside its own window, and one whose window has passed is pruned on
/// delivery like it always was. A cancelled sub-agent is pruned at once — the
/// window is for steering, and a cancelled run cannot be steered.
#[tokio::test]
async fn drain_background_retains_only_unexpired_commands() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    // Past the configured sub-agent window, whatever default the build uses.
    let long_ago = crate::turn_state::settled_past(agent.registry.retention_window());
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        // Cancelled just now: cancelled entries are never delivered, but the
        // command itself keeps the same window a finished one has.
        v.push(hrdr_tools::BackgroundTask {
            id: 1,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "verify: cancelled".to_string(),
            done: true,
            cancelled: true,
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
        // Running, with a stale timestamp: age alone never prunes it.
        v.push(hrdr_tools::BackgroundTask {
            id: 2,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "watch: running".to_string(),
            done: false,
            finished_at: Some(long_ago),
            ..Default::default()
        });
        // Finished and delivered with no timestamp: no window to sit in.
        v.push(hrdr_tools::BackgroundTask {
            id: 3,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "shell: legacy".to_string(),
            done: true,
            delivered: true,
            result: Some("done".to_string()),
            ..Default::default()
        });
        // A sub-agent finished just now: delivered, then retained so one more
        // prompt can reach it.
        v.push(hrdr_tools::BackgroundTask {
            id: 4,
            label: "explorer: x".to_string(),
            done: true,
            result: Some("found it".to_string()),
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
        // A sub-agent whose window has passed: delivered and pruned.
        v.push(hrdr_tools::BackgroundTask {
            id: 5,
            label: "explorer: old".to_string(),
            done: true,
            result: Some("old news".to_string()),
            finished_at: Some(long_ago),
            ..Default::default()
        });
        // A cancelled sub-agent, finished just now: it cannot be steered and
        // its report is never delivered, so the retention window holds nothing
        // and it is pruned at once.
        v.push(hrdr_tools::BackgroundTask {
            id: 6,
            label: "explorer: cancelled".to_string(),
            done: true,
            cancelled: true,
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
    }
    agent.drain_background(&mut |_| {}).await;
    let ids: Vec<u64> = agent
        .background_tasks()
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(
        ids,
        vec![1, 2, 4],
        "the retained commands and the retained sub-agent survive; the \
             cancelled sub-agent does not"
    );
    let delivered: String = agent
        .messages()
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        delivered.contains("#4") && delivered.contains("#5"),
        "both sub-agents were delivered, the expired one before being pruned"
    );
}

/// A settled sub-agent's row is pruned once its window has passed — unless the
/// registry still holds that run as addressable. A continuation waiting for a
/// cap slot is exactly that: the row's `done`/`finished_at` still describe the
/// stretch that already settled, while the task holds the entry and is about
/// to publish the next stretch's report into that very row. Pruning it drops
/// the report silently, so a still-addressable run keeps its row.
#[tokio::test]
async fn drain_background_keeps_the_row_of_a_still_addressable_run() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let long_ago = crate::turn_state::settled_past(agent.registry.retention_window());
    {
        let reg = agent.background_tasks();
        let mut v = reg.lock().unwrap();
        for id in [1, 2] {
            v.push(hrdr_tools::BackgroundTask {
                id,
                label: format!("explorer: {id}"),
                done: true,
                delivered: true,
                result: Some(format!("report {id}")),
                finished_at: Some(long_ago),
                ..Default::default()
            });
        }
    }
    // Row #1's task is still retaining its entry (the steered continuation is
    // waiting for a slot); row #2's run was released when its window closed.
    agent.registry.with(|v| {
        let key = agent.registry.next_id();
        v.push(AgentEntry {
            key,
            bg_id: Some(1),
            tool_id: None,
            label: "explorer: 1".to_string(),
            profile: None,
            model: String::new(),
            provider: None,
            base_url: String::new(),
            effort: None,
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: hrdr_tools::SandboxMode::None,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage: crate::AgentUsage::default(),
            events: registry::event_log(),
            stamp: std::sync::Arc::new(crate::StampSource::new()),
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: TurnStats::default(),
            agent: crate::AgentState::Loaded(AgentHandle::new(
                Agent::new(AgentConfig::default()).unwrap(),
            )),
            mailbox: crate::Mailbox::new(),
            running: false,
            compacting: false,
            done: true,
            delivered: true,
            pinned: false,
            transcript: None,
            transcript_dir: None,
            transcript_stem: None,
            restored: None,
            retention: crate::Retention {
                finished_at: Some(long_ago),
                linger: Some(Arc::new(tokio::sync::Notify::new())),
                ..Default::default()
            },
            peer_access: false,
            residency: None,
        });
    });

    agent.drain_background(&mut |_| {}).await;
    let ids: Vec<u64> = agent
        .background_tasks()
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(
        ids,
        vec![1],
        "the addressable run keeps its row past the first window; the released \
             one's row is pruned"
    );
}

/// Cancelling a background command ends what its TODO items waited on, and
/// the cancel is the only report the agent gets, so it names them for
/// reassessment.
#[tokio::test]
async fn task_cancel_of_a_watch_names_the_items_waiting_on_it() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 81,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Watch,
            label: "watch: ci".to_string(),
            ..Default::default()
        });
    *agent.todos().lock().unwrap() = vec![hrdr_tools::TodoItem {
        content: "confirm the release published".to_string(),
        id: 5,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: Some(81),
    }];
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: agent.registry(),
    };
    let out = tool
        .execute(serde_json::json!({"id": 81}), &agent.ctx)
        .await
        .unwrap();
    assert!(out.contains("Cancelled background command #81"), "{out}");
    assert!(out.contains("#5 confirm the release published"), "{out}");
}

/// `task_cancel` stops a background watch command: the subprocess is
/// terminated before completing, nothing is delivered, and the cancelled
/// entry is kept for the same retention window a finished one gets.
#[tokio::test]
async fn task_cancel_stops_a_watch_and_says_so() {
    let Some(shell) = hrdr_tools::Shell::detect() else {
        return;
    };
    const WATCH_TIMEOUT_SECS: u64 = 60;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    agent.ctx.enforce_timeout_floor = false;
    let counter = dir.path().join("count");
    // Writes "2" immediately, then sleeps 30s before writing "3" — we
    // cancel while it sleeps and confirm "3" is never written.
    let command = match shell {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => {
            let normalized = counter.to_string_lossy().replace('\\', "/");
            let counter_arg = shell_words::quote(&normalized);
            format!("echo 2 > {counter_arg}; sleep 30; echo 3 > {counter_arg}")
        }
        hrdr_tools::Shell::PowerShell => {
            let counter_arg = shell.quote(&counter.to_string_lossy());
            format!(
                "$p = {counter_arg}; \
                     [System.IO.File]::WriteAllText($p, '2', [System.Text.UTF8Encoding]::new($false)); \
                     Start-Sleep -Seconds 30; \
                     [System.IO.File]::WriteAllText($p, '3', [System.Text.UTF8Encoding]::new($false))"
            )
        }
    };
    let ack = hrdr_tools::ShellTool::new(shell)
        .execute(
            serde_json::json!({
                "command": command,
                "background": true,
                "type": "watch",
                "timeout_secs": WATCH_TIMEOUT_SECS,
            }),
            &agent.ctx,
        )
        .await
        .unwrap();
    let id: u64 = ack
        .split('#')
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|s| s.parse().ok())
        .expect("an id in the ack");
    // Wait until the subprocess has started and written "2", then cancel.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(WATCH_TIMEOUT_SECS);
    loop {
        let c = std::fs::read_to_string(&counter)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if c >= 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the background command never wrote counter; entry log: {}",
            agent
                .background_tasks()
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.log.clone())
                .unwrap_or_else(|| "(entry gone)".to_string())
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: agent.registry(),
    };
    let out = tool
        .execute(serde_json::json!({"id": id}), &agent.ctx)
        .await
        .unwrap();
    assert!(out.contains("Cancelled background command"), "{out}");
    // The subprocess was killed: counter stays at 2.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let c = std::fs::read_to_string(&counter)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    assert_eq!(c, 2, "the cancelled command kept running");
    // Nothing is delivered: drain adds no message for a cancelled entry, and
    // the entry stays in the retention window a finished one gets.
    let before = agent.message_count();
    agent.drain_background(&mut |_| {}).await;
    assert_eq!(
        agent.message_count(),
        before,
        "a cancelled background command is never delivered"
    );
    assert!(
        agent
            .background_tasks()
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == id && t.cancelled && t.finished_at.is_some()),
        "the cancelled entry is retained with its cancel time"
    );
}

#[tokio::test]
async fn drain_steering_injects_messages_and_signals() {
    let cfg = AgentConfig::default();
    let mut agent = Agent::new(cfg).unwrap();
    let mailbox = crate::Mailbox::new();
    mailbox.send(crate::Envelope::user(crate::Steer::plain(
        "use ripgrep instead",
    )));
    mailbox.send(crate::Envelope::user(crate::Steer::plain(
        "and skip the tests",
    )));
    assert!(Agent::has_steering(&mailbox));

    let mut events = Vec::new();
    agent
        .drain_steering(&mailbox, &mut |e| events.push(e))
        .await;

    // The mailbox merges two adjacent human messages into one queued turn, so
    // the pair arrives as a single user message carrying both, in order —
    // stamped with an entry-time timestamp like every user-role turn (they go
    // through the same `push_user_message` chokepoint), and tagged `User`: a
    // steer is the user speaking, so it counts as a real turn boundary…
    let msgs = agent.messages();
    let last = msgs[msgs.len() - 1].content.as_deref().unwrap();
    assert!(
        last.starts_with('[') && last.ends_with("] use ripgrep instead\nand skip the tests"),
        "{last:?}"
    );
    assert!(msgs[msgs.len() - 1].role == Role::User);
    assert_eq!(msgs[msgs.len() - 1].origin, MessageOrigin::User);
    // …a Steered event fires carrying the raw (unstamped) text the frontend
    // displays…
    let steered: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Steered(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(steered, ["use ripgrep instead\nand skip the tests"]);
    // …and the queue is drained.
    assert!(!Agent::has_steering(&mailbox));
}

/// The drain walks **every** queued envelope, in order. A human burst folds
/// into one queued turn, so this mixes a peer in: peer entries never merge, and
/// the batch path has to deliver each with its own provenance.
#[tokio::test]
async fn drain_steering_delivers_each_non_merged_envelope_with_its_provenance() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let mailbox = crate::Mailbox::new();
    let peer = crate::PeerIdentity {
        session_id: "peer-session".into(),
        session_name: "audit".into(),
        cwd: "/repo".into(),
        agent: "reviewer".into(),
        machine: None,
        fingerprint: None,
        harness: None,
    };
    for envelope in [
        crate::Envelope::user(crate::Steer::plain("human one")),
        crate::Envelope::peer(crate::PeerMessage {
            sender: peer.clone(),
            body: "peer one".into(),
            content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        }),
        crate::Envelope::user(crate::Steer::plain("human two")),
    ] {
        assert_eq!(
            mailbox.send(envelope),
            crate::messaging::SendStatus::Accepted
        );
    }
    assert_eq!(mailbox.len(), 3, "nothing merged: peer boundaries hold");

    let mut events = Vec::new();
    assert!(
        agent
            .drain_steering(&mailbox, &mut |e| events.push(e))
            .await,
        "the drain delivered the batch"
    );
    assert!(!Agent::has_steering(&mailbox), "the whole batch is drained");

    // Every envelope reached history, in order and with its own provenance.
    let delivered: Vec<(MessageOrigin, String)> = agent
        .messages()
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| (m.origin, m.content.clone().unwrap_or_default()))
        .collect();
    assert_eq!(delivered.len(), 3, "one message per envelope");
    assert_eq!(delivered[0].0, MessageOrigin::User);
    assert!(
        delivered[0].1.ends_with("] human one"),
        "{:?}",
        delivered[0].1
    );
    assert_eq!(delivered[1].0, MessageOrigin::Peer);
    assert!(delivered[1].1.contains("peer one"), "{:?}", delivered[1].1);
    assert_eq!(delivered[2].0, MessageOrigin::User);
    assert!(
        delivered[2].1.ends_with("] human two"),
        "{:?}",
        delivered[2].1
    );

    // The humans announce delivery as steers; the peer announces its sender.
    let steered: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Steered(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(steered, ["human one", "human two"]);
    let announced: Vec<&crate::PeerIdentity> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::PeerDelivered { sender, .. } => Some(sender),
            _ => None,
        })
        .collect();
    assert_eq!(announced, [&peer]);
}

#[test]
fn background_abort_clears_handles() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let cfg = AgentConfig::default();
        let mut agent = Agent::new(cfg).unwrap();
        // Inject a fake long-running handle.
        {
            let h = tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await
            });
            if let Ok(mut v) = agent.bg_handles.lock() {
                v.push((1, h));
            }
        }
        assert_eq!(agent.bg_handle_count(), 1);
        agent.abort_background_tasks();
        assert_eq!(agent.bg_handle_count(), 0, "abort drains the handle list");
    });
}

#[tokio::test]
async fn background_task_panic_sets_done_with_error() {
    use std::sync::{
        Arc,
        Mutex,
    };
    let registry: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>> = Arc::new(Mutex::new(Vec::new()));
    let handles = super::bg_handles();
    // We can't actually run a sub-agent in unit tests (no server), so we
    // simulate the catch_unwind-based structure directly.
    let reg_clone = registry.clone();
    let id: u64 = 99;
    registry.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id,
        tool_id: None,
        label: "panic-test".to_string(),
        log: String::new(),
        done: false,
        result: None,
        delivered: false,
        ..Default::default()
    });
    // Build the flattened catch_unwind structure manually.
    let handle = tokio::spawn(async move {
        let result = std::panic::AssertUnwindSafe(async move {
            panic!("deliberate test panic");
        })
        .catch_unwind()
        .await;
        let final_result = match result {
            Ok(s) => s,
            Err(panic_err) => {
                let msg = panic_err
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic_err.downcast_ref::<String>().map(|s| s.as_str()))
                    .unwrap_or("(unknown panic)");
                format!("(background task panicked: {msg})")
            }
        };
        if let Ok(mut v) = reg_clone.lock()
            && let Some(t) = v.iter_mut().find(|t| t.id == id)
        {
            t.done = true;
            t.result = Some(final_result);
        }
    });
    handles.lock().unwrap().push((id, handle));
    // Wait for the task to settle.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let v = registry.lock().unwrap();
    let t = v.iter().find(|t| t.id == id).unwrap();
    assert!(t.done, "done must be set even after inner panic");
    assert!(
        t.result.as_deref().unwrap_or_default().contains("panicked"),
        "result should mention the panic"
    );
}

#[test]
fn background_abort_cleans_up_registry_and_live() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let cfg = AgentConfig::default();
        let mut agent = Agent::new(cfg).unwrap();
        let id: u64 = 42;
        // Inject a fake handle.
        {
            let h = tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await
            });
            if let Ok(mut v) = agent.bg_handles.lock() {
                v.push((id, h));
            }
        }
        // Inject a matching background registry entry.
        if let Ok(mut v) = agent.ctx.background_tasks.lock() {
            v.push(hrdr_tools::BackgroundTask {
                id,
                tool_id: None,
                label: "test".to_string(),
                log: String::new(),
                done: false,
                result: None,
                delivered: false,
                ..Default::default()
            });
        }
        // Inject a matching live-subagent entry (background kind).
        agent.registry.with(|v| {
            let entry_key = agent.registry.next_id();
            v.push(AgentEntry {
                key: entry_key,
                bg_id: Some(id),
                tool_id: None,
                label: "bg-test".to_string(),
                profile: None,
                model: String::new(),
                provider: None,
                base_url: String::new(),
                effort: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox: hrdr_tools::SandboxMode::None,
                todos: Default::default(),
                goal: Default::default(),
                background_tasks: Default::default(),
                usage: crate::AgentUsage::default(),
                events: registry::event_log(),
                stamp: std::sync::Arc::new(crate::StampSource::new()),
                reasoning_open: false,
                pending_notices: Vec::new(),
                turn: TurnStats::default(),
                agent: crate::AgentState::Loaded(AgentHandle::new(
                    Agent::new(AgentConfig::default()).unwrap(),
                )),
                mailbox: crate::Mailbox::new(),
                running: true,
                compacting: false,
                done: false,
                delivered: false,
                pinned: false,
                transcript: None,
                transcript_dir: None,
                transcript_stem: None,
                restored: None,
                retention: Default::default(),
                peer_access: false,
                residency: None,
            });
        });
        // Also register the main entry so we can verify it survives.
        agent.registry.register_session(
            AgentHandle::new(Agent::new(AgentConfig::default()).unwrap()),
            crate::Mailbox::new(),
            String::new(),
            None,
            String::new(),
            crate::AgentUsage::default(),
        );

        assert_eq!(agent.bg_handle_count(), 1);
        assert_eq!(
            agent.ctx.background_tasks.lock().unwrap().len(),
            1,
            "background registry has the entry"
        );
        assert_eq!(agent.registry.len(), 2, "live has main + background entry");

        agent.abort_background_tasks();

        assert_eq!(agent.bg_handle_count(), 0, "handles are drained");
        assert!(
            agent.ctx.background_tasks.lock().unwrap().is_empty(),
            "background registry is cleaned up"
        );
        assert_eq!(agent.registry.len(), 1, "only the main entry survives");
        // The surviving entry is the main one.
        agent.registry.with(|v| {
            assert_eq!(v[0].key, MAIN_KEY, "main entry is retained");
        });
    });
}

#[test]
fn clear_removes_all_background_entries_keeps_main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let cfg = AgentConfig::default();
        let mut agent = Agent::new(cfg).unwrap();
        // Inject several background entries at different lifecycle stages.
        // Also register the main entry so we can verify it survives.

        // 1. Running background task.
        let id1: u64 = 1;
        {
            let h = tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await
            });
            if let Ok(mut v) = agent.bg_handles.lock() {
                v.push((id1, h));
            }
        }
        if let Ok(mut v) = agent.ctx.background_tasks.lock() {
            v.push(hrdr_tools::BackgroundTask {
                id: id1,
                tool_id: None,
                label: "running".to_string(),
                log: String::new(),
                done: false,
                result: None,
                delivered: false,
                ..Default::default()
            });
        }

        // 2. Finished but undelivered background task (handle already reaped).
        let id2: u64 = 2;
        if let Ok(mut v) = agent.ctx.background_tasks.lock() {
            v.push(hrdr_tools::BackgroundTask {
                id: id2,
                tool_id: None,
                label: "finished".to_string(),
                log: String::new(),
                done: true,
                result: Some("done".to_string()),
                delivered: false,
                ..Default::default()
            });
        }

        // Inject background live entries for both.
        let add_bg_live = |v: &mut Vec<AgentEntry>, bg_id: u64| {
            let key = agent.registry.next_id();
            v.push(AgentEntry {
                key,
                bg_id: Some(bg_id),
                tool_id: None,
                label: "bg".to_string(),
                profile: None,
                model: String::new(),
                provider: None,
                base_url: String::new(),
                effort: None,
                auto_compact: true,
                compaction_reserved: 0,
                auto_compact_at: None,
                sandbox: hrdr_tools::SandboxMode::None,
                todos: Default::default(),
                goal: Default::default(),
                background_tasks: Default::default(),
                usage: crate::AgentUsage::default(),
                events: registry::event_log(),
                stamp: std::sync::Arc::new(crate::StampSource::new()),
                reasoning_open: false,
                pending_notices: Vec::new(),
                turn: TurnStats::default(),
                agent: crate::AgentState::Loaded(AgentHandle::new(
                    Agent::new(AgentConfig::default()).unwrap(),
                )),
                mailbox: crate::Mailbox::new(),
                running: bg_id == id1,
                compacting: false,
                done: bg_id == id2,
                delivered: false,
                pinned: false,
                transcript: None,
                transcript_dir: None,
                transcript_stem: None,
                restored: None,
                retention: Default::default(),
                peer_access: false,
                residency: None,
            });
        };
        agent.registry.with(|v| {
            add_bg_live(v, id1);
            add_bg_live(v, id2);
        });

        // Register the main entry.
        agent.registry.register_session(
            AgentHandle::new(Agent::new(AgentConfig::default()).unwrap()),
            crate::Mailbox::new(),
            String::new(),
            None,
            String::new(),
            crate::AgentUsage::default(),
        );

        assert_eq!(agent.registry.len(), 3, "main + 2 bg entries");

        agent.clear();

        assert_eq!(agent.bg_handle_count(), 0, "handles are drained");
        assert!(
            agent.ctx.background_tasks.lock().unwrap().is_empty(),
            "all background registry entries removed"
        );
        assert_eq!(
            agent.registry.len(),
            1,
            "only the main entry survives clear"
        );
        agent.registry.with(|v| {
            assert_eq!(v[0].key, MAIN_KEY, "main entry is retained");
        });
    });
}

// ---- bg_handle_count reaping ----

#[test]
fn bg_handle_count_reaps_finished_handles() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let cfg = AgentConfig::default();
        let agent = Agent::new(cfg).unwrap();
        // Inject a handle that finishes immediately.
        {
            let h = tokio::spawn(async {});
            if let Ok(mut v) = agent.bg_handles.lock() {
                v.push((99, h));
            }
        }
        // Let the spawned task finish.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        // bg_handle_count must reap the finished handle and return 0.
        assert_eq!(
            agent.bg_handle_count(),
            0,
            "bg_handle_count must reap finished handles"
        );
    });
}

/// A tool call runs in a task of its own, which the abort of its sub-agent's
/// worker does not wait for: what it registers after that must not start.
#[tokio::test]
async fn a_command_registered_after_its_sub_agent_was_stopped_never_starts() {
    let Some(python) = hrdr_test_support::probe_python() else {
        return;
    };
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let mut sub = Agent::new(AgentConfig::default()).unwrap();
    sub.attach_live(agent.registry(), 7);
    let ctx = sub.ctx.clone();
    let worker = tokio::spawn(std::future::pending::<()>());
    let ended = worker.abort_handle();
    agent.bg_handles.lock().unwrap().push((2, worker));

    agent.abort_background_tasks();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !ended.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker ends");
    assert_no_command_starts(&ctx, python).await;
}

/// A clear keeps the agent: what a call made before it registers afterwards
/// does not start, and a later call starts as usual.
#[tokio::test]
async fn a_command_registered_by_a_call_from_before_a_clear_never_starts() {
    let Some(python) = hrdr_test_support::probe_python() else {
        return;
    };
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let call = agent.ctx.clone();

    agent.clear();

    assert_no_command_starts(&call, python).await;
    // A call made after the clear starts its own, and so does one that takes
    // its gate from the registry.
    assert!(!agent.registry().background_gate().is_closed());
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let mut cmd = tokio::process::Command::new(python);
    cmd.args(["-c", "import sys; open(sys.argv[1], 'w')"])
        .arg(&marker);
    hrdr_tools::start_background_command(
        &agent.ctx,
        hrdr_tools::BackgroundCommand {
            cmd,
            command: "later".to_string(),
            timeout: std::time::Duration::from_secs(30),
            raised_from: None,
            keep_ansi: false,
            command_type: hrdr_tools::ShellCommandType::Normal,
            repeat: None,
            tool_id: None,
            user_started: false,
        },
    );
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !marker.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the later command runs");
}

/// The same for the session agent's own list, once that agent is replaced.
#[tokio::test]
async fn a_command_registered_after_its_agent_was_retired_never_starts() {
    let Some(python) = hrdr_test_support::probe_python() else {
        return;
    };
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let ctx = agent.ctx.clone();
    let registry = agent.registry();

    crate::AgentHandle::new(agent).retire_background_work();

    assert!(registry.background_gate().is_closed());
    assert_no_command_starts(&ctx, python).await;
}

/// Start a command through `ctx` as a late tool call would, and check that it
/// gets no row and never runs.
async fn assert_no_command_starts(ctx: &hrdr_tools::ToolContext, python: &str) {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    // Everything the call starts holds the list until it is over.
    let holders = Arc::strong_count(&ctx.background_tasks);
    let mut cmd = tokio::process::Command::new(python);
    cmd.args(["-c", "import sys; open(sys.argv[1], 'w')"])
        .arg(&marker);
    let call = ctx.clone();
    tokio::spawn(async move {
        hrdr_tools::start_background_command(
            &call,
            hrdr_tools::BackgroundCommand {
                cmd,
                command: "late".to_string(),
                timeout: std::time::Duration::from_secs(30),
                raised_from: None,
                keep_ansi: false,
                command_type: hrdr_tools::ShellCommandType::Normal,
                repeat: None,
                tool_id: None,
                user_started: false,
            },
        );
    })
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while Arc::strong_count(&ctx.background_tasks) > holders {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the call is over");

    assert!(ctx.background_tasks.lock().unwrap().is_empty());
    assert!(!marker.exists(), "the command ran");
}

/// The registry keeps a sub-agent's list only while something can add to it or
/// runs from it, so an ended sub-agent's finished rows go with it.
#[test]
fn an_ended_sub_agent_leaves_no_background_list_behind() {
    let registry = AgentRegistry::new();
    let mut sub = Agent::new(AgentConfig::default()).unwrap();
    sub.attach_live(registry.clone(), 7);
    push_finished_command(&sub, 1, std::time::SystemTime::now());
    assert_eq!(registry.delegated_background().len(), 1);

    drop(sub);

    assert!(registry.delegated_background().is_empty());
}
