//! Plain turns: streamed replies, tool calls, retries, the step budget and the
//! wake-ups that open a turn.

use super::*;

#[tokio::test]
async fn plain_message_gets_a_streamed_reply() {
    let mut h = Harness::new(vec![MockReply::Text(
        "Hello from the mock model.".to_string(),
    )])
    .await;
    h.submit("hi there").await;
    let screen = h.render();
    // The user's message and the assistant's streamed reply both render.
    assert!(
        screen.contains("hi there"),
        "user message missing:\n{screen}"
    );
    assert!(
        screen.contains("Hello from the mock model."),
        "assistant reply missing:\n{screen}"
    );
    // The turn finished — not stuck "running".
    assert!(!h.app.running());
}

#[tokio::test]
async fn tool_call_runs_the_tool_then_finishes() {
    // First reply asks to write a todo; the follow-up turn ends with text.
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"}]}"#
                .to_string(),
        },
        MockReply::Text("Added the todo.".to_string()),
    ])
    .await;
    h.submit("make a plan").await;
    // The tool call and the final text are asserted on the **transcript**, not
    // on the rendered buffer: by the time this turn settles its tool block has
    // already scrolled off the top of a 30-row terminal (the same trap
    // `parallel_tool_calls_in_one_turn_all_run` notes below), so a `contains` on
    // the screen only ever passed by way of the words in the final assistant
    // text — and any extra entry the session picks up (a system notice) pushed
    // that off too, failing the test for a reason that has nothing to do with
    // the tool round-trip it is checking.
    let kinds: Vec<&EntryKind> = h.app.transcript().iter().map(|e| &e.kind).collect();
    let tools: Vec<&str> = kinds
        .iter()
        .filter_map(|k| match k {
            EntryKind::Tool { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tools, ["todo_create"], "the todo tool ran: {kinds:?}");
    // The follow-up turn's text — proof the round-trip drove a second call.
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, EntryKind::Assistant(t) if t == "Added the todo.")),
        "final reply missing: {kinds:?}"
    );
    // The todo panel is fixed chrome at the bottom of the frame, so it shows
    // the item whatever the scrollback is doing.
    let screen = h.render();
    assert!(
        screen.contains("write more tests"),
        "todo item missing:\n{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn parallel_tool_calls_in_one_turn_all_run() {
    // One turn requests two tools; the follow-up request ends with text.
    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![
            (
                "todo_create".to_string(),
                r#"{"items":[{"content":"first task","status":"in_progress"}]}"#.to_string(),
            ),
            ("glob".to_string(), r#"{"pattern":"*"}"#.to_string()),
        ]),
        MockReply::Text("Both ran.".to_string()),
    ])
    .await;
    h.submit("do two things").await;
    // Both calls landed in the transcript. (Asserted there, not on the screen:
    // the tool blocks scroll off the top of a 30-row terminal.)
    let tools: Vec<String> = h
        .app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Tool { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tools, ["todo_create", "glob"], "both tools ran, in order");

    let screen = h.render();
    assert!(
        screen.contains("Both ran."),
        "final reply missing:\n{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn read_only_tool_calls_run_concurrently_in_order() {
    // Two read-only calls in one turn exercise the concurrent batch path;
    // results must land (and render) for both, in call order.
    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![
            ("glob".to_string(), r#"{"pattern":"*"}"#.to_string()),
            (
                "grep".to_string(),
                r#"{"pattern":"nothing-matches-this"}"#.to_string(),
            ),
        ]),
        MockReply::Text("Both read.".to_string()),
    ])
    .await;
    h.submit("scan the project").await;
    // Asserted on the transcript, not the screen — same reason as
    // `two_tool_calls_in_one_turn_both_run`: a tool block sits well above the
    // final reply, and anything that adds rows (a notice, a longer result)
    // scrolls it off the top of a 30-row terminal. What this test is about is
    // that both concurrent calls landed, in call order; the viewport is not the
    // place to ask.
    let tools: Vec<String> = h
        .app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Tool { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        ["glob", "grep"],
        "both read-only tools ran, in order"
    );
    // The final reply is the newest entry, so it IS reliably on screen.
    let screen = h.render();
    assert!(
        screen.contains("Both read."),
        "final reply missing:
{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn step_budget_exhaustion_wraps_up_instead_of_failing() {
    // max_steps = 2: two tool rounds, then the harness must ask the model to
    // wrap up (a final no-tools round) instead of erroring the turn.
    let mut h = Harness::with_max_steps(
        vec![
            MockReply::ToolCalls(vec![("glob".to_string(), r#"{"pattern":"*"}"#.to_string())]),
            MockReply::ToolCalls(vec![("glob".to_string(), r#"{"pattern":"*"}"#.to_string())]),
            MockReply::Text("Ran out of budget; here's where things stand.".to_string()),
        ],
        2,
    )
    .await;
    h.submit("loop forever").await;
    let screen = h.render();
    assert!(
        screen.contains("here's where things stand."),
        "wrap-up text missing:
{screen}"
    );
    assert!(
        screen.contains("tool-round limit reached"),
        "notice missing:
{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn verbatim_failing_retry_is_refused_on_third_attempt() {
    // The model retries the exact same failing call three rounds in a row;
    // the third must be refused without executing, then the turn ends.
    let bad = || {
        MockReply::ToolCalls(vec![(
            "read".to_string(),
            r#"{"path":"no/such/file.txt"}"#.to_string(),
        )])
    };
    let mut h = Harness::new(vec![
        bad(),
        bad(),
        bad(),
        MockReply::Text("Giving up differently.".to_string()),
    ])
    .await;
    h.submit("read that file").await;
    // The three identical reads group behind a summary header; expand the
    // groups so the assertion can see their results.
    h.app.verbose = true;
    let screen = h.render();
    assert!(
        screen.contains("failed 2 times in a row"),
        "nudge missing:
{screen}"
    );
    assert!(
        screen.contains("refused without running"),
        "refusal missing:
{screen}"
    );
    assert!(
        screen.contains("Giving up differently."),
        "final text missing:
{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn a_failing_tool_call_is_surfaced_but_not_fatal() {
    // The model hallucinates a tool that doesn't exist; the turn must recover.
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("Recovered fine.".to_string()),
    ])
    .await;
    h.submit("use a bad tool").await;
    // The lone tool call collapses behind its summary; fan it out so the
    // result — where the error lives — renders.
    h.app.verbose = true;
    let screen = h.render();
    // The error is shown to the user (and was fed back to the model)…
    assert!(
        screen.contains("unknown tool") || screen.contains("Error"),
        "tool error not surfaced:\n{screen}"
    );
    // …and the turn continued to a normal reply instead of dying.
    assert!(
        screen.contains("Recovered fine."),
        "did not recover after tool error:\n{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn usage_captured_after_turn() {
    // The mock always sends prompt_tokens:10 completion_tokens:5 in its usage chunk.
    let mut h = Harness::new(vec![MockReply::Text("pong".to_string())]).await;
    assert!(
        h.app.state().usage.last().is_none(),
        "last_usage must be None before any turn"
    );
    h.submit("ping").await;
    assert!(!h.app.running());
    assert_eq!(
        h.app.state().usage.last(),
        Some((10, 5)),
        "last_usage should be populated from the mock's usage SSE chunk"
    );
}

#[tokio::test]
async fn multi_chunk_text_assembles_correctly() {
    // Three separate SSE content frames should be concatenated into one Assistant entry.
    let mut h = Harness::new(vec![MockReply::MultiChunk(vec![
        "Hel".to_string(),
        "lo, ".to_string(),
        "world!".to_string(),
    ])])
    .await;
    h.submit("say hello").await;
    assert!(!h.app.running());
    // The accumulator must stitch the deltas into a single entry.
    let assembled = h.app.transcript().iter().find_map(|e| match &e.kind {
        EntryKind::Assistant(s) => Some(s.clone()),
        _ => None,
    });
    assert_eq!(
        assembled.as_deref(),
        Some("Hello, world!"),
        "streamed chunks not assembled correctly: {assembled:?}"
    );
}

#[tokio::test]
async fn reasoning_entry_appended_to_transcript() {
    // A reasoning_content SSE delta lands as EntryKind::Reasoning alongside the
    // normal EntryKind::Assistant — stored regardless of `thinking` (the toggle
    // only gates rendering, see the render test below).
    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "I am thinking.".to_string(),
        text: "Done.".to_string(),
    }])
    .await;
    h.submit("think").await;
    assert!(!h.app.running());
    let has_reasoning = h.app.transcript().iter().any(
        |e| matches!(&e.kind, EntryKind::Reasoning { text, .. } if text.contains("I am thinking.")),
    );
    assert!(
        has_reasoning,
        "EntryKind::Reasoning missing from transcript"
    );
    let has_text = h
        .app
        .transcript()
        .iter()
        .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.as_str() == "Done."));
    assert!(has_text, "EntryKind::Assistant missing from transcript");
}

/// The unified input path folds the `Steered` event into a SINGLE user entry —
/// it does not `push_entry(Entry::user)` one itself. Guards BOTH regressions at
/// once: a dropped push (0 entries) and a double one (push + fold = 2 entries).
#[tokio::test]
async fn a_submitted_message_appears_as_exactly_one_user_entry() {
    let mut h = Harness::new(vec![MockReply::Text("ack".into())]).await;
    h.submit("wire up the parser").await;

    let user_entries = h
        .app
        .transcript()
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::User(t) if t == "wire up the parser"))
        .count();
    assert_eq!(
        user_entries, 1,
        "exactly one user entry — not zero (dropped) and not two (double-pushed)"
    );
}

/// `/init` runs a HIDDEN turn via `launch_hidden`: the init prompt is pushed
/// into the model's history as a note, not shown as something the user typed.
/// The opener-less turn path deliberately emits no `Steered`, so no visible user
/// entry is folded in — yet the turn still runs and the model replies.
#[tokio::test]
async fn init_runs_a_hidden_turn_without_a_visible_user_entry() {
    let mut h = Harness::new(vec![MockReply::Text("wrote AGENTS.md".into())]).await;
    h.submit("/init").await;
    assert!(!h.app.running(), "the hidden turn settled");

    // No user entry at all: neither the `/init` command nor the hidden init
    // prompt appears as something the user said.
    let user_entries = h
        .app
        .transcript()
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::User(_)))
        .count();
    assert_eq!(
        user_entries, 0,
        "the hidden init prompt is never shown as a user entry"
    );

    // But a turn DID run against it: the model's reply is in the transcript.
    let replied = h
        .app
        .transcript()
        .iter()
        .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("wrote AGENTS.md")));
    assert!(replied, "the hidden turn ran and the model replied");
}

/// A detached sub-agent that finishes while nothing is running wakes the model:
/// an empty turn spawns, and `Agent::run` folds the result into the conversation
/// before its first request. The user never has to type to collect it.
#[tokio::test]
async fn a_finished_background_task_wakes_an_idle_model() {
    let mut h = Harness::new(vec![]).await;
    let task = |done: bool, delivered: bool, cancelled: bool| hrdr_tools::BackgroundTask {
        id: 1,
        tool_id: Some("call-1".into()),
        label: "explorer".into(),
        log: "↳ task#1".into(),
        done,
        result: done.then(|| "found it".to_string()),
        delivered,
        cancelled,
        ..Default::default()
    };

    // Still running: nothing to deliver.
    *h.app.background_tasks.lock().unwrap() = vec![task(false, false, false)];
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "an unfinished task doesn't wake anything");

    // Finished, but a turn is already in flight — it will drain at its next
    // request, so don't spawn a second turn on top of it.
    *h.app.background_tasks.lock().unwrap() = vec![task(true, false, false)];
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.maybe_deliver_background();
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);

    // Already delivered: nothing to do (and no wake-up loop).
    *h.app.background_tasks.lock().unwrap() = vec![task(true, true, false)];
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "a delivered result doesn't wake anything");

    // Cancelled (`task_cancel` writes done + cancelled): the turn it would
    // spawn has nothing to deliver — it must not wake the model either.
    *h.app.background_tasks.lock().unwrap() = vec![task(true, false, true)];
    h.app.maybe_deliver_background();
    assert!(
        !h.app.running(),
        "a cancelled watch/task doesn't wake anything"
    );

    // Finished, undelivered, idle: the model is woken with an empty turn — no
    // user message of its own is added to the transcript.
    *h.app.background_tasks.lock().unwrap() = vec![task(true, false, false)];
    let before = h.app.transcript().len();
    h.app.maybe_deliver_background();
    assert!(h.app.running(), "the model was woken");
    assert_eq!(
        h.app.transcript().len(),
        before,
        "the wake-up turn adds no user message"
    );
}

