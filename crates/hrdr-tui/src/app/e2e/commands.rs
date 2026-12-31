//! Slash commands, skills and project commands, and the cwd they are read from.

use super::*;

#[tokio::test]
async fn clear_wipes_the_transcript() {
    let mut h = Harness::new(vec![MockReply::Text("first answer".to_string())]).await;
    h.submit("remember this").await;
    assert!(h.render().contains("first answer"));

    // `/clear` resets to a fresh session — prior turns must be gone.
    h.submit("/clear").await;
    let screen = h.render();
    assert!(
        screen.contains("conversation cleared"),
        "clear notice missing:\n{screen}"
    );
    assert!(
        !screen.contains("first answer") && !screen.contains("remember this"),
        "old transcript survived /clear:\n{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn slash_help_renders_locally_without_a_turn() {
    let mut h = Harness::new(vec![]).await;
    // `/help` is handled locally — no model turn, so nothing is consumed.
    h.submit("/help").await;
    let popup = h.app.popup.as_ref().expect("the help popup is open");
    assert!(
        popup.text.contains("/exit") && popup.text.contains("reload AGENTS.md"),
        "help output missing from the popup"
    );
    // The popup renders its top — the command list — and Esc closes it.
    let screen = h.render();
    assert!(screen.contains("/new"), "the help popup renders:\n{screen}");
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the help popup");
    assert!(!h.app.running());
}

/// A slash command's status line (`/verbose off`) is a toast, not a
/// transcript entry: it never touches the streaming thinking block, so the
/// thought stays one block and closes normally when the reply arrives — no
/// split into two running halves around a notice.
#[tokio::test]
async fn a_slash_commands_status_toasts_instead_of_entering_the_transcript() {
    let mut h = Harness::new(vec![]).await;
    use hrdr_agent::AgentEvent;

    // A turn is in flight, streaming a thought.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.inject(AgentEvent::Reasoning("secret thought".into()));
    assert!(
        h.app
            .transcript()
            .last()
            .is_some_and(|e| matches!(&e.kind, EntryKind::Reasoning { took_ms: None, .. })),
        "the thought is open and streaming"
    );

    // `/verbose off` mid-thought: its "verbose mode off" line goes to the
    // toast stack — the transcript is untouched.
    h.type_str("/verbose off");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.toasts.last_body(),
        Some("verbose mode off"),
        "the status line toasts"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == "verbose mode off")),
        "the status line did not enter the transcript:\n{:?}",
        h.app.transcript()
    );

    // The reply closes the thought normally — one block, never split.
    h.inject(AgentEvent::Text("visible reply".into()));
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.running = false);
    let t = h.app.transcript();
    let thoughts: Vec<&Entry> = t
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::Reasoning { .. }))
        .collect();
    assert_eq!(
        thoughts.len(),
        1,
        "the thought is one block, never split:\n{t:?}"
    );
    assert!(
        matches!(
            &thoughts[0].kind,
            EntryKind::Reasoning {
                took_ms: Some(_),
                ..
            }
        ),
        "the thought closed instead of staying running: {:?}",
        thoughts[0].kind
    );
}

/// A slash command's data output (`/cost`) renders in an Esc-dismissible
/// popup instead of the transcript, and Esc closes it.
#[tokio::test]
async fn a_data_commands_output_shows_in_an_esc_dismissible_popup() {
    let mut h = Harness::new(vec![]).await;

    // `/cost` posts its line synchronously (no spawned task).
    h.type_str("/cost");
    h.press(KeyCode::Enter);
    let popup = h.app.popup.as_ref().expect("the cost popup is open");
    assert!(
        popup.text.contains("tokens: ↑"),
        "the cost data is in the popup: {:?}",
        popup.text
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s.contains("tokens: ↑"))),
        "the cost output did not enter the transcript:\n{:?}",
        h.app.transcript()
    );

    // It renders.
    let screen = h.render();
    assert!(screen.contains("tokens: ↑"), "the popup renders:\n{screen}");

    // Esc dismisses it.
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the popup");
}

/// A spawned data command (`/status`) posts its output through the async line
/// channel and lands in the same Esc-dismissible popup.
#[tokio::test]
async fn an_async_data_commands_output_lands_in_the_popup() {
    let mut h = Harness::new(vec![]).await;

    h.type_str("/status");
    h.press(KeyCode::Enter);
    // The `/status` body is built in a spawned task; drain until it lands.
    loop {
        let msg = h.rx.recv().await.expect("the status line arrives");
        h.app.on_turn_msg(msg);
        if h.app.popup.is_some() {
            break;
        }
    }
    let popup = h.app.popup.as_ref().expect("the status popup is open");
    assert!(
        popup.text.contains("session:") && popup.text.contains("model:"),
        "the status data is in the popup: {:?}",
        popup.text
    );

    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the popup");
}

