use super::super::*;
use hrdr_tools::Tool;

/// A real PNG header plus filler, so the byte sniffer accepts it and the
/// size is ours to choose.
fn png_bytes(pad: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.resize(v.len() + pad, 0);
    v
}

/// A `task` tool over `cfg`, built the way `Agent::new` builds one.
fn task_tool(cfg: AgentConfig) -> SubagentTool {
    let runtime = crate::new_delegation_runtime(&cfg, &crate::ResolvedModel::from_config(&cfg));
    SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(std::sync::Mutex::new(0.0f64)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        AgentRegistry::new(),
    )
}

/// A config that will spawn read-only sub-agents in `cwd` on a named model.
fn cfg_in(cwd: &std::path::Path) -> AgentConfig {
    AgentConfig {
        model: "openai://gpt-main".parse().expect("a model ref"),
        cwd: cwd.to_path_buf(),
        read_only: true,
        ..Default::default()
    }
}

/// `agent` is in the schema only when profiles are configured, but a
/// profile name sent without any still gets the tool's own refusal, not
/// the registry's unknown-key one.
#[tokio::test]
async fn a_profile_name_with_no_profiles_configured_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = hrdr_tools::ToolRegistry::new();
    registry.register(Arc::new(task_tool(cfg_in(dir.path()))));
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let err = registry
        .execute(
            "agent",
            serde_json::json!({"prompt": "look around", "agent": "reviewer"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown subagent 'reviewer'"), "{err}");
}

/// Every way an `attachments` entry can be unusable, refused with a message
/// that names the path and what was wrong with it — and, in every case, with
/// **nothing spawned**. A sub-agent briefed to look at a picture it was never
/// handed does the wrong work confidently; the tool error is the last place
/// that can still say so, so it has to be legible enough to correct.
#[tokio::test]
async fn a_file_that_cannot_be_attached_fails_the_call_and_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "plain text").unwrap();
    std::fs::write(dir.path().join("liar.png"), "not a png at all").unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
    let tool = task_tool(cfg_in(dir.path()));
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    // (path or JSON value, the substrings the model must be told)
    let cases: Vec<(serde_json::Value, Vec<&str>)> = vec![
        // Missing.
        (
            serde_json::json!(["gone.png"]),
            vec!["can't attach gone.png", "can't open", "gone.png"],
        ),
        // A real file, but not a type that can be attached — and the reason
        // says the extension was never the question.
        (
            serde_json::json!(["notes.txt"]),
            vec![
                "can't attach notes.txt",
                "not PNG, JPEG, GIF, WebP or PDF",
                "extension is never consulted",
            ],
        ),
        // …including one whose name claims otherwise.
        (
            serde_json::json!(["liar.png"]),
            vec!["can't attach liar.png", "leading bytes"],
        ),
        // A secret file is refused here exactly as `read` refuses it.
        (
            serde_json::json!([".env"]),
            vec![
                "can't attach .env",
                "secret/credential files are off-limits",
            ],
        ),
        // The wrong shape entirely.
        (
            serde_json::json!("shot.png"),
            vec!["`attachments` takes an array of file paths"],
        ),
        (
            serde_json::json!([""]),
            vec!["every `attachments` entry is one file path"],
        ),
        (
            serde_json::json!([7]),
            vec!["every `attachments` entry is one file path"],
        ),
    ];

    for (attachments, expected) in cases {
        let err = tool
            .execute(
                serde_json::json!({"prompt": "look", "attachments": attachments}),
                &ctx,
            )
            .await
            .expect_err("an unusable attachment must fail the call")
            .to_string();
        for want in expected {
            assert!(err.contains(want), "{attachments}: {err}");
        }
        assert_eq!(
            tool.bg_handles.lock().unwrap().len(),
            0,
            "{attachments}: nothing may be spawned when the attachment is refused"
        );
        assert!(
            ctx.background_tasks.lock().unwrap().is_empty(),
            "{attachments}: and no task row is left behind"
        );
    }
}

/// **The attach path is a read path, so the sandbox judges it.** A jailed
/// agent may attach only what it may read, enforced through the same
/// `resolve_read` the `read` tool calls — otherwise this argument would be a
/// second way to get a confined agent's forbidden file in front of a model.
///
/// Jail strips `task` and `session_message` from the tool set today
/// (`cap_to_jail_set`), so no jailed agent can reach this in production. That
/// is what makes the check cheap to keep and expensive to leave out: it is
/// the difference between the confinement holding by construction and holding
/// only for as long as nobody grants a jailed agent a `task`.
#[test]
fn a_confined_agent_can_attach_only_what_it_may_read() {
    let root = tempfile::tempdir().unwrap();
    let root = hrdr_tools::canonicalize_nearest(root.path());
    let inside = root.join("audited");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::write(inside.join("in.png"), png_bytes(32)).unwrap();
    std::fs::write(root.join("out.png"), png_bytes(32)).unwrap();

    let mut ctx = hrdr_tools::ToolContext::new(&inside);
    ctx.sandbox = Arc::new(hrdr_tools::SandboxPolicy::for_agent(
        hrdr_tools::SandboxMode::Jail,
        &inside,
        &[],
    ));

    // Inside its readable root: attached.
    let ok = attachments_arg(
        &serde_json::json!({"attachments": ["in.png"]}),
        &ctx,
        "some-model",
        None,
    )
    .expect("a file inside the jail attaches");
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].filename(), "in.png");

    // One directory up: refused, with the sandbox's own words.
    let err = attachments_arg(
        &serde_json::json!({"attachments": ["../out.png"]}),
        &ctx,
        "some-model",
        None,
    )
    .expect_err("a jailed agent must not attach outside its readable roots")
    .to_string();
    assert!(err.contains("sandbox: refusing to read"), "{err}");

    // And the same file is attachable by an unconfined agent — proving the
    // refusal above is the sandbox talking, not a broken path.
    let ctx = hrdr_tools::ToolContext::new(&inside);
    assert_eq!(
        attachments_arg(
            &serde_json::json!({"attachments": ["../out.png"]}),
            &ctx,
            "some-model",
            None,
        )
        .expect("unconfined, it reads fine")
        .len(),
        1
    );
}

/// **The size ceiling is checked before anything is spawned**, by calling the
/// very gate the sub-agent's own request would hit — so the model learns
/// about its 40 MB PDF from this tool result, not from a run that dies at its
/// first request several rounds later.
#[tokio::test]
async fn an_oversized_attachment_is_refused_before_the_sub_agent_starts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("big.png"), png_bytes(4096)).unwrap();
    let mut cfg = cfg_in(dir.path());
    // The user's own ceiling, in base64 bytes — well under the file.
    cfg.max_attachment_bytes = Some(512);
    let tool = task_tool(cfg);
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    let err = tool
        .execute(
            serde_json::json!({"prompt": "look", "attachments": ["big.png"]}),
            &ctx,
        )
        .await
        .expect_err("over the configured ceiling")
        .to_string();
    assert!(err.contains("big.png"), "{err}");
    assert!(
        err.contains("over the 512-byte per-attachment limit"),
        "the gate's own words, naming the configured value: {err}"
    );
    assert!(
        err.contains("Nothing was queued or started"),
        "and the model is told the delegation did not happen: {err}"
    );
    assert!(
        tool.bg_handles.lock().unwrap().is_empty(),
        "which is only true because it did not"
    );

    // The same file with no ceiling configured: fine.
    let tool = task_tool(cfg_in(dir.path()));
    assert!(
        attachments_arg(
            &serde_json::json!({"attachments": ["big.png"]}),
            &ctx,
            tool.base.model.model(),
            None,
        )
        .is_ok(),
        "the refusal above was the ceiling, not the file"
    );
}

