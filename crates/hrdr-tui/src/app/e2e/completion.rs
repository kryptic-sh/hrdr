//! The completion popup: commands, arguments, paths and `@` mentions.

use super::super::completion::CompletionItem;
use super::*;

#[tokio::test]
async fn path_style_completion_labels_preserve_rank_exactness_and_acceptance() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // Seed the walker's raw index so this tests presentation, not filesystem walking.
    let paths = ["nested/file.rs", "nested/deeper/", "other/nested.txt"];
    h.app.file_index = paths
        .iter()
        .map(|p| (p.to_string(), p.to_ascii_lowercase()))
        .collect();
    h.app.file_index_cwd = Some(std::path::PathBuf::from(h.app.current_cwd()));
    for prefix in ["@", "/add ", "/edit "] {
        for style in [false, true] {
            h.app.editor.set_content(&format!("{prefix}nested"));
            h.app.suppress_completions = false;
            let warm = h.app.active_completions().unwrap();
            assert_eq!(
                warm.items
                    .iter()
                    .map(|item| item.insertion.as_str())
                    .collect::<Vec<_>>(),
                ["other/nested.txt", "nested/deeper/", "nested/file.rs"]
            );
            h.render();
            hrdr_agent::persist_setting(
                "unix_style_paths",
                hrdr_agent::ConfigValue::Bool(style),
                false,
            )
            .unwrap();
            h.app.apply_config_reload(true);
            let comp = h.app.active_completions().unwrap();
            assert_eq!(comp.items, warm.items);
            assert_eq!(
                h.app
                    .file_index
                    .iter()
                    .map(|(p, _)| p.as_str())
                    .collect::<Vec<_>>(),
                paths
            );
            let screen = h.render();
            for item in &comp.items {
                assert!(item.is_filesystem_path);
                let expected = if cfg!(windows) && !style {
                    item.insertion.replace('/', "\\")
                } else {
                    item.insertion.clone()
                };
                assert!(
                    screen.contains(&expected),
                    "missing {expected:?}:\n{screen}"
                );
            }
            for (idx, item) in comp.items.iter().enumerate() {
                h.app.editor.set_content(&format!("{prefix}nested"));
                h.app.suppress_completions = false;
                h.app.completion_idx = idx;
                assert!(!h.app.completion_is_exact(&comp, idx));
                h.press(KeyCode::Tab);
                let space = if prefix == "@" && item.insertion.ends_with('/') {
                    ""
                } else {
                    " "
                };
                assert_eq!(
                    h.app.editor.content(),
                    format!("{prefix}{}{space}", item.insertion)
                );
                assert!(h.app.completion_is_exact(&comp, idx));
            }
        }
    }
    // A style flip also restyles an unchanged cache, without adding style to its key.
    h.app.editor.set_content("@nested");
    h.app.suppress_completions = false;
    h.app.cfg.unix_style_paths = true;
    let warm = h.app.active_completions().unwrap();
    h.render();
    h.app.cfg.unix_style_paths = false;
    let screen = h.render();
    let expected = if cfg!(windows) {
        r"nested\file.rs"
    } else {
        "nested/file.rs"
    };
    assert!(screen.contains(expected), "{screen}");
    assert_eq!(h.app.active_completions().unwrap().items, warm.items);
    h.app.completion_idx = 2;
    h.press(KeyCode::Tab);
    assert_eq!(h.app.editor.content(), "@nested/file.rs ");
}

#[tokio::test]
async fn path_style_completion_nonpath_rows_stay_verbatim() {
    use super::super::completion::{CompletionItem, CompletionKind, Completions};
    let mut h = Harness::new(vec![]).await;
    for style in [false, true] {
        h.app.cfg.unix_style_paths = style;
        for (input, insertion, kind) in [
            (
                "@ag",
                r"agent/team\name",
                CompletionKind::Mention { token_start: 0 },
            ),
            (":co", r":command/group\name", CompletionKind::Command),
            (
                "/model co",
                r"choice/group\name",
                CompletionKind::Arg { token_start: 7 },
            ),
        ] {
            for description in [r"description/with\slashes", ""] {
                h.app.editor.set_content(input);
                h.app.suppress_completions = false;
                h.app.completion_idx = 0;
                let item = CompletionItem::from((insertion.into(), description.into()));
                assert!(!item.is_filesystem_path);
                h.app.completion_cache = Some((
                    input.into(),
                    h.app.completion_generation,
                    Some(Completions {
                        kind: kind.clone(),
                        anchor_col: 0,
                        items: vec![item],
                    }),
                ));
                let screen = h.render();
                assert!(screen.contains(insertion), "{screen}");
                assert!(screen.contains(description), "{screen}");
                h.press(KeyCode::Tab);
                let prefix = if input.starts_with('@') {
                    "@"
                } else if input.starts_with('/') {
                    "/model "
                } else {
                    ""
                };
                assert_eq!(h.app.editor.content(), format!("{prefix}{insertion} "));
            }
        }
    }
}