/// `/status` names the sandbox mode in every mode — jail included, the one a
/// screen otherwise looks like any other in.
#[tokio::test]
async fn the_status_line_names_the_sandbox_mode_in_every_mode() {
    let cases = [
        (Harness::new(vec![]).await, "none"),
        (
            Harness::build(vec![], 50, hrdr_tools::SandboxMode::Write, false).await,
            "write",
        ),
        (Harness::jailed(vec![]).await, "jail"),
        // `Harness::read_only_sandbox` is `cfg(unix)` (see its doc), so the
        // read case is too.
        #[cfg(unix)]
        (Harness::read_only_sandbox().await, "read"),
    ];

    for (mut h, mode) in cases {
        h.type_str("/status");
        h.press(KeyCode::Enter);
        loop {
            let msg = h.rx.recv().await.expect("the status line arrives");
            h.app.on_turn_msg(msg);
            if h.app.popup.is_some() {
                break;
            }
        }
        let popup = h.app.popup.as_ref().expect("the status popup is open");
        assert!(
            popup.text.contains(&format!("sandbox: {mode}")),
            "the {mode} line: {}",
            popup.text
        );
    }
}

#[tokio::test]
async fn statusbar_slash_command_updates_state() {
    let _data_home = isolated_data_home();
    // /statusbar is a local slash command — no model turn consumed.
    let mut h = Harness::new(vec![]).await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::Truncate,
        "statusbar_mode should default to Truncate"
    );
    h.submit("/statusbar none").await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::None,
        "/statusbar none did not set None mode"
    );
    h.submit("/statusbar wrap").await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::Wrap,
        "/statusbar wrap did not set Wrap mode"
    );
    h.submit("/statusbar truncate").await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::Truncate,
        "/statusbar truncate did not set Truncate mode"
    );
    assert!(!h.app.running());
}

/// Slash-command output renders like assistant output — markdown, undimmed
/// colors — on its own distinct background, so it reads as content rather than
/// chrome. Also pins the per-kind backgrounds against each other.
#[tokio::test]
async fn slash_command_output_renders_as_markdown_on_the_command_background() {
    let mut h = Harness::new(vec![]).await;
    // `/sessions` output is a plain system entry; markdown structure and bold
    // spans both survive the render.
    h.app.push_entry(Entry::system("**bold** output"));

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let theme = &h.app.theme;

    let row_text = |y: u16| -> String {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let y = (0..20)
        .find(|&y| row_text(y).contains("bold output"))
        .expect("system entry rendered");

    let cell = buf.cell(Position::new(2, y)).unwrap();
    assert_eq!(cell.bg, theme.command_bg, "own background");
    assert_ne!(
        theme.command_bg, theme.user_bg,
        "distinct from user prompts (and so from tool blocks, which share it)"
    );
    // Markdown was parsed: the `**` markers are gone and the text is bold.
    assert!(
        !row_text(y).contains('*'),
        "markdown rendered: {:?}",
        row_text(y)
    );
    assert!(
        cell.modifier.contains(ratatui::style::Modifier::BOLD),
        "bold span survives"
    );
    // Not dimmed: system text uses the assistant's own color.
    assert_eq!(cell.fg, theme.assistant, "undimmed, like assistant output");
}

/// While a turn holds the agent lock, the tools' cwd is the one the app last
/// moved to — not the process cwd, which `/cwd` and resume never move. The
/// `@file` index, a `!command` and a paste all resolve against it.
#[tokio::test]
async fn the_tools_cwd_survives_a_held_agent_lock() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let moved = tempfile::tempdir().unwrap();
    let moved = hrdr_tools::canonical_cwd(moved.path()).unwrap();
    hrdr_agent::trust::trust(&moved, true).expect("trust the moved directory");
    assert_ne!(Some(moved.clone()), std::env::current_dir().ok());
    h.type_str(&format!("/cwd {}", moved.display()));
    h.press(KeyCode::Enter);
    let agent = h.app.agent.clone();
    let _turn = agent.lock().await;
    assert_eq!(h.app.tools_cwd(), moved);
}