/// **A sub-agent may run a different model from yours, and it might not have
/// eyes.** `task` takes a `model` argument, so an image can be delegated to
/// a text-only model — which the request gate would refuse when the run
/// makes its first request, by which point a slot is taken, a run is
/// started, and the parent hears about it several rounds later as a failed
/// task. Asked and answered here instead, against the model the delegation
/// actually resolved to, where the parent can pick another model or drop the
/// file.
///
/// The refusal is the gate's own, so it cannot be stricter than the request:
/// a model whose modalities nothing knows (`None` — no catalog cached, or an
/// endpoint the catalog has never heard of) is allowed through here exactly
/// as it is allowed through there.
#[test]
fn an_image_bound_for_a_text_only_sub_agent_is_refused_at_delegation_time() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), png_bytes(64)).unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let args = serde_json::json!({"attachments": ["shot.png"]});

    let text_only = ["text".to_string()];
    let err = attachments_arg_against(&args, &ctx, "eyeless-1", Some(&text_only), None)
        .expect_err("a text-only sub-agent cannot be shown a picture")
        .to_string();
    assert!(
        err.contains("model eyeless-1 does not accept image/png input"),
        "named, so the parent knows which model to change: {err}"
    );
    assert!(
        err.contains("Nothing was queued or started"),
        "and that the delegation did not happen: {err}"
    );

    // A model that DOES take images, and one nothing knows about: both fine.
    let sighted = ["text".to_string(), "image".to_string()];
    assert!(attachments_arg_against(&args, &ctx, "eyed-1", Some(&sighted), None).is_ok());
    assert!(
        attachments_arg_against(&args, &ctx, "who-knows", None, None).is_ok(),
        "an unlisted model is allowed through here exactly as at the request gate"
    );
}

/// A registered sub-agent addressable as `task#bg_id`, running or not.
/// Returns its frontend key.
fn register_probe(live: &AgentRegistry, bg_id: u64, running: bool) -> u64 {
    let key = live.next_id();
    live.register(crate::AgentEntry {
        key,
        bg_id: Some(bg_id),
        tool_id: None,
        label: "probe".to_string(),
        profile: None,
        model: "some-model".to_string(),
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
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: TurnStats::default(),
        agent: Some(AgentHandle::new(
            Agent::new(AgentConfig::default()).unwrap(),
        )),
        mailbox: Mailbox::new(),
        running,
        compacting: false,
        // A finished run is done, and its answer already reached the parent
        // — the state `session_message` meets when it is too late to steer.
        done: !running,
        delivered: !running,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    key
}

/// A running sub-agent can be handed a picture mid-run: `session_message` reads
/// the file and queues it on the very queue that agent's `run` is draining,
/// labelled so the sub-agent can tell which file it is looking at.
#[tokio::test]
async fn a_steer_carries_its_attachments_to_the_running_sub_agent() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), png_bytes(64)).unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 42, true);
    let tool = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    let ack = tool
        .execute(
            serde_json::json!({"target": "task#42", "message": "here is the failure", "attachments": ["shot.png"]}),
            &ctx,
        )
        .await
        .expect("the steer is queued");
    assert!(
        ack.contains("Queued instruction for background task #42"),
        "{ack}"
    );

    let queued = live.with(|v| {
        v.iter()
            .find(|e| e.key == key)
            .and_then(|e| e.mailbox.try_recv())
            .expect("the message reached the sub-agent's queue")
            .body
    });
    assert_eq!(queued.attachments.len(), 1);
    assert_eq!(queued.attachments[0].filename(), "shot.png");
    assert_eq!(
        queued.attachments[0].media_type(),
        hrdr_llm::media::MediaType::Png
    );
    assert!(
        queued.sent.starts_with("here is the failure"),
        "the brief comes first: {:?}",
        queued.sent
    );
    assert!(
        queued.sent.contains("Image 1: `shot.png`"),
        "and the image is named, since every dialect renders it before the text: {:?}",
        queued.sent
    );
}

/// **`session_message` adds nothing of its own to the message.** What lands on the
/// sub-agent's queue is exactly what the shared builder produces from the same
/// prompt and the same file — the builder `hrdr_app::Outgoing::into_steer`
/// puts a user's typed message through. This is the model half of the parity
/// chain; `hrdr_app::util`'s `the_two_paths_build_the_same_message` is the
/// other half, and it compares that builder against the user's real path.
///
/// Compared as whole values, not against a written-out string: a second
/// spelling of the label block is precisely what this must catch.
#[tokio::test]
async fn a_steer_is_the_shared_builders_own_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), png_bytes(64)).unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 42, true);
    let tool = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let args = serde_json::json!({
        "target": "task#42", "message": "here is the failure", "attachments": ["shot.png"]
    });

    tool.execute(args.clone(), &ctx).await.expect("queued");
    let queued = live.with(|v| {
        v.iter()
            .find(|e| e.key == key)
            .and_then(|e| e.mailbox.try_recv())
            .expect("the message reached the sub-agent's queue")
            .body
    });

    let built = crate::Steer::plain("here is the failure").with_labelled_attachments(
        attachments_arg(&args, &ctx, "some-model", None).expect("attached"),
    );
    assert_eq!(queued, built, "the tool builds nothing of its own");
}

/// **A released sub-agent is left alone, and told about.** The delivery rule
/// is `AgentRegistry::send_prompt`'s, for this sender and for the user's pane
/// alike: a finished run with nothing waiting behind it (here: the shape a
/// cancel leaves — a settle stamp, no linger marker) is refused, because
/// there is no task left to run another turn. So no turn is started, nothing
/// is left on the queue to be picked up by something later, and the model is
/// told the run has nothing left to steer — with no window named, so it does
/// not read the refusal as expiry.
#[tokio::test]
async fn steering_a_released_sub_agent_starts_nothing_and_queues_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 42, false);
    live.update(key, |e| {
        e.retention.finished_at = Some(std::time::SystemTime::now());
    });
    let tool = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    let err = tool
        .execute(
            serde_json::json!({"target": "task#42", "message": "one more thing"}),
            &ctx,
        )
        .await
        .expect_err("a released task cannot be steered")
        .to_string();
    assert!(err.contains("background task #42 has finished"), "{err}");
    assert!(err.contains("nothing left to steer"), "{err}");
    assert!(
        !err.contains("retention window"),
        "retention can end without the window expiring (a cancel ends it), so the refusal \
         must not date it: {err}"
    );

    let (running, queued) = live.with(|v| {
        let e = v.iter().find(|e| e.key == key).expect("still retained");
        (e.running, e.mailbox.len())
    });
    assert!(!running, "no turn was started on it");
    assert_eq!(queued, 0, "and the message was not left on its queue");
}