/// Argument completion: after a command name + space, the popup offers the
/// argument's candidate values, anchored at the argument column, and Tab
/// completes just the argument.
#[tokio::test]
async fn argument_completion_offers_values_and_tab_fills_the_argument() {
    for mut h in Harness::in_both_editors().await {
        h.type_str("/statusbar tr");
        let screen = h.render();
        assert!(screen.contains("truncate"), "candidate offered:\n{screen}");
        h.press(KeyCode::Tab);
        assert_eq!(h.app.editor.content(), "/statusbar truncate ");

        // Theme names complete too (built-ins are always registered).
        h.app.editor.set_content("");
        h.type_str("/theme dra");
        assert!(h.render().contains("dracula"), "theme name offered");
        h.press(KeyCode::Tab);
        assert_eq!(h.app.editor.content(), "/theme dracula ");
    }
}

/// Enter on the popup ACCEPTS the highlighted suggestion into the input — it
/// does not submit. Accepting a completion and sending are two distinct presses:
/// the first Enter fills the box (and suppresses the popup), the second sends it.
#[tokio::test]
async fn enter_accepts_a_partial_completion_then_a_second_enter_submits() {
    let _data_home = isolated_data_home();
    for mut h in Harness::in_both_editors().await {
        // A partial slash command: the popup completes to /statusbar.
        h.type_str("/statusba");
        assert!(h.render().contains("/statusbar"), "popup offers /statusbar");

        // First Enter accepts the suggestion into the input; it does NOT submit
        // (submitting would clear the box).
        h.press(KeyCode::Enter);
        assert_eq!(
            h.app.editor.content(),
            "/statusbar ",
            "Enter filled the command into the box without sending it"
        );

        // The popup is suppressed, so the second Enter submits — the input clears.
        h.send_typed();
        assert!(
            h.app.editor.content().is_empty(),
            "the second Enter sent the message"
        );
    }
}

/// A command the user has already typed in full still submits on the FIRST
/// Enter — there is nothing left to accept. This holds even when the popup
/// surfaces the command's canonical alias (`/clear` → suggestion `/new`): the
/// typed command dispatches as-is rather than being replaced by the suggestion.
#[tokio::test]
async fn enter_submits_a_fully_typed_command_in_one_press_despite_an_alias_suggestion() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    h.submit("remember this").await;
    assert!(h.render().contains("answer"));

    // `/clear` is complete (its popup row is the canonical `/new`); one Enter runs it.
    h.type_str("/clear");
    h.press(KeyCode::Enter);
    h.pump().await;
    let screen = h.render();
    assert!(
        screen.contains("conversation cleared"),
        "a fully-typed command submits in one Enter:\n{screen}"
    );
}

/// Every name in the registry runs as typed, aliases included. `/load` used to
/// become `/reload`, which has it in its name.
#[tokio::test]
async fn enter_never_rewrites_a_fully_typed_name() {
    let _data_home = isolated_data_home();
    // By name too, as the registry says nothing of a name it has lost.
    let once_unknown = [
        "/load",
        "/search",
        "/previous",
        "/system",
        "/rails",
        "/temperature",
        "/todos",
        "/todottl",
    ];
    let registry = hrdr_app::SLASH_COMMANDS.iter().map(|(name, _)| *name);
    for name in registry.chain(once_unknown) {
        let mut h = Harness::new(vec![]).await;
        // `/paste` fills the box from the machine's own clipboard.
        h.app.clipboard = None;
        h.type_str(name);
        h.press(KeyCode::Enter);
        // `/exit` leaves the box as it is.
        let left = h.app.editor.content();
        assert!(left.is_empty() || h.app.should_quit, "{name}: {left:?}");
    }
}

fn skill(name: &str) -> hrdr_app::Skill {
    hrdr_app::Skill {
        name: name.to_string(),
        description: "greet the user".to_string(),
        body: "Greet nicely.".to_string(),
        source: "test".to_string(),
        source_path: None,
        base_dir: std::env::temp_dir(),
        license: None,
        compatibility: None,
        metadata: Default::default(),
    }
}