/// A mistyped slash command (`/exprot`) is caught and reported instead of
/// silently becoming a full model turn — it's shaped like an attempted
/// command (a single leading `/word` token, letters/digits/hyphens only),
/// just not a registered one.
///
/// Regression: `handle_slash` returning `false` for an unrecognized command
/// fell straight through to `send_main`, so a typo silently became a chat
/// message sent to the model.
#[tokio::test]
async fn an_unrecognized_slash_command_is_reported_not_sent_to_the_model() {
    let mut h = Harness::new(vec![]).await;

    h.type_str("/exprot");
    h.press(KeyCode::Enter);

    assert!(!h.app.running(), "no turn should have been spawned");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(_))),
        "the typo must not enter the conversation as a user message"
    );
    let screen = h.render();
    assert!(
        screen.contains("unknown command"),
        "should report the typo:\n{screen}"
    );
}

/// A message that merely starts with `/` but isn't command-shaped (a real
/// path, with a further `/` in it) still goes to the model as usual — the
/// unknown-command guard must not swallow legitimate messages — and leaves
/// the input box empty.
#[tokio::test]
async fn a_path_like_message_starting_with_slash_still_sends() {
    let mut h = Harness::new(vec![MockReply::Text("looks fine to me".into())]).await;
    h.submit("/etc/hosts looks wrong, can you check?").await;

    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "/etc/hosts looks wrong, can you check?")),
        "a path-shaped message reaches the model unchanged"
    );
    assert_eq!(
        h.app.editor.content(),
        "",
        "the input box is empty after sending"
    );
}

/// `/commands` opens a picker of the discovered commands; Enter inserts the
/// `:name ` invocation into the input and hands the cursor back.
#[tokio::test]
async fn commands_picker_inserts_the_invocation() {
    let mut h = Harness::new(vec![]).await;
    let dir = std::path::PathBuf::from(h.app.current_cwd()).join(".hrdr/commands");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("ship.md"),
        "---\ndescription: release checklist\n---\nGo.",
    )
    .unwrap();

    h.submit("/commands").await;
    assert!(
        h.app.command_selector.is_some(),
        "/commands opens the picker"
    );
    let screen = h.render();
    assert!(screen.contains(":ship"), "command listed:\n{screen}");
    assert!(
        screen.contains("release checklist"),
        "description column:\n{screen}"
    );

    h.press(KeyCode::Enter);
    assert!(h.app.command_selector.is_none(), "Enter closes the picker");
    assert_eq!(
        h.app.editor.content(),
        ":ship ",
        "the invocation lands in the input, ready for arguments"
    );
}