/// Under the never-release sentinel the refusal is not "outside its window":
/// the run was never released by time, it just has no turn left behind it, and
/// the model is told that instead of "steerable until the process ends after
/// it settles".
#[tokio::test]
async fn a_never_window_refusal_explains_why_the_run_cannot_be_messaged() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    live.set_retention_window(std::time::Duration::MAX);
    register_probe(&live, 43, false);
    let tool = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    let err = tool
        .execute(
            serde_json::json!({"target": "task#43", "message": "one more thing"}),
            &ctx,
        )
        .await
        .expect_err("a run with no turn behind it cannot be steered")
        .to_string();
    assert!(err.contains("no longer accepting messages"), "{err}");
    assert!(
        err.contains("a turn that failed or was cancelled leaves nothing to message"),
        "the refusal says why there is nothing to message: {err}"
    );
    assert!(
        !err.contains("until the process ends") && !err.contains("retention window"),
        "there is no window to name under the sentinel: {err}"
    );
}

/// A run whose turn **failed** settles with no wait left behind it and its
/// finish stamped: a prompt is refused, but not for a window it never sat
/// in. The refusal says the turn failed rather than quoting the live window.
#[tokio::test]
async fn steering_a_run_whose_turn_failed_names_the_turn_not_a_window() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 44, false);
    // The failed path in `spawn_background`: stamped, and no wait left for a
    // prompt to reach — a settle would have kept one for the window.
    live.update(key, |e| {
        e.retention.finished_at = Some(std::time::SystemTime::now());
        e.retention.linger = None;
    });
    let tool = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    let err = tool
        .execute(
            serde_json::json!({"target": "task#44", "message": "one more thing"}),
            &ctx,
        )
        .await
        .expect_err("a run with nothing waiting cannot be steered")
        .to_string();
    assert_ne!(
        live.retention_window(),
        std::time::Duration::MAX,
        "a finite window is in force here — the refusal still must not cite it"
    );
    assert!(
        err.contains("background task #44 has finished with nothing left to steer"),
        "{err}"
    );
    assert!(
        err.contains("its turn failed, or a cancel took the wait it had"),
        "the refusal says what ended the run: {err}"
    );
    assert!(
        !err.contains("retention window"),
        "no window released this run, so none is named: {err}"
    );
}

/// Cancelling a finished-but-retained run takes its address away: the marker
/// its wait holds is cleared, its result is not owed any more, and the next
/// prompt is refused instead of queued into a task that is gone.
///
/// The wait itself is aborted by `task_cancel` (the run's own task holds it),
/// so what is asserted here is the state the abort leaves behind.
#[tokio::test]
async fn cancelling_a_retained_sub_agent_ends_its_wait() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 77, false);
    live.update(key, |e| {
        e.retention.finished_at = Some(std::time::SystemTime::now());
        e.retention.linger = Some(Arc::new(tokio::sync::Notify::new()));
    });
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 77,
            label: "explorer".to_string(),
            done: true,
            delivered: true,
            result: Some("report".to_string()),
            ..Default::default()
        });

    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };
    let out = tool
        .execute(serde_json::json!({"id": 77}), &ctx)
        .await
        .unwrap();
    assert!(
        out.contains("Stopped retaining background task #77"),
        "this cancel took the retention away and nothing else: {out}"
    );
    assert!(
        !out.contains("this aborted the run"),
        "the run had already settled and been delivered, so nothing was running to \
         abort: {out}"
    );
    assert!(
        live.with(|v| v[0].retention.linger.is_none()
            && v[0].done
            && v[0].delivered
            && v[0].retention.finished_at.is_some()),
        "the retained run is cancelled, and nothing holds its marker any more"
    );
    assert!(matches!(
        live.send_prompt(key, crate::Envelope::user(crate::Steer::plain("more"))),
        Some(PromptDelivery::Declined)
    ));
    assert!(
        live.with(|v| v[0].mailbox.is_empty()),
        "the refused message was not left on a queue"
    );
}

/// The other end the "nothing left to steer" refusal names: a settle inside
/// its window with no wait left is not always a failed turn — a cancel takes
/// the wait of a run that had already settled. Its report is still owed, so
/// the refusal says the run lost its wait and not its answer.
#[tokio::test]
async fn a_cancel_that_takes_a_settled_runs_wait_is_named_by_the_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 66, false);
    let window = live.retention_window();
    live.update(key, |e| {
        e.delivered = false;
        e.retention.finished_at = Some(std::time::SystemTime::now());
        e.retention.linger = Some(Arc::new(tokio::sync::Notify::new()));
        e.retention.armed_window = Some(window);
    });
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    // Settled with its report owed: the cancel takes the wait and discards
    // nothing.
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 66,
            label: "explorer".to_string(),
            done: true,
            delivered: false,
            result: Some("report".to_string()),
            ..Default::default()
        });

    let cancel = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };
    cancel
        .execute(serde_json::json!({"id": 66}), &ctx)
        .await
        .unwrap();
    assert!(
        live.with(|v| v[0].retention.linger.is_none()),
        "the wait is what the cancel took"
    );

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = steer
        .execute(
            serde_json::json!({"target": "task#66", "message": "more"}),
            &ctx,
        )
        .await
        .expect_err("a run whose wait a cancel took cannot be steered")
        .to_string();
    assert!(
        err.contains(
            "has finished with nothing left to steer — its turn failed, or a cancel took \
             the wait it had"
        ),
        "the refusal names the end a cancel leaves: {err}"
    );
    assert!(
        err.contains("still owed to you and will be delivered"),
        "and the report the cancel left alone is still coming: {err}"
    );
    assert!(
        !err.contains("retention window"),
        "no window released this run, so none is named: {err}"
    );
}

/// A cancel that finds nothing left to stop answers without calling itself a
/// repeat: the same arm serves a **second** cancel and the **first** one to
/// arrive after the retention window closed (the row is terminal, its entry no
/// longer waits), so the wording must not assume an earlier cancel ran.
#[tokio::test]
async fn a_first_cancel_after_the_window_closed_does_not_call_itself_a_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    // Settled, and no longer retained: exactly the state an expired window
    // leaves, which `register_probe(false)` builds (done, delivered, no linger).
    register_probe(&live, 88, false);
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    // The report nobody has read yet: owed, so the cancel must say it still
    // comes.
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 88,
            label: "explorer".to_string(),
            done: true,
            delivered: false,
            result: Some("report".to_string()),
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });

    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };
    let out = tool
        .execute(serde_json::json!({"id": 88}), &ctx)
        .await
        .unwrap();
    assert!(out.contains("already stopped"), "{out}");
    assert!(out.contains("still owed"), "the report is coming: {out}");
    assert!(
        !out.contains("again"),
        "no cancel ran before this one, so it must not read as a repeat: {out}"
    );
}