/// A row picked with the arrows is filled in, also when the typed text would run
/// by itself: `/clear` with `/goal` picked used to clear the conversation.
#[tokio::test]
async fn enter_fills_in_a_picked_row_over_a_fully_typed_name() {
    let _data_home = isolated_data_home();
    for (typed, picked) in [
        ("/load", "/reload"),
        ("/clear", "/goal"),
        (":greet", ":greet-all"),
        (":commit", ":commit-all"),
    ] {
        let mut h = Harness::new(vec![]).await;
        for name in ["greet", "greet-all", "commit-all"] {
            h.app.skills.skills.push(skill(name));
        }
        h.type_str(typed);
        let rows = h.app.active_completions().expect("a popup").items;
        let row = rows.iter().position(|row| row.insertion == picked);
        let row = row.unwrap_or_else(|| panic!("{typed} offers {picked}: {rows:?}"));
        assert_ne!(row, 0, "{picked} has to be picked");
        for _ in 0..row {
            h.press(KeyCode::Down);
        }
        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), format!("{picked} "), "{typed}");
        assert!(!h.app.running(), "{typed} is not sent");

        // Down and back up again: the typed name is meant after all.
        h.app.editor.set_content("");
        h.type_str(typed);
        h.press(KeyCode::Down);
        h.press(KeyCode::Up);
        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), "", "{typed} is sent as typed");
    }
}

/// The chosen row that is what was typed has nothing to fill in, wherever it is.
#[tokio::test]
async fn a_row_that_is_typed_in_full_is_exact_below_the_first_too() {
    let mut h = Harness::new(vec![]).await;
    h.app.skills.skills.push(skill("greet"));
    for (typed, other) in [("/clear", "/goal"), (":greet", ":commit")] {
        h.type_str(typed);
        let mut comp = h.app.active_completions().expect("a popup");
        comp.items = [other, typed]
            .map(|row| CompletionItem::from((row.to_string(), String::new())))
            .into();
        assert!(h.app.completion_is_exact(&comp, 1), "{typed}");
        comp.items.reverse();
        assert!(!h.app.completion_is_exact(&comp, 1), "{other} is chosen");
        h.app.editor.set_content("");
    }
}

/// What is searched for is any text, so Enter searches for it.
#[tokio::test]
async fn enter_does_not_replace_a_search_text_by_clear() {
    for typed in ["/search the", "/search ar", "/find ar", "/search "] {
        for mut h in Harness::in_both_editors().await {
            h.type_str(typed);
            h.send_typed();
            assert_eq!(h.app.editor.content(), "", "{typed:?} is sent as typed");
        }
    }
}

/// Change one field of a session's file.
fn set_in_saved_session(cwd: &str, id: &str, field: &str, value: serde_json::Value) {
    let path = hrdr_app::session_file_path(cwd, id);
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    saved[field] = value;
    std::fs::write(&path, saved.to_string()).unwrap();
}

/// `/resume` completes to ids, newest first: for "api" that is `api-old` here.
#[tokio::test]
async fn enter_resumes_the_session_that_is_named_in_full() {
    for typed in ["/resume api", "/load API"] {
        let _data_home = isolated_data_home();
        let mut h = Harness::new(vec![]).await;
        let cwd = h.app.dir_cwd.display().to_string();
        let id = save_hub_test_session("http://127.0.0.1:1/v1", &cwd, "api");
        // The older one: two saves in a row can bear the same second.
        set_in_saved_session(&cwd, &id, "updated", 1_700_000_000.into());
        save_hub_test_session("http://127.0.0.1:1/v1", &cwd, "api old");
        h.type_str(typed);
        let first = h.app.active_completions().expect("a popup").items[0].clone();
        assert_ne!(first.insertion, id, "another session comes first");

        // A row that was picked is filled in, though the text is a name.
        h.app.editor.set_content("");
        h.type_str("/resume API");
        h.press(KeyCode::Down);
        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), format!("/resume {id} "));
        h.app.editor.set_content("");
        h.type_str(typed);

        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), "", "{typed}: sent as typed");
        assert_eq!(h.app.state().id.as_deref(), Some(id.as_str()), "{typed}");
    }
}

/// Sessions are named after their folder, so several share a name. As typed it is
/// the id of the oldest: the popup's first row, the newest, is filled in.
#[tokio::test]
async fn enter_completes_a_name_that_several_sessions_have() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.dir_cwd.display().to_string();
    save_hub_test_session("http://127.0.0.1:1/v1", &cwd, "proj");
    save_hub_test_session("http://127.0.0.1:1/v1", &cwd, "proj");
    let before = h.app.state().id.clone();
    h.type_str("/resume Proj");
    let rows = h.app.active_completions().expect("a popup").items;
    assert_eq!(rows.len(), 2);
    h.press(KeyCode::Enter);
    let filled = format!("/resume {} ", rows[0].insertion);
    assert_eq!(h.app.editor.content(), filled);
    assert_eq!(h.app.state().id, before, "nothing is resumed yet");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.state().id, Some(rows[0].insertion.clone()));
}