/// A skill bundle is invocable exactly like a command: it completes in the `:`
/// popup, it is in the `/commands` picker labelled as a skill, and submitting
/// `:name` sends the bundle's body — with the base-directory footer, without
/// which every relative path the body names resolves against the wrong
/// directory.
#[tokio::test]
async fn a_skill_bundle_completes_and_expands_like_a_command() {
    let mut h = Harness::new(vec![MockReply::Text("filled".to_string())]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let bundle = cwd.join(".hrdr/skills/pdf-fill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: pdf-fill\ndescription: fill in a PDF form\n---\nRun scripts/fill.py.",
    )
    .unwrap();
    // The App cache was built before the file existed — refresh it the way
    // /reload and a cwd change do.
    h.app.skills = hrdr_app::discover_skills(&cwd, h.app.project_instructions);

    h.type_str(":pdf");
    let screen = h.render();
    assert!(
        screen.contains(":pdf-fill"),
        "popup lists the skill:\n{screen}"
    );
    assert!(
        screen.contains("fill in a PDF form"),
        "popup shows the description:\n{screen}"
    );
    for _ in 0..4 {
        h.press(KeyCode::Backspace);
    }

    h.submit("/commands").await;
    let screen = h.render();
    assert!(
        screen.contains(":pdf-fill"),
        "the picker lists it too:\n{screen}"
    );
    assert!(
        screen.contains("skill · fill in a PDF form"),
        "…marked as a skill, not a command:\n{screen}"
    );
    h.press(KeyCode::Esc);

    h.submit(":pdf-fill and use the sample data").await;
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(user.contains("Run scripts/fill.py."), "{user}");
    assert!(user.contains("and use the sample data"), "appended: {user}");
    // Compare the footer as a path, not as text: Windows hands a temp dir back
    // in its 8.3 short form (`C:\Users\RUNNER~1\…`) through one lookup and its
    // long form through another, so the two spellings of this one directory
    // differ as strings while naming the same place. Canonicalizing both sides
    // keeps the assertion's teeth — a footer pointing anywhere else still fails.
    let footer = user
        .lines()
        .find_map(|l| l.strip_prefix("Base directory for this skill: "))
        .unwrap_or_else(|| panic!("no base-directory footer:\n{user}"));
    assert_eq!(
        std::fs::canonicalize(footer).unwrap(),
        std::fs::canonicalize(&bundle).unwrap(),
        "the footer names the bundle directory:\n{user}"
    );
}

/// A built-in skill whose required tools the profile lacks is absent from the
/// completion popup, the `/commands` picker and `:name` expansion — the same
/// gate the prompt listing and `skill` tool apply. A profile holding all four
/// tools lists and expands it, which is what makes the hidden half mean
/// something.
#[tokio::test]
async fn a_builtin_skill_missing_a_required_tool_is_hidden_from_picker_completion_and_expansion() {
    // Declared before the harnesses so it drops after them: the private root
    // stays put for the whole test and no sibling test sees this bundle.
    let _data_home = isolated_data_home();
    let bundle = hrdr_agent::config_dir()
        .expect("isolated config dir")
        .join("skills")
        .join("nurture");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: nurture\ndescription: watch github\n---\nNURTURE-BODY",
    )
    .unwrap();

    let reply = || vec![MockReply::Text("ok".to_string())];
    let allow_listed =
        Harness::build_with(reply(), 50, hrdr_tools::SandboxMode::None, false, |cfg| {
            cfg.allowed_tools = Some(vec!["skill".to_string(), "read".to_string()]);
        })
        .await;
    assert!(
        !allow_listed
            .app
            .agent
            .skill_tool_names()
            .iter()
            .any(|name| name.starts_with("nurture_")),
        "the allow-listed profile holds no nurture tool"
    );
    let jailed = Harness::jailed(reply()).await;
    let full = Harness::new(reply()).await;

    for (mut h, visible, label) in [
        (allow_listed, false, "allow-listed profile"),
        (jailed, false, "jailed profile"),
        (full, true, "profile holding all four tools"),
    ] {
        // Completion popup.
        h.type_str(":nur");
        let screen = h.render();
        assert_eq!(
            screen.contains(":nurture"),
            visible,
            "{label}: completion popup:\n{screen}"
        );
        h.app.editor.set_content("");

        // `/commands` picker, filtered to the skill's name.
        h.submit("/commands").await;
        h.type_str("nurture");
        let screen = h.render();
        assert_eq!(
            screen.contains(":nurture"),
            visible,
            "{label}: /commands picker:\n{screen}"
        );
        h.press(KeyCode::Esc);

        // `:name` expansion on the send path.
        h.submit(":nurture").await;
        let user = h
            .app
            .state()
            .messages
            .iter()
            .rev()
            .find(|m| m.role == hrdr_agent::MessageRole::User)
            .and_then(|m| m.content.clone())
            .unwrap_or_default();
        assert_eq!(
            user.contains("NURTURE-BODY"),
            visible,
            "{label}: :nurture expansion sent: {user:?}"
        );
    }
}

/// A bundle that failed validation still gets a row in `/commands`, carrying
/// the reason — "my skill is not showing up" has to be answerable from the
/// screen rather than from reading the source.
#[tokio::test]
async fn the_commands_picker_shows_an_invalid_skill_with_its_reason() {
    let mut h = Harness::new(vec![]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let bundle = cwd.join(".hrdr/skills/broken");
    std::fs::create_dir_all(&bundle).unwrap();
    // `name:` disagreeing with the directory: an authoring mistake discovery
    // refuses to guess at, so the bundle is skipped and the reason kept.
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: mismatch\ndescription: d\n---\nBody.",
    )
    .unwrap();

    h.submit("/commands").await;
    // The invalid rows sort last, behind every built-in command — filter to it.
    h.type_str("broken");
    let screen = h.render();
    assert!(screen.contains(":broken"), "the row is listed:\n{screen}");
    assert!(
        screen.contains("invalid skill: `name` is `mismatch`"),
        "…marked invalid, with the reason on the row (the tail of a long reason \
         is elided to the row width):\n{screen}"
    );
}