/// A first cancel that arrives after the entry was pruned has nothing left to
/// stop either, and must answer the same way: no re-stamp of the row's
/// window, and no claim that it just stopped the run. Looking only for an
/// entry without a linger read the missing entry as "still stopping".
#[tokio::test]
async fn a_cancel_with_no_entry_left_is_already_released() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    // Settled long ago, and its entry gone with the window.
    let settled_at = crate::turn_state::settled_past(live.retention_window());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 99,
            label: "explorer".to_string(),
            done: true,
            delivered: false,
            result: Some("report".to_string()),
            finished_at: Some(settled_at),
            ..Default::default()
        });
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };
    let out = tool
        .execute(serde_json::json!({"id": 99}), &ctx)
        .await
        .expect("a cancel with nothing to stop is answered, not refused");
    assert!(out.contains("already stopped"), "{out}");
    assert!(out.contains("still owed"), "the report is coming: {out}");
    assert_eq!(
        ctx.background_tasks.lock().unwrap()[0].finished_at,
        Some(settled_at),
        "the cancel must not slide the expired window forward"
    );
}

/// **A cancel that finds a finished command has nothing to stop.** Its row
/// is kept for the configured command retention window, so cancelling one
/// after its result arrived is a plausible follow-up — and it used to be
/// marked cancelled and re-stamped, which read cancelled in `/background`
/// and slid its expiry forward, while the reply claimed a subprocess had
/// been terminated. Both must say what actually happened: nothing.
#[tokio::test]
async fn cancelling_a_finished_command_leaves_its_row_and_reply_honest() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let id = 787;
    let finished_at = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(60))
        .expect("the system clock is after 1970");
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Normal,
            label: "shell: cargo build".to_string(),
            done: true,
            delivered: true,
            result: Some("[exit status: 0]".to_string()),
            finished_at: Some(finished_at),
            ..Default::default()
        });
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: AgentRegistry::new(),
    };

    let out = tool
        .execute(serde_json::json!({"id": id}), &ctx)
        .await
        .expect("a cancel of a finished row is answered, not refused");

    assert!(
        out.contains(&format!("Background command #{id} had already finished")),
        "the reply says nothing was running: {out}"
    );
    assert!(
        !out.contains("subprocess was terminated"),
        "nothing was terminated, so the reply must not claim it was: {out}"
    );
    assert!(
        !out.contains("will not be delivered"),
        "its result already reached the parent: {out}"
    );
    let row = ctx
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .expect("the row survives");
    assert!(row.done && !row.cancelled, "nothing was cancelled: {row:?}");
    assert_eq!(
        row.finished_at,
        Some(finished_at),
        "the finished row keeps the time it finished at"
    );
    assert!(row.delivered, "the row still records its delivery: {row:?}");
}

/// **A command that finished on its own is not a killed subprocess.** The
/// cancel can land after the worker wrote its result but before the drain
/// handed it over: the result is then discarded, but nothing was terminated,
/// and the reply must not say otherwise.
#[tokio::test]
async fn a_command_that_finished_before_the_cancel_is_not_called_terminated() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let id = 788;
    let finished_at = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(5))
        .expect("the system clock is after 1970");
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Normal,
            label: "shell: cargo build".to_string(),
            done: true,
            result: Some("[exit status: 0]".to_string()),
            finished_at: Some(finished_at),
            ..Default::default()
        });
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: AgentRegistry::new(),
    };

    let out = tool
        .execute(serde_json::json!({"id": id}), &ctx)
        .await
        .expect("the cancel is answered, not refused");

    assert!(
        out.contains("It had just finished on its own, so its result will not be delivered"),
        "the reply says the command finished rather than died: {out}"
    );
    assert!(
        !out.contains("subprocess was terminated"),
        "its subprocess had already exited on its own: {out}"
    );
    let row = ctx
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .expect("the row survives");
    assert!(row.cancelled, "the cancel took the result it produced");
    assert_eq!(
        row.finished_at,
        Some(finished_at),
        "the cancel keeps the time the command itself finished at"
    );
}

#[tokio::test]
async fn cancelling_a_repeating_watch_that_just_ended_names_the_watch() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let id = 789;
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Watch,
            repeat: Some(hrdr_tools::RepeatSpec::Command("mail listen".to_string())),
            label: "watch: mail listen".to_string(),
            done: true,
            result: Some("mail arrived\n[watch has ended]".to_string()),
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: AgentRegistry::new(),
    };

    let out = tool
        .execute(serde_json::json!({"id": id}), &ctx)
        .await
        .expect("the cancel is answered");

    assert!(
        out.contains(&format!("Stopped repeating watch #{id}."))
            && out.contains("It had just finished on its own")
            && !out.contains("Stopped background command"),
        "the reply names the repeating watch that had just ended: {out}"
    );
}

#[tokio::test]
async fn cancelling_a_repeating_watch_whose_end_was_reported_names_the_watch() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let id = 790;
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Watch,
            repeat: Some(hrdr_tools::RepeatSpec::Command("mail listen".to_string())),
            label: "watch: mail listen".to_string(),
            done: true,
            delivered: true,
            result: Some("watch ended and is no longer listening".to_string()),
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
    let tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: AgentRegistry::new(),
    };

    let out = tool
        .execute(serde_json::json!({"id": id}), &ctx)
        .await
        .expect("the cancel is answered");

    assert!(
        out.contains(&format!("Repeating watch #{id} had already finished"))
            && out.contains("its result already reached you")
            && !out.contains("Background command"),
        "the reply names the repeating watch whose end was already reported: {out}"
    );
}

/// **A report published as the cancel decides is not dropped.** The cancel
/// decides under one lock, and the mark used to take another: a steered
/// continuation could publish a report in between, and the row was then
/// marked cancelled and pruned with that report never delivered, while the
/// reply said it had been. The check and the mark share one acquisition now.
#[test]
fn a_report_published_as_the_cancel_decides_is_not_dropped() {
    let tasks = std::sync::Mutex::new(vec![
        // Delivered, so there was nothing left to take when the cancel
        // decided.
        hrdr_tools::BackgroundTask {
            id: 1,
            done: true,
            delivered: true,
            result: Some("read".to_string()),
            ..Default::default()
        },
        // The continuation republished: the report is owed and still
        // deliverable, so the mark must not take it.
        hrdr_tools::BackgroundTask {
            id: 2,
            done: true,
            result: Some("fresh".to_string()),
            ..Default::default()
        },
    ]);

    assert!(
        !mark_cancelled_unless_owed(&tasks, 1),
        "nothing is owed on the delivered row"
    );
    {
        let v = tasks.lock().unwrap();
        assert!(
            v[0].cancelled,
            "the retention is what this cancel took: {v:?}"
        );
    }

    assert!(
        mark_cancelled_unless_owed(&tasks, 2),
        "a report published in between is reported, not taken"
    );
    let v = tasks.lock().unwrap();
    assert!(
        !v[1].cancelled,
        "a row that owes a report is left deliverable: {v:?}"
    );
    assert!(hrdr_tools::report_is_owed(&v[1]));
}