/// Nor does it run where the name is no id and `/resume` would take the first row:
/// which of them that is has to be seen first.
#[tokio::test]
async fn enter_completes_a_name_that_two_renamed_sessions_have() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.dir_cwd.display().to_string();
    for name in ["one", "two"] {
        let id = save_hub_test_session("http://127.0.0.1:1/v1", &cwd, name);
        set_in_saved_session(&cwd, &id, "name", "zzz".into());
    }
    h.type_str("/resume zzz");
    let rows = h.app.active_completions().expect("a popup").items;
    assert_eq!(rows.len(), 2);
    h.press(KeyCode::Enter);
    let filled = format!("/resume {} ", rows[0].insertion);
    assert_eq!(h.app.editor.content(), filled);
}

/// `/resume` makes an id of the text before it looks at names. For "api old" that
/// is the id of a session that has another name by now.
#[tokio::test]
async fn enter_completes_a_name_that_is_the_id_of_a_renamed_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.dir_cwd.display().to_string();
    let renamed = save_hub_test_session("http://127.0.0.1:1/v1", &cwd, "api old");
    assert_eq!(renamed, "api-old");
    set_in_saved_session(&cwd, &renamed, "name", "zzz".into());
    let named = save_hub_test_session("http://127.0.0.1:1/v1", &cwd, "api old");
    assert_ne!(named, renamed);

    // The folder that counts is the agent's, as for the command itself.
    let shown = std::mem::replace(&mut h.app.dir_cwd, std::env::temp_dir());
    h.type_str("/resume api old");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), format!("/resume {named} "));
    h.app.dir_cwd = shown;
    h.press(KeyCode::Enter);
    assert_eq!(h.app.state().id, Some(named));
}

/// The space inside a name that is still being typed is not the end of it.
#[tokio::test]
async fn enter_completes_a_name_typed_up_to_a_space() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.dir_cwd.display().to_string();
    let id = save_hub_test_session("http://127.0.0.1:1/v1", &cwd, "fix the bug");
    h.type_str("/resume fix the ");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), format!("/resume {id} "));
}

/// The space after a finished argument, typed or put there by Tab, leaves nothing
/// to complete, though another session goes on after it or has the same name.
#[tokio::test]
async fn enter_runs_an_argument_that_a_space_follows() {
    for (name, typed, by_tab, other) in [
        ("api", "/resume api ", false, "api old"),
        ("the bug", "/resume the bug ", false, "the bug again"),
        ("api", "/resume ap", true, "api old"),
        ("api", "/resume ap", true, "api"),
    ] {
        let _data_home = isolated_data_home();
        let mut h = Harness::new(vec![]).await;
        let cwd = h.app.dir_cwd.display().to_string();
        let id = save_hub_test_session("http://127.0.0.1:1/v1", &cwd, name);
        save_hub_test_session("http://127.0.0.1:1/v1", &cwd, other);
        h.type_str(typed);
        if by_tab {
            // The other row than the one that `/resume api` completes to.
            let rows = h.app.active_completions().expect("a popup").items;
            let row = rows.iter().position(|row| row.insertion == id).unwrap();
            for _ in 0..row {
                h.press(KeyCode::Down);
            }
            h.press(KeyCode::Tab);
            assert_eq!(h.app.editor.content(), format!("/resume {id} "));
        }
        assert!(h.app.active_completions().is_none(), "{typed:?}");
        h.press(KeyCode::Enter);
        assert_eq!(h.app.state().id, Some(id), "{typed:?}");
    }
}

#[tokio::test]
async fn enter_runs_a_declared_argument_that_another_one_begins_with() {
    let mut h = Harness::new(vec![MockReply::Text("done".to_string())]).await;
    h.app.commands.push(hrdr_app::Command {
        name: "deploy".to_string(),
        description: String::new(),
        body: "Deploy to $ARGUMENTS.".to_string(),
        source: "test".to_string(),
        source_path: None,
        args: vec!["staging-eu".to_string(), "staging".to_string()],
        model_invocable: true,
    });
    h.type_str(":deploy staging");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "left: {:?}", h.app.editor.content());
}

/// An ACP agent's `/plan` is in no list of hrdr's, and occurs in the description
/// of `/grill-me`.
#[tokio::test]
async fn enter_sends_an_acp_agents_own_command_in_one_press() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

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
                Some("session/new") => serde_json::json!({ "sessionId": "s1" }),
                Some("session/prompt") => {
                    let update = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "s1",
                            "update": {
                                "sessionUpdate": "available_commands_update",
                                "availableCommands": [
                                    { "name": "plan", "description": "" },
                                    { "name": "re", "description": "" },
                                ],
                            },
                        },
                    });
                    out = format!("{update}\n");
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
    assert!(h.app.is_acp_available_command("/plan"), "announced");
    assert!(h.app.is_acp_available_command("/re"), "announced");

    // A picked row goes before the agent's command, as before hrdr's own.
    h.type_str("/re");
    let picked = h.app.active_completions().expect("a popup").items[1]
        .insertion
        .clone();
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), format!("{picked} "));
    h.app.editor.set_content("");

    h.type_str("/plan");
    assert!(h.app.active_completions().is_some(), "offers another");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "left: {:?}", h.app.editor.content());
}

