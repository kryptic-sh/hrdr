//! The completion popup: commands, arguments, paths and `@` mentions.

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
    let mut h = Harness::new(vec![]).await;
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

/// Enter on the popup ACCEPTS the highlighted suggestion into the input — it
/// does not submit. Accepting a completion and sending are two distinct presses:
/// the first Enter fills the box (and suppresses the popup), the second sends it.
#[tokio::test]
async fn enter_accepts_a_partial_completion_then_a_second_enter_submits() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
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
    h.press(KeyCode::Enter);
    assert!(
        h.app.editor.content().is_empty(),
        "the second Enter sent the message"
    );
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
        h.type_str(name);
        h.press(KeyCode::Enter);
        // `/exit` leaves the box as it is.
        let left = h.app.editor.content();
        assert!(left.is_empty() || h.app.should_quit, "{name}: {left:?}");
    }
}

/// What is searched for is any text, so Enter searches for it.
#[tokio::test]
async fn enter_does_not_replace_a_search_text_by_clear() {
    for typed in ["/search the", "/search ar", "/find ar", "/search "] {
        let mut h = Harness::new(vec![]).await;
        h.type_str(typed);
        h.press(KeyCode::Enter);
        assert_eq!(h.app.editor.content(), "", "{typed:?} is sent as typed");
    }
}

/// The quit words open the popup by the descriptions they occur in: `/quit` offers
/// `/exit`, and `/q` offers `/usage` for its "quotas". Behind a `:` it is the names
/// and descriptions of the commands, the user's own among them.
#[tokio::test]
async fn enter_quits_on_a_fully_typed_quit_word_in_one_press() {
    for word in ["/quit", "/QUIT", "/q", ":x", ":exit", ":q"] {
        let mut h = Harness::new(vec![]).await;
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
        h.press(KeyCode::Enter);
        assert!(h.app.should_quit, "{word}");
    }
}

#[tokio::test]
async fn enter_completes_a_partial_quit_word_and_a_picked_row() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("/qui");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), "/exit ");
    assert!(!h.app.should_quit);

    let mut h = Harness::new(vec![]).await;
    h.type_str("/q");
    let picked = h.app.active_completions().expect("a popup").items[1]
        .insertion
        .clone();
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), format!("{picked} "));
    assert!(!h.app.should_quit, "the row was picked, not the word");
}

/// A picked row belongs to the text it was picked for. Left alone, it is not the
/// pick of the next popup, where it would keep `/q` from quitting.
#[tokio::test]
async fn a_picked_row_is_forgotten_when_the_text_changes() {
    // Typed on, from the popup of `/`.
    let mut h = Harness::new(vec![]).await;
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
    h.press(KeyCode::Enter);
    assert!(h.app.should_quit, "typed on");

    // The commands of the project land while a row is picked.
    let mut h = Harness::new(vec![]).await;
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

    // Cleared, and typed again.
    let mut h = Harness::new(vec![]).await;
    h.type_str("/q");
    h.press(KeyCode::Down);
    h.ctrl('c');
    assert_eq!(h.app.editor.content(), "");
    h.type_str("/q");
    h.press(KeyCode::Enter);
    assert!(h.app.should_quit, "cleared");
}

/// The completion popup shows at most 5 rows plus a "… N more" hint, and
/// slides its window to keep the selection visible.
#[tokio::test]
async fn completion_popup_caps_at_five_rows_and_scrolls() {
    let mut h = Harness::new(vec![]).await;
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