/// **A row a steer re-armed as the cancel decides is not marked cancelled.**
/// The cancel decided on a finished row and returned; a steered continuation
/// then cleared `done` to run another stretch, with the answer it already
/// delivered still on the row. That row is live again, so the mark must leave
/// it alone instead of stamping it cancelled under a reply that says nothing
/// was discarded.
#[test]
fn a_row_rearmed_as_the_cancel_decides_is_not_marked_cancelled() {
    let tasks = std::sync::Mutex::new(vec![hrdr_tools::BackgroundTask {
        id: 1,
        done: false,
        delivered: true,
        result: Some("the answer already read".to_string()),
        ..Default::default()
    }]);

    assert!(
        mark_cancelled_unless_owed(&tasks, 1),
        "a re-armed row is live: it is left alone, not pruned"
    );
    let v = tasks.lock().unwrap();
    assert!(
        !v[0].cancelled,
        "a row running another stretch is not a cancel's to take: {v:?}"
    );
    assert!(
        !hrdr_tools::report_is_owed(&v[0]),
        "its earlier answer was delivered, so nothing is owed yet — the new stretch will publish"
    );
}

/// **A cancel of a sub-agent row whose report was delivered prunes it.** Its
/// answer already reached the parent, so nothing is owed and there is nothing
/// to steer to: the row is marked cancelled — which `drain_background` reads
/// to prune it at once instead of holding it for its retention window —
/// without sliding the time it finished at.
#[tokio::test]
async fn cancelling_a_delivered_task_row_marks_it_cancelled_without_restamping() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    register_probe(&live, 96, false);
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let settled_at = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(30))
        .expect("the system clock is after 1970");
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 96,
            label: "explorer".to_string(),
            done: true,
            delivered: true,
            result: Some("report".to_string()),
            finished_at: Some(settled_at),
            ..Default::default()
        });
    let cancel = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };

    let out = cancel
        .execute(serde_json::json!({"id": 96}), &ctx)
        .await
        .expect("the cancel is answered, not refused");

    assert!(
        out.contains("Stopped retaining background task #96"),
        "the reply names what it stopped: {out}"
    );
    let row = ctx
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == 96)
        .cloned()
        .expect("the row survives the drain that prunes it");
    assert!(
        row.cancelled,
        "the row is marked cancelled so the next drain prunes it: {row:?}"
    );
    assert_eq!(
        row.finished_at,
        Some(settled_at),
        "the cancel does not slide the finish time, so no window is renewed"
    );
    assert!(
        row.delivered,
        "its report did reach the parent, and the row still says so: {row:?}"
    );
}

/// A cancelled run's report was discarded, not delivered: once it is released,
/// `session_message` has to say that rather than claim the parent already has an
/// answer it never got. The background row is pruned before the entry is, so
/// the entry is what still knows.
#[tokio::test]
async fn steering_a_cancelled_run_says_its_report_was_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    register_probe(&live, 91, true);
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 91,
            label: "explorer".to_string(),
            ..Default::default()
        });
    let cancel = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };
    cancel
        .execute(serde_json::json!({"id": 91}), &ctx)
        .await
        .expect("a running task can be cancelled");

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = steer
        .execute(
            serde_json::json!({"target": "task#91", "message": "too late"}),
            &ctx,
        )
        .await
        .expect_err("a cancelled run cannot be steered")
        .to_string();
    assert!(err.contains("was cancelled"), "{err}");
    assert!(
        err.contains("discarded"),
        "a cancelled run's report is discarded, and it says so: {err}"
    );
    assert!(
        !err.contains("Its result was delivered"),
        "claiming the report was delivered would send the parent looking for an \
         answer that does not exist: {err}"
    );
}

/// **A repeat cancel must not erase what the first one discarded.** The row is
/// terminal by the second cancel, so `mid_flight` reads false off it — the
/// entry's own flag is the only thing left that knows the running stretch was
/// aborted and its report thrown away. Assigning `mid_flight` over the flag
/// cleared it, and a later `session_message` then claimed a run that produced no
/// report had delivered one. The second cancel also finds nothing left to
/// stop, so it must answer that rather than repeat the first cancel's story or
/// slide either retention window forward.
#[tokio::test]
async fn a_repeat_cancel_keeps_the_discarded_report_known() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    register_probe(&live, 95, true);
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 95,
            label: "explorer".to_string(),
            ..Default::default()
        });
    let cancel = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };
    cancel
        .execute(serde_json::json!({"id": 95}), &ctx)
        .await
        .expect("a running first stretch can be cancelled");
    let (row_finished, entry_finished) = {
        let v = ctx.background_tasks.lock().unwrap();
        let row = v.iter().find(|t| t.id == 95).expect("the row survives");
        (row.finished_at, live.with(|e| e[0].retention.finished_at))
    };

    let again = cancel
        .execute(serde_json::json!({"id": 95}), &ctx)
        .await
        .expect("a repeated cancel is answered, not refused");
    assert!(
        again.contains("already cancelled") && again.contains("nothing further to stop"),
        "it finds nothing left to stop: {again}"
    );
    assert!(
        !again.contains("this aborted the run"),
        "the run was aborted by the cancel that came first: {again}"
    );
    assert!(
        !again.contains("again"),
        "it must not call itself a repeat: {again}"
    );
    let (row_after, entry_after) = {
        let v = ctx.background_tasks.lock().unwrap();
        let row = v.iter().find(|t| t.id == 95).expect("the row survives");
        (row.finished_at, live.with(|e| e[0].retention.finished_at))
    };
    assert_eq!(
        row_after, row_finished,
        "the repeated cancel did not re-stamp the row's window"
    );
    assert_eq!(entry_after, entry_finished, "nor the entry's");
    assert!(
        live.with(|v| v[0].retention.cancelled),
        "the entry still knows the running stretch's report was discarded"
    );

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = steer
        .execute(
            serde_json::json!({"target": "task#95", "message": "too late"}),
            &ctx,
        )
        .await
        .expect_err("a cancelled run cannot be steered")
        .to_string();
    assert!(err.contains("was cancelled"), "{err}");
    assert!(
        err.contains("discarded"),
        "the report was discarded, however many cancels followed: {err}"
    );
    assert!(
        !err.contains("Its result was delivered"),
        "no report ever reached the parent: {err}"
    );
}