#[tokio::test]
async fn enter_runs_a_fully_typed_skill_in_one_press() {
    let mut h = Harness::new(vec![MockReply::Text("hello".to_string())]).await;
    h.app.skills.skills.push(skill("greet"));
    h.type_str(":greet");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "left: {:?}", h.app.editor.content());
}

/// The quit words open the popup by the descriptions they occur in: `/quit` offers
/// `/exit`, and `/q` offers `/usage` for its "quotas". Behind a `:` it is the names
/// and descriptions of the commands, the user's own among them.
#[tokio::test]
async fn enter_quits_on_a_fully_typed_quit_word_in_one_press() {
    for word in ["/quit", "/QUIT", "/q", ":x", ":exit", ":q"] {
        for mut h in Harness::in_both_editors().await {
            h.app.commands.push(hrdr_app::Command {
                name: "quality".to_string(),
                description: String::new(),
                body: "check it".to_string(),
                source: "test".to_string(),
                source_path: None,
                args: Vec::new(),
                model_invocable: true,
            });
            h.type_str(word);
            assert!(h.app.active_completions().is_some(), "{word} opens it");
            h.send_typed();
            assert!(h.app.should_quit, "{word}");
        }
    }
}

#[tokio::test]
async fn enter_completes_a_partial_quit_word_and_a_picked_row() {
    for mut h in Harness::in_both_editors().await {
        h.type_str("/qui");
        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), "/exit ");
        assert!(!h.app.should_quit);
    }

    for mut h in Harness::in_both_editors().await {
        h.type_str("/q");
        let picked = h.app.active_completions().expect("a popup").items[1]
            .insertion
            .clone();
        h.press(KeyCode::Down);
        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), format!("{picked} "));
        assert!(!h.app.should_quit, "the row was picked, not the word");
    }
}

/// A picked row belongs to the text it was picked for. Left alone, it is not the
/// pick of the next popup, where it would keep `/q` from quitting.
#[tokio::test]
async fn a_picked_row_is_forgotten_when_the_text_changes() {
    // Typed on, from the popup of `/`.
    for mut h in Harness::in_both_editors().await {
        h.type_str("/");
        h.press(KeyCode::Down);
        h.press(KeyCode::Down);
        assert_eq!(h.app.completion_idx, 2, "picked");
        h.app.bump_completion_generation();
        h.render();
        assert_eq!(
            h.app.completion_idx, 2,
            "new rows for the same text keep it"
        );
        h.type_str("q");
        h.send_typed();
        assert!(h.app.should_quit, "typed on");
    }

    // The commands of the project land while a row is picked.
    for mut h in Harness::in_both_editors().await {
        h.type_str(":");
        h.press(KeyCode::Down);
        h.press(KeyCode::Down);
        let mut commands = h.app.commands.clone();
        commands.retain(|c| c.name != "commit");
        h.app.on_turn_msg(TurnMsg::ExtensionsDiscovered {
            generation: h.app.extensions_generation,
            commands,
            skills: h.app.skills.clone(),
        });
        let rows = h.app.active_completions().expect("a popup").items;
        assert!(
            rows.iter().all(|row| row.insertion != ":commit"),
            "new rows"
        );
        assert_eq!(h.app.completion_idx, 2, "new commands keep it");
    }

    // Cleared, and typed again.
    for mut h in Harness::in_both_editors().await {
        h.type_str("/q");
        h.press(KeyCode::Down);
        h.ctrl('c');
        assert_eq!(h.app.editor.content(), "");
        h.type_str("/q");
        h.send_typed();
        assert!(h.app.should_quit, "cleared");
    }
}

/// An accepted row is one undo step in vim: `u` brings back what was typed.
#[tokio::test]
async fn an_accepted_row_is_undone_in_vim() {
    for accept in [KeyCode::Tab, KeyCode::Enter] {
        for typed in ["/statusba", "/theme dra", "see @nest"] {
            let mut h = Harness::new(vec![]).await;
            h.app.file_index = vec![("nested/".to_string(), "nested/".to_string())];
            h.app.file_index_cwd = Some(std::path::PathBuf::from(h.app.current_cwd()));
            h.vim_insert();
            h.type_str(typed);
            h.press(accept);
            assert_ne!(h.app.editor.content(), typed, "accepted");
            h.type_str("x");
            h.press(KeyCode::Esc);
            h.press(KeyCode::Char('u'));
            assert_eq!(h.app.editor.content(), typed, "{accept:?}, then u");
            h.press(KeyCode::Char('u'));
            assert_eq!(h.app.editor.content(), "", "{accept:?}, then uu");
        }
    }
}