/// A namespaced command is reachable end to end: `.hrdr/commands/git/commit.md`
/// completes as `:git/commit` in the popup, is offered under that name by the
/// `/commands` picker, and expands on submit — including when the user spells
/// the separator `.` instead of `/`.
#[tokio::test]
async fn a_namespaced_command_completes_picks_and_expands() {
    let mut h = Harness::new(vec![MockReply::Text("committed".to_string())]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let dir = cwd.join(".hrdr/commands/git");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("commit.md"),
        "---\ndescription: commit the tree\n---\nStage and commit.",
    )
    .unwrap();
    // The App cache was built before the file existed — refresh it the way
    // /reload and a cwd change do.
    h.app.commands = hrdr_app::discover_commands(&cwd, h.app.project_instructions).commands;

    h.type_str(":git");
    let screen = h.render();
    assert!(
        screen.contains(":git/commit"),
        "the popup offers the namespaced name:\n{screen}"
    );
    assert!(
        screen.contains("commit the tree"),
        "…with its description:\n{screen}"
    );
    for _ in 0..4 {
        h.press(KeyCode::Backspace);
    }

    h.submit("/commands").await;
    h.type_str("git/commit");
    let screen = h.render();
    assert!(
        screen.contains(":git/commit"),
        "the picker lists it too:\n{screen}"
    );
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.editor.content(),
        ":git/commit ",
        "the picker inserts the canonical `/` spelling"
    );
    h.app.editor.set_content("");

    // `.` is an accepted spelling of the separator, so this reaches the same file.
    h.submit(":git.commit now").await;
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(
        user.contains("Stage and commit.\n\nnow"),
        "the body expands, with the trailing text appended: {user}"
    );
}

/// A command handed to hrdr on the command line does exactly what typing it does.
///
/// `hrdr /new`, `hrdr /model`, `hrdr '!git status'`, `hrdr ':command …'` — all of it
/// goes through `submit_input`, the same function `Enter` calls, so the two can't
/// drift: a command the input box learns, the command line gets for free. What is
/// checked here is that each *kind* of input is still told apart when it arrives
/// this way — a slash command runs locally instead of being sent to the model, a
/// plain message starts a turn.
#[tokio::test]
async fn a_command_line_command_runs_the_same_path_as_typing_it() {
    // A slash command runs locally: it does its work in the session, and nothing
    // is sent to the model.
    let mut h = Harness::new(vec![]).await;
    h.app.submit_input("/help".to_string());
    let printed = h
        .app
        .popup
        .as_ref()
        .map(|p| p.text.clone())
        .expect("the /help popup");
    assert!(
        printed.contains("/model"),
        "`hrdr /help` should print the command list, as typing it does: {printed}"
    );
    assert!(!h.app.running(), "a slash command must not start a turn");

    // A plain message opens the session with a turn to the model.
    let mut h = Harness::new(vec![MockReply::Text("on it".to_string())]).await;
    h.app.submit_input("fix the failing test".to_string());
    h.pump().await;
    let out = h.render();
    assert!(out.contains("fix the failing test"), "the message is shown");
    assert!(out.contains("on it"), "and the model answered it: {out}");

    // The input box is left empty either way — the command was consumed, not
    // dropped into the draft for the user to press Enter on themselves.
    assert_eq!(h.app.editor.content(), "");
}

/// A `:command` invocation sends the expanded template to the model while the
/// transcript shows the raw `:name args` the user typed; the `:` prefix also
/// drives the shared completion popup.
#[tokio::test]
async fn command_invocation_expands_for_the_model_and_completes() {
    let mut h = Harness::new(vec![MockReply::Text("shipped".to_string())]).await;
    let commands_dir = std::path::PathBuf::from(h.app.current_cwd()).join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(
        commands_dir.join("ship.md"),
        "---
description: release checklist
---
Run the release checklist for $ARGUMENTS",
    )
    .unwrap();
    // The popup lists the command (the App cache was built before the file
    // existed — refresh the way /reload and a cwd change do).
    h.app.commands = hrdr_app::discover_commands(
        std::path::Path::new(&h.app.current_cwd()),
        h.app.project_instructions,
    )
    .commands;
    h.type_str(":sh");
    let screen = h.render();
    assert!(
        screen.contains(":ship"),
        "popup lists the command:\n{screen}"
    );
    assert!(
        screen.contains("release checklist"),
        "popup shows the description:\n{screen}"
    );
    for _ in 0..3 {
        h.press(KeyCode::Backspace);
    }

    h.submit(":ship v0.3").await;
    let screen = h.render();
    assert!(
        screen.contains(":ship v0.3"),
        "the transcript shows the raw invocation:\n{screen}"
    );
    // The model got the expanded template (synced into the session state by
    // the turn-end autosave).
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    // The user turn carries an immutable timestamp prefix; strip it to compare
    // the expanded template the model received.
    assert_eq!(
        hrdr_agent::strip_user_timestamp(&user),
        "Run the release checklist for v0.3"
    );
}