/// **A cancel classifies the run it is stopping, not the row the abort leaves
/// behind.** Dropping an aborted worker's future runs its `RunGuard`, which
/// stamps `done = true` on the way out — so a classification read *after* the
/// abort and its await sees a settled row for a stretch that was running, and
/// answers "nothing was discarded" instead of naming the aborted stretch. That
/// is the flake the mock server's macOS run hit. The snapshot is taken before
/// the abort, so the worker's own terminal stamp cannot rewrite the verdict.
#[tokio::test]
async fn cancelling_a_running_stretch_classifies_it_before_the_abort_stamps_it_done() {
    /// What `RunGuard::drop` does to the row when an aborted worker's future
    /// is dropped.
    struct StampDoneOnDrop(Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>, u64);

    impl Drop for StampDoneOnDrop {
        fn drop(&mut self) {
            let mut v = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(t) = v.iter_mut().find(|t| t.id == self.1) {
                t.done = true;
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let id = 96;
    // A first stretch, running with no answer owed yet.
    register_probe(&live, id, true);
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            label: "explorer".to_string(),
            ..Default::default()
        });
    let handles = bg_handles();
    let (started, started_wait) = tokio::sync::oneshot::channel();
    let worker = {
        let registry = Arc::clone(&ctx.background_tasks);
        tokio::spawn(async move {
            let _stamp = StampDoneOnDrop(registry, id);
            let _ = started.send(());
            std::future::pending::<()>().await;
        })
    };
    started_wait.await.expect("the worker holds its row open");
    handles.lock().unwrap().push((id, worker));

    let cancel = TaskCancelTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    let out = cancel
        .execute(serde_json::json!({"id": id}), &ctx)
        .await
        .expect("a running first stretch can be cancelled");

    assert!(
        out.contains(&format!("Cancelled background task #{id}")),
        "the running stretch is what was stopped, so its report is discarded: {out}"
    );
    assert!(out.contains("this aborted the run"), "{out}");
    assert!(
        !out.contains("nothing was discarded"),
        "the abort threw away a stretch that was running: {out}"
    );
    let row = ctx
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .expect("the row survives");
    assert!(
        row.done && row.finished_at.is_some(),
        "the aborted row is stamped terminal: {row:?}"
    );
    assert!(
        live.with(|v| v[0].retention.cancelled),
        "the entry records that the running stretch's report was discarded"
    );
}

/// A run that settled and was **drained before** the cancel discarded
/// nothing: the cancel only took its retention away. `session_message` must say
/// it finished and its result was delivered, not that a report that reached
/// the parent was discarded — that wording invites redoing delivered work.
/// The entry used to record "cancelled" from the row's state alone
/// (`!owed`), which is true of a drained run too.
#[tokio::test]
async fn cancelling_a_finished_drained_run_says_it_finished_not_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 92, false);
    // Settled, its report drained to the parent, and still inside its
    // retention window: exactly the state `drain_background` leaves behind.
    live.update(key, |e| {
        e.retention.finished_at = Some(std::time::SystemTime::now());
        e.retention.linger = Some(Arc::new(tokio::sync::Notify::new()));
    });
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 92,
            label: "explorer".to_string(),
            done: true,
            delivered: true,
            result: Some("report".to_string()),
            ..Default::default()
        });

    let cancel = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    };
    cancel
        .execute(serde_json::json!({"id": 92}), &ctx)
        .await
        .expect("a retained run can be cancelled");

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = steer
        .execute(
            serde_json::json!({"target": "task#92", "message": "more"}),
            &ctx,
        )
        .await
        .expect_err("a released run cannot be steered")
        .to_string();
    assert!(err.contains("has finished"), "{err}");
    assert!(
        err.contains("Its result was delivered to you"),
        "the report was delivered before the cancel: {err}"
    );
    assert!(
        !err.contains("discarded"),
        "cancelling a drained run discarded nothing: {err}"
    );
    assert!(
        !err.contains("was cancelled"),
        "it finished; the cancel only took the retention away: {err}"
    );
}