/// In vim the popup belongs to Insert mode. In Normal mode Enter sends and the
/// arrows are the history's, also with a command in the box.
#[tokio::test]
async fn esc_closes_the_popup_in_vim_and_typing_opens_it_again() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.record_history("sent earlier");
    h.vim_insert();
    h.type_str("/he");
    assert!(h.render().contains("list commands"), "open in Insert mode");

    h.press(KeyCode::Esc);
    assert_eq!(h.app.editor.content(), "/he", "Esc fills nothing in");
    assert!(!h.app.cancel_armed && !h.app.quit_armed);
    assert!(
        !h.render().contains("list commands"),
        "closed in Normal mode"
    );
    h.press(KeyCode::Up);
    assert_eq!(h.app.editor.content(), "sent earlier");
    h.press(KeyCode::Down);
    assert_eq!(h.app.editor.content(), "/he");

    h.type_str("al");
    assert_eq!(h.app.editor.content(), "/hel");
    assert!(h.render().contains("list commands"), "open again");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), "/help ", "accepted, not sent");
}

/// Nothing is left to complete, so Enter is what it is in Insert mode, a newline.
/// It does not keep the command from being sent.
#[tokio::test]
async fn enter_after_a_finished_command_in_vim_insert_is_a_newline() {
    for (typed, quits) in [(":q", true), ("/quit", true), ("/verbose", false)] {
        let _data_home = isolated_data_home();
        let mut h = Harness::new(vec![]).await;
        h.vim_insert();
        h.type_str(typed);
        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), format!("{typed}\n"));
        assert!(!h.app.should_quit, "{typed}");
        h.send_typed();
        assert_eq!(h.app.should_quit, quits, "{typed}");
        if !quits {
            assert_eq!(h.app.editor.content(), "", "{typed} is sent");
        }
    }
}

/// What gets completed is the end of the text. With the cursor before it, in an
/// upper line or on the same one, Enter is a newline there and leaves it alone,
/// complete or not. The text does not change when only the cursor moves.
#[tokio::test]
async fn enter_before_the_completed_word_leaves_it_alone() {
    for (typed, keys, expected) in [
        ("fix\nthis @src/re", "ggA", "fix\nx\nthis @src/re"),
        (
            "fix\nthis @src/readme.md",
            "ggIab",
            "ab\nxfix\nthis @src/readme.md",
        ),
        ("@src/readme.md", "ggIab ", "ab \nx@src/readme.md"),
        ("@src/readme.md", "ggI", "\nx@src/readme.md"),
    ] {
        let mut h = Harness::new(vec![]).await;
        h.vim_insert();
        index_readme(&mut h);
        for c in typed.chars() {
            h.press(match c {
                '\n' => KeyCode::Enter,
                c => KeyCode::Char(c),
            });
        }
        assert!(h.app.active_completions().is_some(), "open at the end");
        h.press(KeyCode::Esc);
        h.type_str(keys);
        assert!(h.app.active_completions().is_none(), "{keys}");
        h.press(KeyCode::Enter);
        h.type_str("x");
        assert_eq!(h.app.editor.content(), expected, "{keys}");
    }
}

/// A typo is mended where it is, and the word completed from there.
#[tokio::test]
async fn a_word_is_completed_with_the_cursor_inside_it() {
    for accept in [KeyCode::Enter, KeyCode::Tab] {
        for mut h in Harness::in_both_editors().await {
            h.type_str("/statsba");
            for _ in 0..3 {
                h.press(KeyCode::Left);
            }
            h.type_str("u");
            h.press(accept);
            assert_eq!(h.app.editor.content(), "/statusbar ", "{accept:?}");
            h.type_str("wrap");
            assert_eq!(h.app.editor.content(), "/statusbar wrap", "at the end");
        }
    }
}

/// The popup is open behind the first character of what it completes, be that the
/// `@`, and closed before it. An argument goes on over the spaces in it.
#[tokio::test]
async fn the_popup_is_open_from_the_first_character_of_the_word_on() {
    let _data_home = isolated_data_home();
    // How far from the end it is open. Behind a space nothing is typed yet.
    for (typed, open) in [
        ("/statusba", 9),
        ("/theme ", 1),
        ("über @src/re", 7),
        (":deploy eu wé", 5),
    ] {
        for mut h in Harness::in_both_editors().await {
            index_readme(&mut h);
            h.app.commands.push(hrdr_app::Command {
                name: "deploy".to_string(),
                description: String::new(),
                body: "Deploy to $ARGUMENTS.".to_string(),
                source: "test".to_string(),
                source_path: None,
                args: vec!["eu wést".to_string()],
                model_invocable: true,
            });
            h.type_str(typed);
            for left in 0..=open {
                let is_open = h.app.active_completions().is_some();
                assert_eq!(is_open, left < open, "{typed}, {left} from the end");
                h.press(KeyCode::Left);
            }
        }
    }
}