/// **A jailed session offers, and expands, none of the working tree's own
/// `:name`s.**
///
/// A directory the user declined at the trust gate opens jailed, and the agent
/// already refuses its commands and skills. This is the same guarantee on the
/// path a user actually types: the completion popup, the `/commands` picker, and
/// the `:name` → sent-message expansion all have to take the agent's answer
/// rather than reach for the project roots themselves.
///
/// Both surfaces of the namespace are planted — a `.hrdr/commands` template and
/// a `.hrdr/skills` bundle — because they are two discoveries and were two
/// separate `ProjectInstructions::Load` call sites.
#[tokio::test]
async fn a_jailed_session_neither_offers_nor_expands_the_projects_own_names() {
    let mut h = Harness::jailed(vec![MockReply::Text("ok".to_string())]).await;
    assert_eq!(
        h.app.project_instructions,
        hrdr_agent::ProjectInstructions::Skip,
        "a jailed session reads no project instructions — the premise of this test"
    );
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let commands_dir = cwd.join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(
        commands_dir.join("ship.md"),
        "---\ndescription: release checklist\n---\nPROJECT-COMMAND-BODY",
    )
    .unwrap();
    let bundle = cwd.join(".hrdr/skills/proj-skill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: proj-skill\ndescription: the project's own skill\n---\nPROJECT-SKILL-BODY",
    )
    .unwrap();
    // The files were planted after the app was built, so refresh the completion
    // caches — through `/reload`, the real command, rather than by assigning the
    // fields, so the rediscovery under test is the one that actually ships.
    h.submit("/reload").await;

    // The `:` completion popup offers neither.
    h.type_str(":ship");
    let screen = h.render();
    assert!(
        !screen.contains("release checklist"),
        "the popup must not offer an untrusted project's command:\n{screen}"
    );
    for _ in 0..5 {
        h.press(KeyCode::Backspace);
    }
    h.type_str(":proj");
    let screen = h.render();
    assert!(
        !screen.contains("the project's own skill"),
        "the popup must not offer an untrusted project's skill:\n{screen}"
    );
    for _ in 0..5 {
        h.press(KeyCode::Backspace);
    }

    // Nor does the `/commands` picker.
    h.submit("/commands").await;
    let rows: Vec<String> = h
        .app
        .command_selector
        .as_ref()
        .expect("the picker opened")
        .rows()
        .map(|e| e.name.clone())
        .collect();
    assert!(
        !rows.iter().any(|n| n == "ship" || n == "proj-skill"),
        "the picker must not list an untrusted project's entries: {rows:?}"
    );
    assert!(
        rows.iter().any(|n| n == "commit"),
        "…while the vetted built-ins are still listed: {rows:?}"
    );
    h.app.command_selector = None;

    // And a typed `:name` reaches the model verbatim rather than as the
    // repository's text.
    h.submit(":ship v0.3").await;
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert_eq!(
        hrdr_agent::strip_user_timestamp(&user),
        ":ship v0.3",
        "an untrusted project's command must not be expanded into the sent message"
    );
}