/// A released run's report may or may not have reached the parent, and the
/// refusal has to say which. Claiming delivery for a report that is still
/// owed sends the parent looking for an answer it never got.
#[tokio::test]
async fn steering_a_released_run_says_whether_its_report_is_still_owed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    // Released with its report still owed: no linger, nothing delivered.
    let owed = AgentRegistry::new();
    let owed_key = register_probe(&owed, 93, false);
    owed.update(owed_key, |e| e.delivered = false);
    let steer = crate::session_tools::SessionMessageTool {
        live: owed.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = steer
        .execute(
            serde_json::json!({"target": "task#93", "message": "one more thing"}),
            &ctx,
        )
        .await
        .expect_err("a released run cannot be steered")
        .to_string();
    assert!(err.contains("has finished"), "{err}");
    assert!(
        err.contains("still owed to you and will be delivered"),
        "the report has not reached the parent yet, and it says so: {err}"
    );
    assert!(
        !err.contains("Its result was delivered"),
        "nobody has read this report yet: {err}"
    );

    // Released after delivery: the same refusal, with delivery claimed.
    let delivered = AgentRegistry::new();
    register_probe(&delivered, 94, false);
    let steer = crate::session_tools::SessionMessageTool {
        live: delivered.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = steer
        .execute(
            serde_json::json!({"target": "task#94", "message": "one more thing"}),
            &ctx,
        )
        .await
        .expect_err("a released run cannot be steered")
        .to_string();
    assert!(
        err.contains("Its result was delivered to you"),
        "the report reached the parent when the run settled: {err}"
    );
    assert!(
        !err.contains("still owed"),
        "nothing is owed once it was delivered: {err}"
    );
}

/// The hint an error appends lists what can still be steered, not only what is
/// running: a finished run inside its retention window takes a prompt too, so
/// its id works and the empty case may never claim otherwise.
#[test]
fn running_tasks_hint_lists_running_and_still_steerable_ids() {
    let live = AgentRegistry::new();
    assert!(
        running_tasks_hint(&live).contains("no id will work"),
        "with nothing running and nothing retained, no id can work — saying so stops the \
         retry loop"
    );

    let running = register_probe(&live, 3, true);
    live.update(running, |e| e.label = "explorer".to_string());
    let hint = running_tasks_hint(&live);
    assert!(hint.contains("Running now: #3 explorer."), "{hint}");
    assert!(
        !hint.contains("steerable"),
        "nothing has settled yet, so there is no second group: {hint}"
    );

    let retained = register_probe(&live, 5, false);
    live.update(retained, |e| {
        e.label = "reviewer".to_string();
        e.retention.linger = Some(Arc::new(tokio::sync::Notify::new()));
    });
    let hint = running_tasks_hint(&live);
    assert!(hint.contains("Running now: #3 explorer."), "{hint}");
    assert!(
        hint.contains("Finished but still steerable: #5 reviewer."),
        "a retained run's id is offered beside the running ones: {hint}"
    );

    // Retained only: "nothing is running" is true, "no id will work" is not.
    live.with(|v| v.retain(|e| e.key != running));
    let hint = running_tasks_hint(&live);
    assert!(hint.contains("Nothing is running right now."), "{hint}");
    assert!(hint.contains("#5 reviewer"), "{hint}");
    assert!(
        !hint.contains("no id will work"),
        "the retained run's id still works: {hint}"
    );
}

/// The events of a `shell` call that has printed one line and is now
/// blocked behind a lock, as a sub-agent records them.
fn record_a_blocked_shell_call(live: &AgentRegistry, key: u64) {
    live.record(
        key,
        &crate::AgentEvent::ToolStart {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
    );
    live.record(
        key,
        &crate::AgentEvent::ToolOutput {
            id: "call_1".to_string(),
            chunk: "   Compiling hrdr\n\x1b[1mBlocking\x1b[0m waiting for file lock\n".to_string(),
        },
    );
}

/// A parent cannot see its sub-agent's pane, so the id list it is handed
/// says what each running one is doing: the call in flight, for how long,
/// and the last thing it printed — and nothing once that call has ended.
#[test]
fn running_tasks_hint_says_what_a_running_sub_agent_is_doing() {
    let live = AgentRegistry::new();
    let key = register_probe(&live, 3, true);
    live.update(key, |e| e.label = "coder".to_string());
    assert!(
        running_tasks_hint(&live).contains("Running now: #3 coder."),
        "no call in flight, so nothing is added to the row"
    );

    record_a_blocked_shell_call(&live, key);
    let hint = running_tasks_hint(&live);
    let elapsed = hint
        .split_once("Running now: #3 coder (in `shell` for ")
        .and_then(|(_, rest)| rest.split_once(", last output"))
        .map(|(elapsed, _)| elapsed)
        .unwrap_or_else(|| panic!("the call in flight is named: {hint}"));
    assert!(
        elapsed.ends_with("ms") && elapsed.starts_with(|c: char| c.is_ascii_digit()),
        "how long it has run, as every elapsed time is written: {hint}"
    );
    assert!(
        hint.contains(", last output: \"Blocking waiting for file lock\")."),
        "the last line printed, cleaned of its escapes: {hint}"
    );

    live.record(
        key,
        &crate::AgentEvent::ToolEnd {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            result: "done".to_string(),
            ok: true,
        },
    );
    let hint = running_tasks_hint(&live);
    assert!(
        hint.contains("Running now: #3 coder."),
        "a call that ended is not still reported: {hint}"
    );
    assert!(!hint.contains("shell"), "{hint}");
}

/// The reply to a steer says what the run it reached is doing, so the
/// parent learns it is stuck without having to guess from file times.
#[tokio::test]
async fn a_steer_reply_says_what_the_running_sub_agent_is_doing() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 42, true);
    record_a_blocked_shell_call(&live, key);
    let tool = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    let ack = tool
        .execute(
            serde_json::json!({"target": "task#42", "message": "is it stuck?"}),
            &ctx,
        )
        .await
        .expect("the steer is queued");
    assert!(
        ack.starts_with("Queued instruction for background task #42. It is in `shell` for "),
        "{ack}"
    );
    assert!(
        ack.ends_with(", last output: \"Blocking waiting for file lock\"."),
        "{ack}"
    );
}

/// The case the hint exists for: a sub-agent sent a command that waits on a
/// lock to the background, as its prompt tells it to. It has no call in
/// flight, so the parent learns what it is stuck on only from its running
/// background command — in the id list, running or settled, and in the
/// reply to a steer.
#[tokio::test]
async fn a_sub_agents_running_background_command_is_reported_to_its_parent() {
    let shell = hrdr_tools::Shell::detect();
    if hrdr_test_support::skip_for_want_of("a shell (PowerShell, bash, or sh)", shell.is_some()) {
        return;
    }
    let shell = shell.expect("checked just above");
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let key = register_probe(&live, 42, true);
    live.update(key, |e| e.label = "coder".to_string());
    let tasks = live
        .with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map(|e| Arc::clone(&e.background_tasks))
        })
        .unwrap();
    let mut sub_ctx = hrdr_tools::ToolContext::new(dir.path());
    sub_ctx.background_tasks = Arc::clone(&tasks);
    let cmd = match shell {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => {
            "echo build queued; echo Blocking waiting for file lock; sleep 30"
        }
        hrdr_tools::Shell::PowerShell => {
            "Write-Output 'build queued'; Write-Output 'Blocking waiting for file lock'; \
             Start-Sleep 30"
        }
    };
    hrdr_tools::ShellTool::new(shell)
        .execute(
            serde_json::json!({"command": cmd, "background": true}),
            &sub_ctx,
        )
        .await
        .expect("the command starts in the background");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !tasks
        .lock()
        .unwrap()
        .iter()
        .any(|t| t.log.contains("Blocking waiting for file lock"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the background command never printed its line"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let shown = ", last output: \"Blocking waiting for file lock\")";

    let hint = running_tasks_hint(&live);
    let row = hint
        .split_once("Running now: #42 coder (background #")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| panic!("the running command is named on the row: {hint}"));
    assert!(
        row.contains("\" for "),
        "how long it has run, after its quoted label: {hint}"
    );
    assert!(row.contains(shown), "its last output line: {hint}");

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ack = steer
        .execute(
            serde_json::json!({"target": "task#42", "message": "is it stuck?"}),
            &hrdr_tools::ToolContext::new(dir.path()),
        )
        .await
        .expect("the steer is queued");
    assert!(
        ack.starts_with("Queued instruction for background task #42. It is background #"),
        "{ack}"
    );
    assert!(
        ack.ends_with(", last output: \"Blocking waiting for file lock\"."),
        "{ack}"
    );

    // Settled with the command still running: the run is steerable, and
    // what it left running is still what the parent needs to see.
    live.update(key, |e| {
        e.running = false;
        e.retention.linger = Some(Arc::new(tokio::sync::Notify::new()));
    });
    let hint = running_tasks_hint(&live);
    assert!(
        hint.contains("Finished but still steerable: #42 coder (background #")
            && hint.contains(shown),
        "{hint}"
    );

    for t in tasks.lock().unwrap().iter() {
        if let Some(cancel) = &t.cancel_notify {
            cancel.notify_waiters();
        }
    }
}