fn index_readme(h: &mut Harness) {
    h.app.file_index = vec![("src/readme.md".into(), "src/readme.md".into())];
    h.app.file_index_cwd = Some(std::path::PathBuf::from(h.app.current_cwd()));
}

/// A mention completes on the last line of a longer message, whose other lines
/// stay as they are.
#[tokio::test]
async fn tab_completes_in_the_last_line_of_a_message() {
    for mut h in Harness::in_both_editors().await {
        h.app.editor.set_content("look at\n\nthis: @src/re");
        h.app.file_index = vec![("src/readme.md".into(), "src/readme.md".into())];
        h.app.file_index_cwd = Some(std::path::PathBuf::from(h.app.current_cwd()));
        h.app.bump_completion_generation();
        h.press(KeyCode::Tab);
        assert_eq!(h.app.editor.content(), "look at\n\nthis: @src/readme.md ");
        h.type_str("ok");
        assert!(h.app.editor.content().ends_with(".md ok"));
    }
}

/// The completion popup shows at most 5 rows plus a "… N more" hint, and
/// slides its window to keep the selection visible.
#[tokio::test]
async fn completion_popup_caps_at_five_rows_and_scrolls() {
    for mut h in Harness::in_both_editors().await {
        h.type_str("/");
        let screen = h.render();
        // The first five registry commands render; the sixth doesn't (cap = 5).
        // (Counting screen lines that start with '/' is a trap: the banner's cwd
        // path wraps onto its own line on runners with long temp paths.)
        let names: Vec<&str> = hrdr_app::slash_completions("/")
            .iter()
            .map(|(n, _)| *n)
            .collect();
        for n in &names[..5] {
            assert!(screen.contains(n), "{n} visible in the popup:\n{screen}");
        }
        assert!(screen.contains("more"), "overflow hint:\n{screen}");
        assert!(screen.contains("/new"), "canonical /new listed:\n{screen}");

        // Moving the selection past the window slides it: the sixth command shows
        // only after stepping the selection down to it. Match as a whitespace-
        // delimited token so a prefix command (e.g. `/mode` vs `/model`) does not
        // false-match as a substring.
        let sixth = hrdr_app::slash_completions("/")[5].0;
        let has_cmd = |s: &str, cmd: &str| s.split_whitespace().any(|tok| tok == cmd);
        assert!(
            !has_cmd(&h.render(), sixth),
            "sixth command hidden initially"
        );
        for _ in 0..6 {
            h.press(KeyCode::Down);
        }
        assert!(
            has_cmd(&h.render(), sixth),
            "window slid to keep the selection visible"
        );
    }
}

/// Up/Down browse HISTORY, even once a recalled entry is itself a slash command.
///
/// The regression (`6ff0172`): recalling `/help` opened the completion popup on
/// the recalled text, and the popup then swallowed the next Up — so history
/// browsing was stuck on that entry and everything older than it was
/// unreachable. `suppress_completions` keeps the popup dormant for the duration
/// of the browse, and typing clears it, so completions still work.
#[tokio::test]
async fn up_after_recalling_a_slash_command_keeps_walking_history() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    h.submit("the older message").await;
    // A bare slash command: recalled into the box, its own text matches.
    h.submit("/help").await;
    // `/help` is a data command now — its popup captures keys until Esc.
    h.press(KeyCode::Esc);

    // The first Up recalls the newest entry — the command.
    h.press(KeyCode::Up);
    assert_eq!(h.app.editor.content(), "/help", "Up recalls the command");
    assert!(
        h.app.active_completions().is_none(),
        "no popup over a recalled entry — it would take the next Up"
    );

    // The second Up keeps walking history rather than moving a popup selection.
    h.press(KeyCode::Up);
    assert_eq!(
        h.app.editor.content(),
        "the older message",
        "Up walked past the slash command to the earlier entry"
    );

    // Typing again lifts the suppression: the same text completes normally.
    h.app.editor.set_content("");
    h.type_str("/help");
    let comp = h
        .app
        .active_completions()
        .expect("a freshly typed `/` opens completions again");
    assert!(
        comp.items.iter().any(|item| item.insertion == "/help"),
        "the popup offers the command: {:?}",
        comp.items
    );
}