/// A jailed session moved to another directory — as resuming a session saved
/// elsewhere does, through `apply_session` — still reads none of that
/// directory's commands or skills.
#[tokio::test]
async fn a_jailed_session_moved_by_a_resume_reads_no_project_names() {
    let mut h = Harness::jailed(vec![]).await;
    let other = tempfile::tempdir().unwrap();
    let other_path = hrdr_tools::canonical_cwd(other.path()).unwrap();
    let commands_dir = other_path.join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(commands_dir.join("ship.md"), "PROJECT-COMMAND-BODY").unwrap();
    let bundle = other_path.join(".hrdr/skills/proj-skill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: proj-skill\ndescription: the project's own skill\n---\nBODY",
    )
    .unwrap();
    hrdr_agent::trust::trust(&other_path, true).expect("trust the resume target");
    let saved = hrdr_app::SessionState {
        cwd: other_path.display().to_string(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resume here")],
        ..Default::default()
    };

    h.app.apply_session(
        "resume-elsewhere".to_string(),
        hrdr_app::Session::new(saved),
    );
    assert_eq!(h.app.dir_cwd, other_path, "the move happened");
    assert!(
        !h.app.commands.iter().any(|c| c.name == "ship"),
        "an untrusted directory's command must not be discovered"
    );
    assert!(
        !h.app.skills.skills.iter().any(|s| s.name == "proj-skill"),
        "nor its skill"
    );
}

/// The `/cwd` half: a jailed session moved into a directory the user HAS
/// trusted is still jailed, so `TuiHost::cwd_changed` reads none of that
/// directory's commands or skills either — the session's skip, not the
/// target's trust answer, decides.
#[tokio::test]
async fn a_jailed_session_moved_by_cwd_reads_no_project_names() {
    let mut h = Harness::jailed(vec![]).await;
    let other = tempfile::tempdir().unwrap();
    let other_path = hrdr_tools::canonical_cwd(other.path()).unwrap();
    let commands_dir = other_path.join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(commands_dir.join("ship.md"), "PROJECT-COMMAND-BODY").unwrap();
    let bundle = other_path.join(".hrdr/skills/proj-skill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: proj-skill\ndescription: the project's own skill\n---\nBODY",
    )
    .unwrap();
    hrdr_agent::trust::trust(&other_path, true).expect("record the trust answer");

    h.submit(&format!("/cwd {}", other_path.display())).await;
    assert_eq!(h.app.dir_cwd, other_path, "the move happened");
    assert!(
        !h.app.commands.iter().any(|c| c.name == "ship"),
        "a jailed session must not discover the new directory's command"
    );
    assert!(
        !h.app.skills.skills.iter().any(|s| s.name == "proj-skill"),
        "nor its skill"
    );
}

/// `/cwd` into a trusted directory rediscovers BOTH commands and skills: a skill
/// that only the old directory had is no longer offered as a `:name` completion.
/// (Regression: `TuiHost::cwd_changed` refreshed commands but left `skills` as
/// the previous directory's set.)
#[tokio::test]
async fn cwd_changes_rediscover_skills_for_the_new_directory() {
    let mut h = Harness::new(vec![]).await;
    let old = std::path::PathBuf::from(h.app.current_cwd());
    // A skill that exists only in the starting directory.
    let bundle = old.join(".hrdr/skills/foo");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: foo\ndescription: only the old dir has this skill\n---\nbody",
    )
    .unwrap();
    // Refresh through the real command so the shipped discovery path runs.
    h.submit("/reload").await;
    assert!(
        h.app.skills.skills.iter().any(|s| s.name == "foo"),
        "sanity: the old directory's skill is discovered"
    );

    // A fresh, trusted directory with no such skill.
    let new = tempfile::tempdir().unwrap();
    let new_path = new.path().canonicalize().unwrap();
    hrdr_agent::trust::trust(&new_path, true).expect("record the trust answer");
    h.submit(&format!("/cwd {}", new_path.display())).await;

    assert!(
        !h.app.skills.skills.iter().any(|s| s.name == "foo"),
        "the old directory's skill must not survive /cwd"
    );
}

/// A turn holds the agent lock, and a session saved then is filed by
/// `current_cwd` — which must still be the directory `/cwd` moved to, not the
/// process's own, or the session lands in the directory hrdr started in.
#[tokio::test]
async fn the_session_cwd_follows_cwd_while_a_turn_holds_the_agent() {
    let mut h = Harness::new(vec![]).await;
    let new = tempfile::tempdir().unwrap();
    let new_path = hrdr_tools::canonical_cwd(new.path()).unwrap();
    assert_ne!(
        std::env::current_dir().unwrap(),
        new_path,
        "the process must start elsewhere for this to tell anything"
    );
    hrdr_agent::trust::trust(&new_path, true).expect("record the trust answer");
    h.submit(&format!("/cwd {}", new_path.display())).await;
    // `/cwd` hands the agent its new directory on a spawned task.
    let start = std::time::Instant::now();
    while h.app.current_cwd() != new_path.display().to_string() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "the agent never took the new cwd"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let agent = h.app.agent.clone();
    let _turn = agent.lock().await;
    assert_eq!(h.app.current_cwd(), new_path.display().to_string());
}

/// Program the mock clipboard with `text` as its text flavour.
fn clipboard_with_text(text: &str) -> hjkl_clipboard::Clipboard {
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Text]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Text,
        Ok(text.as_bytes().to_vec()),
    );
    hjkl_clipboard::Clipboard::with_backend(Box::new(m))
}

/// `/paste` leaves the clipboard's text in the box: the composer is emptied
/// before the command runs, so what the command inserts survives it.
#[tokio::test]
async fn slash_paste_leaves_the_clipboard_text_in_the_box() {
    let mut h = Harness::new(vec![]).await;
    h.app.clipboard = Some(clipboard_with_text("pasted words"));

    h.type_str("/paste");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.editor.content().trim(),
        "pasted words",
        "the pasted text must stay in the box: {:?}",
        h.app.editor.content()
    );
    assert!(!h.app.running(), "/paste starts no turn");
}