/// An id naming nothing is answered as an id problem, even when the call
/// also names a file that could never be attached. Reading the file first
/// would send the model off fixing a path for a task that does not exist.
#[tokio::test]
async fn steering_an_unknown_task_reports_the_id_not_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let tool = crate::session_tools::SessionMessageTool {
        live: AgentRegistry::new(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    let err = tool
        .execute(
            serde_json::json!({"target": "task#7", "message": "hi", "attachments": ["gone.png"]}),
            &ctx,
        )
        .await
        .expect_err("no such task")
        .to_string();
    assert!(err.contains("no background task #7"), "{err}");
    assert!(!err.contains("gone.png"), "not a file error: {err}");
}

#[test]
fn attachment_presentation_delegation_outer_and_inner_errors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("nested")).unwrap();
    std::fs::write(dir.path().join("nested/note.txt"), r"body\with/slashes").unwrap();
    for style in [false, true] {
        let mut ctx = hrdr_tools::ToolContext::new(dir.path());
        ctx.unix_style_paths = style;
        let missing = "nested/missing.png";
        let label = if cfg!(windows) && !style {
            r"nested\missing.png"
        } else {
            missing
        };
        let raw = dir.path().join(missing).display().to_string();
        let resolved = if cfg!(windows) {
            if style {
                raw.replace('\\', "/")
            } else {
                raw.replace('/', "\\")
            }
        } else {
            raw
        };
        let os_error = std::fs::File::open(dir.path().join(missing)).unwrap_err();
        let args = serde_json::json!({"attachments": [missing]});
        let err = attachments_arg_against(&args, &ctx, "model", None, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("can't attach {label}: can't open {resolved}: {os_error}")
        );
        assert_eq!(args["attachments"][0], missing);
        let label = if cfg!(windows) && !style {
            r"nested\note.txt"
        } else {
            "nested/note.txt"
        };
        let err = attachments_arg_against(
            &serde_json::json!({"attachments": ["nested/note.txt"]}),
            &ctx,
            "model",
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "can't attach {label}: its leading bytes are not PNG, JPEG, GIF, WebP or PDF (the \
             extension is never consulted). Only those five can be attached — put anything \
             else in the message text (`prompt` for `agent`, `message` for `session_message`), or \
             name the path there and let the sub-agent `read` it."
            )
        );
    }
}

/// **Parity with the user's own path.** A file the model attaches through
/// `task` and the same file the user attaches by typing `@shot.png` are one
/// `Attachment`, because both go through `hrdr_tools::read_attach_media` —
/// there is no second answer to "what is attachable" and no second reader.
/// The label line is the same too — necessarily, since both paths render it
/// with [`crate::Steer::with_labelled_attachments`]; the literal below is
/// what that one renderer produces, written out once so the wire format has
/// somewhere it is stated rather than only computed.
///
/// The user's half of the comparison lives a crate up (`hrdr_app`'s
/// `expand_mentions_tracked`), which cannot be called from here; `hrdr_app`'s
/// own `the_two_paths_build_the_same_message` is the head-to-head.
#[test]
fn the_model_attaches_a_file_exactly_as_the_user_does() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), png_bytes(64)).unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    // What an `@shot.png` mention produces.
    let theirs =
        hrdr_tools::read_attach_media(&ctx.sandbox, "shot.png", dir.path(), ctx.unix_style_paths)
            .unwrap()
            .expect("a png");
    // What `attachments: ["shot.png"]` produces.
    let mine = attachments_arg(
        &serde_json::json!({"attachments": ["shot.png"]}),
        &ctx,
        "some-model",
        None,
    )
    .expect("attached");

    assert_eq!(mine, vec![theirs], "one file, one attachment, either way");
    assert_eq!(
        crate::Steer::plain("brief")
            .with_labelled_attachments(mine)
            .sent,
        "brief\n\n--- Attached files ---\nImage 1: `shot.png`\n",
        "and labelled in the form the user's path uses"
    );
}

/// A call with no `attachments` is the call it always was: no argument, a
/// null one and an empty list all produce nothing, and nothing is appended
/// to the brief.
#[test]
fn a_delegation_with_no_attachments_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    for args in [
        serde_json::json!({"prompt": "p"}),
        serde_json::json!({"prompt": "p", "attachments": null}),
        serde_json::json!({"prompt": "p", "attachments": []}),
    ] {
        assert!(
            attachments_arg(&args, &ctx, "some-model", None)
                .expect("no attachments is not an error")
                .is_empty(),
            "{args}"
        );
    }
    assert_eq!(
        crate::Steer::plain("p").with_labelled_attachments(Vec::new()),
        crate::Steer::plain("p"),
        "no attachments, no label block"
    );
}

/// Both tools publish the same argument, so a model that learned it on one
/// has learned it on the other.
#[test]
fn task_and_session_message_declare_the_attachments_argument() {
    let dir = tempfile::tempdir().unwrap();
    let task = task_tool(cfg_in(dir.path()));
    let message = crate::session_tools::SessionMessageTool {
        live: AgentRegistry::new(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let of = |v: serde_json::Value| v["properties"]["attachments"].clone();
    assert_eq!(of(task.parameters()), attachments_schema());
    let message_attachments = of(message.parameters());
    assert_eq!(message_attachments["type"], "array");
    assert_eq!(message_attachments["items"]["type"], "string");
    assert!(
        message_attachments["description"]
            .as_str()
            .is_some_and(|d| d.contains("attachments")),
        "{message_attachments}"
    );
}

/// `task`'s attachments follow the shared path table through the same gate:
/// inside, outside, secret, missing, link out and FIFO, jailed and not.
#[test]
fn task_attachments_follow_the_path_table_jailed_and_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(root.join("inside.png"), png_bytes(32)).unwrap();
    let outside_file = outside.join("out.png");
    std::fs::write(&outside_file, png_bytes(32)).unwrap();
    std::fs::write(root.join(".env"), png_bytes(32)).unwrap();
    let link = root.join("link.png");
    let have_link = hrdr_test_support::symlink_or_skip(&outside_file, &link);
    #[cfg(unix)]
    let have_fifo = {
        let fifo = root.join("fifo");
        hrdr_test_support::mkfifo(&fifo);
        true
    };
    #[cfg(not(unix))]
    let have_fifo = false;

    let jail = hrdr_tools::SandboxPolicy::for_agent(hrdr_tools::SandboxMode::Jail, &root, &[]);
    let free = hrdr_tools::SandboxPolicy::unconfined();
    let mut cases: Vec<(&str, bool, bool)> = vec![
        ("inside.png", true, true),
        ("../outside/out.png", false, true),
        (".env", false, false),
        ("missing.png", false, false),
    ];
    if have_link {
        cases.push(("link.png", false, true));
    }
    if have_fifo {
        cases.push(("fifo", false, false));
    }
    for (rel, jailed, unconfined) in cases {
        for (mode, policy, expected) in [("jail", &jail, jailed), ("none", &free, unconfined)] {
            let args = serde_json::json!({"attachments": [rel]});
            let got = if rel == "fifo" {
                let policy = policy.clone();
                let root = root.clone();
                hrdr_test_support::bounded_call(move || {
                    let mut ctx = hrdr_tools::ToolContext::new(&root);
                    ctx.sandbox = Arc::new(policy);
                    attachments_arg_against(&args, &ctx, "unknown-model", None, None).is_ok()
                })
            } else {
                let mut ctx = hrdr_tools::ToolContext::new(&root);
                ctx.sandbox = Arc::new(policy.clone());
                attachments_arg_against(&args, &ctx, "unknown-model", None, None).is_ok()
            };
            assert_eq!(got, expected, "task attachment {rel} in {mode} mode");
        }
    }
}