/// A completed turn frees the agent lock, so the completion popup computed while
/// the turn held it — `agent_names` reads as empty under `try_lock` — must not be
/// served stale. The turn-end handler invalidates the cache by bumping the
/// completion generation.
#[tokio::test]
async fn completing_a_turn_bumps_the_completion_generation() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    let before = h.app.completion_generation;
    h.submit("hi").await;
    assert!(
        h.app.completion_generation > before,
        "a completed turn invalidates the completion cache"
    );
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn indexed_completion_accepts_platform_path_identity() {
    let mut h = Harness::new(vec![]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::create_dir_all(cwd.join("a")).unwrap();
    std::fs::create_dir_all(cwd.join("d/e")).unwrap();
    std::fs::write(cwd.join("a/b.txt"), "nested body").unwrap();
    #[cfg(unix)]
    {
        std::fs::write(cwd.join(r"a\b.txt"), "literal body").unwrap();
        std::fs::create_dir(cwd.join(r"d\e")).unwrap();
    }
    h.type_str("@");
    let _ = h.app.active_completions();
    h.wait_for("file index", |m| matches!(m, TurnMsg::FileIndex(..)))
        .await;
    let cases = [
        ("a/b", "a/b.txt", " "),
        ("d/e", "d/e/", ""),
        #[cfg(unix)]
        (r"a\b", r"a\b.txt", " "),
        #[cfg(unix)]
        (r"d\e", "d\\e/", ""),
    ];
    for style in [false, true] {
        h.app.cfg.unix_style_paths = style;
        for prefix in ["@", "/add ", "/edit "] {
            for key in [KeyCode::Tab, KeyCode::Enter] {
                for (query, path, mention_suffix) in cases {
                    // Argument acceptance always separates the next argument;
                    // directory mentions stay open for descending into the path.
                    let suffix = if prefix == "@" { mention_suffix } else { " " };
                    h.app.editor.set_content("");
                    h.type_str(&format!("{prefix}{query}"));
                    let completions = h.app.active_completions().expect("indexed candidates");
                    assert_eq!(completions.items[0].insertion, path);
                    assert!(
                        h.app
                            .file_index
                            .contains(&(path.into(), path.to_ascii_lowercase()))
                    );
                    h.press(key);
                    assert_eq!(h.app.editor.content(), format!("{prefix}{path}{suffix}"));
                }
            }
        }
    }
}

/// `@file` completion sees files that appear *after* its index was built. A
/// recursive watcher on the cwd invalidates the cache on create/rename/remove,
/// so a file added by a `git pull`, another shell, or the agent's own write
/// tool shows up on the next `@` keystroke. (Regression: the index was a
/// one-shot snapshot per cwd — new files were invisible until the cwd changed
/// or hrdr restarted.)
#[tokio::test]
async fn at_mention_completion_picks_up_files_created_after_the_index() {
    let mut h = Harness::new(vec![]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::write(cwd.join("alpha.txt"), "x").unwrap();

    // The first `@` builds the index off-thread. The keystroke itself sees the
    // empty content (the char is inserted *after* the completion branch), so
    // the build is triggered by the next draw — do here what the frame's draw
    // does — then the popup appears once the FileIndex result lands.
    h.type_str("@");
    let _ = h.app.active_completions();
    h.wait_for("file index", |m| matches!(m, TurnMsg::FileIndex(..)))
        .await;
    let items = h
        .app
        .active_completions()
        .map(|c| c.items)
        .unwrap_or_default();
    assert!(
        items.iter().any(|item| item.insertion == "alpha.txt"),
        "indexed file offered: {items:?}"
    );

    // A new file appears in the watched tree — a `git pull` or another shell.
    std::fs::write(cwd.join("beta.rs"), "fn main() {}").unwrap();

    // The next keystroke starts the rebuild once the watcher's dirty ping has
    // been applied (it may already have been drained — the alpha.txt write
    // pinged too). Wait until the rebuilt index actually contains the file
    // rather than betting on which ping is still in the channel.
    h.type_str("b");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        while let Ok(msg) = h.rx.try_recv() {
            h.app.on_turn_msg(msg);
        }
        // A keystroke or draw would call this; do it here so the rebuild starts
        // once the dirty ping has been applied.
        let _ = h.app.active_completions();
        if h.app.file_index.iter().any(|(p, _)| p == "beta.rs") {
            break;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "rebuilt index never included beta.rs: {:?}",
                h.app.file_index
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let items = h
        .app
        .active_completions()
        .map(|c| c.items)
        .unwrap_or_default();
    assert!(
        items.iter().any(|item| item.insertion == "beta.rs"),
        "the newly created file is offered: {items:?}"
    );
}