/// A steered continuation puts the row back **in flight**: `done` is clear for
/// the new stretch while the answer the earlier one produced is still owed. That
/// owed report is exactly what the idle wake is for — the model is woken and folds
/// it into the conversation, instead of the report waiting for the next prompt.
#[tokio::test]
async fn an_owed_report_wakes_the_model_while_the_run_is_in_flight() {
    let mut h = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    *h.app.background_tasks.lock().unwrap() = vec![hrdr_tools::BackgroundTask {
        id: 1,
        kind: hrdr_tools::BackgroundKind::Task,
        tool_id: Some("call-1".into()),
        label: "explorer".into(),
        log: "↳ task#1".into(),
        done: false,
        result: Some("found it".to_string()),
        delivered: false,
        ..Default::default()
    }];

    h.app.maybe_deliver_background();
    assert!(
        h.app.running(),
        "an owed report wakes the model even with the run back in flight"
    );
    h.pump().await;

    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    assert!(
        messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("found it"))),
        "the owed report reached the conversation"
    );
}

/// Esc-Esc cancels a turn whose *model-driven* tool is mid-flight: the batch
/// guard aborts the spawned tool task (a dropped `JoinHandle` alone would just
/// detach it), the shell tool's future drops, and the command is killed — so it
/// does not answer when it is asked afterwards. Without the abort the spawned
/// task would keep running to its own five-minute timeout, and it would.
#[tokio::test]
async fn esc_esc_cancels_a_turn_mid_tool_call_and_aborts_the_tool_task() {
    if no_user_shell() {
        return;
    }
    // It says when it runs, then looks for the question 3000 times, a tenth of a
    // second apart, so it ends by itself after five minutes or more.
    let command = "touch batch-running; n=0; \
                   while [ ! -e batch-asked ] && [ $n -lt 3000 ]; \
                   do sleep 0.1; n=$((n + 1)); done; touch batch-alive";
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: serde_json::json!({ "command": command }).to_string(),
        },
        // Consumed only if the turn survived the cancel: the follow-up round's
        // request for another completion.
        MockReply::Text("the cancel should have prevented this".to_string()),
    ])
    .await;
    let marker = |name: &str| h._tmp.path().join(name);
    let (running, asked, alive) = (
        marker("batch-running"),
        marker("batch-asked"),
        marker("batch-alive"),
    );

    // Start the turn, but do NOT pump to idle — the tool runs until it is asked.
    h.type_str("run the command");
    h.press(KeyCode::Enter);

    // Wait until the shell tool is actually in flight: its `ToolStart` has
    // landed and been applied to the app's transcript (open, not done).
    h.await_tool_start("shell").await;
    // Cancelling before the command runs would prove nothing.
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while !running.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the command runs");

    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.running(), "the turn was cancelled");
    // Await the aborted turn task so its future — and with it the batch guard
    // — is dropped before we ask.
    h.app.reap_cancelled_turn().await;

    // A command that is still alive looks for the question every tenth of a
    // second, so four seconds leaves room for its answer.
    std::fs::write(&asked, "").unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    assert!(
        !alive.exists(),
        "the tool task was aborted, not detached — the command must not survive the cancel"
    );

    // The open tool block settles as a failed call (the same repair a resumed
    // session gets), not a live spinner.
    let settled = h.app.transcript().iter().any(|e| {
        matches!(&e.kind, EntryKind::Tool { name, done, ok, .. }
            if name == "shell" && *done && !*ok)
    });
    assert!(settled, "the cancelled tool block settled as failed");
}