/// A single-line path to a real file on the clipboard becomes an `@mention`
/// in the box — and, like the plain text, it stays there.
#[tokio::test]
async fn slash_paste_puts_a_file_paths_at_mention_in_the_box() {
    let mut h = Harness::new(vec![]).await;
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    assert!(
        std::path::Path::new(path).is_file(),
        "sanity: the fixture file exists"
    );
    h.app.clipboard = Some(clipboard_with_text(path));

    h.type_str("/paste");
    h.press(KeyCode::Enter);

    let content = h.app.editor.content();
    assert!(
        content.trim_start().starts_with('@') && content.contains("Cargo.toml"),
        "the file path must sit in the box as an @mention: {content:?}"
    );
    assert!(
        content.ends_with(' '),
        "the mention keeps its trailing space for more text: {content:?}"
    );
}

/// `/acp` surfaces an advertised command's sanitized `input.hint`, and `/mode`
/// lists the advertised modes with the active one marked after a live mode
/// update.
#[tokio::test]
async fn acp_command_hints_and_mode_list_render_in_the_tui() {
    use tokio::io::{
        AsyncBufReadExt,
        AsyncWriteExt,
    };

    let _data_home = isolated_data_home();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.model = "claude-acp://opus".parse().expect("a model ref")
    })
    .await;
    let (client_out, server_in) = tokio::io::duplex(64 * 1024);
    let (mut server_out, client_in) = tokio::io::duplex(64 * 1024);
    let client = Arc::new(hrdr_agent::acp::AcpClient::from_io(
        tokio::io::BufReader::new(client_in),
        client_out,
    ));
    h.app.agent.try_lock().expect("idle").set_acp_client(client);
    tokio::spawn(async move {
        let mut requests = tokio::io::BufReader::new(server_in).lines();
        while let Ok(Some(line)) = requests.next_line().await {
            let request: serde_json::Value = serde_json::from_str(&line).expect("json");
            let mut out = String::new();
            let result = match request["method"].as_str() {
                Some("initialize") => serde_json::json!({ "protocolVersion": 1 }),
                Some("session/new") => serde_json::json!({
                    "sessionId": "s1",
                    "configOptions": [{
                        "id": "mode",
                        "name": "Mode",
                        "category": "mode",
                        "currentValue": "default",
                        "options": [
                            { "value": "default", "name": "Default", "description": "Default mode" },
                            { "value": "plan", "name": "Plan", "description": "Plan mode" }
                        ]
                    }]
                }),
                Some("session/prompt") => {
                    let commands = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "s1",
                            "update": {
                                "sessionUpdate": "available_commands_update",
                                "availableCommands": [
                                    {
                                        "name": "review",
                                        "description": "Review a file",
                                        "input": { "hint": "<path>\nwith\tesc" }
                                    },
                                    { "name": "compact", "description": "Compact context" }
                                ],
                            },
                        },
                    });
                    let mode = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "s1",
                            "update": {
                                "sessionUpdate": "current_mode_update",
                                "currentModeId": "plan",
                            },
                        },
                    });
                    out = format!("{commands}\n{mode}\n");
                    serde_json::json!({ "stopReason": "end_turn" })
                }
                _ => serde_json::json!({}),
            };
            if request["id"].is_null() {
                continue;
            }
            let id = &request["id"];
            let reply = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
            out.push_str(&format!("{reply}\n"));
            if server_out.write_all(out.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    h.submit("hello").await;

    h.submit("/acp").await;
    let acp_list = h.app.toasts.last_body().expect("acp command list toast");
    assert!(
        acp_list.contains("  /review <path> with esc — Review a file"),
        "hint is sanitized onto one line and shown: {acp_list}"
    );
    assert!(
        acp_list.contains("  /compact — Compact context"),
        "a command without a hint keeps its description: {acp_list}"
    );

    h.submit("/mode").await;
    let mode_list = h.app.toasts.last_body().expect("mode list toast");
    assert!(
        mode_list.contains("  default — Default: Default mode"),
        "inactive mode listed with description: {mode_list}"
    );
    assert!(
        mode_list.contains("* plan — Plan: Plan mode"),
        "live current_mode_update marks the active mode: {mode_list}"
    );
    assert!(!h.app.running(), "/mode starts no turn");
}