/// A failed provider turn shows its error exactly once: the turn driver's
/// `[error]` notice is the one entry, drawn in the error colour behind the
/// error bar and shortened to the message its JSON body carries — `/verbose`
/// draws the whole stored text instead.
#[tokio::test]
async fn a_failed_turn_shows_its_error_once_in_error_colour() {
    let body =
        r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#;
    let mut h = Harness::new(vec![MockReply::Error {
        status: 401,
        body: body.to_string(),
    }])
    .await;
    h.submit("hello").await;

    // Exactly one entry carries the failure — a second push of the same text
    // (the frontend's own Done handler) would make two.
    let carrying: Vec<String> = h
        .app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::System(t) | EntryKind::Notice(t) => Some(t.clone()),
            _ => None,
        })
        .filter(|t| t.contains("Incorrect API key provided"))
        .collect();
    assert_eq!(carrying.len(), 1, "the error is shown once: {carrying:?}");

    // Nord, where the readable error text differs from the mark's error
    // colour — Tokyo Night's two are the same colour, so the assertion below
    // would pass either way. Set before the first frame: the render caches
    // hold the rows a frame draws.
    h.app.theme = crate::theme::Theme::load(Some("nord"), hrdr_app::ColorDepth::TrueColor);
    let screen = h.render();
    assert!(
        screen.contains("401 Unauthorized: Incorrect API key provided"),
        "the readable message is missing:\n{screen}"
    );
    assert!(
        !screen.contains("chat endpoint returned"),
        "the status preamble is still drawn:\n{screen}"
    );
    assert!(
        !screen.contains("[error]"),
        "the marker is still drawn:\n{screen}"
    );

    // Error colour: the bar down the block's left edge, and the message.
    let buf = h.frame();
    let y = (0..buf.area.height)
        .find(|&y| {
            (0..buf.area.width)
                .filter_map(|x| buf.cell(Position::new(x, y)).map(|c| c.symbol()))
                .collect::<String>()
                .contains("401 Unauthorized")
        })
        .unwrap_or_else(|| panic!("no row with the message:\n{screen}"));
    let bar = buf.cell(Position::new(0, y)).expect("the bar cell");
    assert_eq!(
        bar.symbol(),
        crate::ui::BORDER_BAR,
        "the error bar is drawn"
    );
    assert_eq!(bar.fg, h.app.theme.error, "the bar wears the error colour");
    let first = buf
        .cell(Position::new(2, y))
        .expect("the first content cell");
    assert_eq!(
        first.fg, h.app.theme.error_text,
        "the message is drawn in the readable error colour"
    );

    // /verbose draws the whole stored text instead of the shortening.
    h.app.verbose = true;
    let screen = h.render();
    assert!(
        screen.contains("chat endpoint returned"),
        "/verbose should show the whole text:\n{screen}"
    );
}
