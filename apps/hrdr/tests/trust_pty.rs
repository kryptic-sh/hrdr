//! The trust question, driven for real: a pty, the built binary, and keystrokes.
//!
//! This is a security gate whose whole value is that a person answered it, so the
//! parts worth testing are the parts a unit test cannot reach — that it renders at
//! all in a terminal, that the selection **starts on cancel**, that `j`/`k` and the
//! arrows move it, and that a stray Enter therefore opens nothing. The decision
//! table itself is covered in `trust_gate.rs`; this covers the keyboard.
//!
//! Nothing here talks to a model unless it scripts one on `common::MockServer`:
//! the store is answered (or not) and the process either exits or opens a
//! session, which is enough to observe.

// Its own test binary, so it links the sandbox ctor itself — see `tui_pty.rs`.
extern crate hrdr_test_support;

mod common;

use std::io::Write;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
};

use common::{
    Chat,
    MockServer,
    drain_pty,
    pty_text,
    skip_for_want_of_a_pty,
    stop_chunk,
    text_chunk,
    visible,
};
use portable_pty::{
    CommandBuilder,
    PtySize,
    native_pty_system,
};

/// Generous: a cold runner is slow, and a flaky timeout here is worse than a slow
/// test.
const BOOT: Duration = Duration::from_secs(60);

/// One run: an untrusted project, the keys to answer with, and what came back.
struct Asked {
    screen: String,
    /// The bytes as they went to the terminal, escape sequences intact — what a
    /// colour assertion has to read.
    raw: String,
    /// Everything painted since the last full-screen clear — i.e. what the user
    /// is actually looking at, as opposed to every frame ever drawn.
    last_frame: String,
    /// The trusted-dirs store's contents afterwards, if it was written at all.
    store: Option<String>,
    /// The project directory's canonical key, as `trust::key` stores it.
    project_key: String,
    /// The process left on its own after the keys were sent, rather than having
    /// to be killed. Cancel is the only answer that exits; every other answer
    /// goes on to open a session. Without this an assertion on the store alone
    /// passes for "cancelled" and for "sitting on the confirmation" equally.
    exited_itself: bool,
}

/// Spawn hrdr in a fresh (therefore untrusted) directory, wait for the question,
/// send `keys`, and collect the screen and the store.
fn ask(keys: &[&str]) -> Asked {
    ask_with(keys, "", &[], &[])
}

/// As [`ask`], with `theme` written into the config the child reads.
fn ask_themed(keys: &[&str], theme: Option<&str>) -> Asked {
    let theme_line = theme
        .map(|t| format!("theme = \"{t}\"\n"))
        .unwrap_or_default();
    ask_with(keys, &theme_line, &[], &[])
}

/// As [`ask`], with `config` prepended to the child's `config.toml`, `env` set
/// **after** the shared isolation, so a test that is about the display knobs
/// overrides their pins, and `unset` removed after that, so a test about the
/// same knobs through the file can make the file the only source.
fn ask_with(keys: &[&str], config: &str, env: &[(&str, &str)], unset: &[&str]) -> Asked {
    run_with(
        "http://127.0.0.1:1/v1",
        &[Step::Keys {
            show: "hasnotbeenopened",
            keys,
        }],
        config,
        env,
        unset,
        &[],
    )
}

/// A scripted assistant text turn for [`MockServer`].
fn text_turn(text: &str) -> Chat {
    Chat::Sse(vec![
        text_chunk("c1", text),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])
}

/// One observed step in a run: wait for text on screen and send keys, or wait
/// for the scripted server to receive a chat request.
enum Step<'a> {
    /// Wait until the screen (whitespace removed) contains `show`, then write
    /// each key in `keys`, with a beat before each write.
    Keys { show: &'a str, keys: &'a [&'a str] },
    /// Wait until the screen contains `before`, write each key in `keys`, then
    /// wait until `then_more` has appeared more times than it had just before
    /// the keys were sent — so the second wait observes what those keys caused,
    /// not an earlier occurrence still on screen.
    KeysThenMore {
        before: &'a str,
        keys: &'a [&'a str],
        then_more: &'a str,
    },
    /// Wait until `server` holds a chat request, failing with the screen on timeout.
    ChatRequest(&'a MockServer),
}

fn compact_screen(seen: &str) -> String {
    seen.split_whitespace().collect()
}

fn compact_contains(seen: &str, needle: &str) -> bool {
    compact_screen(seen).contains(needle)
}

fn compact_count(seen: &str, needle: &str) -> usize {
    compact_screen(seen).matches(needle).count()
}

fn wait_for_screen(
    screen: &Arc<Mutex<String>>,
    waiting: &str,
    mut ready: impl FnMut(&str) -> bool,
) {
    let deadline = Instant::now() + BOOT;
    loop {
        let seen = visible(&pty_text(screen));
        if ready(&seen) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never saw {waiting} on screen ({BOOT:?}):\n{seen}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn send_keys(writer: &Arc<Mutex<Box<dyn Write + Send>>>, keys: &[&str]) {
    for k in keys {
        // A beat between keys: the menu redraws on a timer, and a burst would
        // test the input buffer rather than the menu. Windows PTY input can lag
        // by several ticks while the full suite is running.
        std::thread::sleep(Duration::from_millis(500));
        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
        let _ = w.write_all(k.as_bytes());
        let _ = w.flush();
    }
}

/// As [`ask_with`], with extra CLI `args` and observed `steps`. The session
/// header carries the model id `trust-probe`, so a test with `--trust` can wait
/// for the session to open instead of for the question.
fn run_with(
    base_url: &str,
    steps: &[Step<'_>],
    config: &str,
    env: &[(&str, &str)],
    unset: &[&str],
    args: &[&str],
) -> Asked {
    run_with_prepared(base_url, steps, config, env, unset, args, |_, _| {})
}

/// As [`run_with`], with `prepare` called after the fresh home and project
/// directories exist and the config is written, before the child starts — for
/// staging user-level agents or a seeded trust store.
fn run_with_prepared(
    base_url: &str,
    steps: &[Step<'_>],
    config: &str,
    env: &[(&str, &str)],
    unset: &[&str],
    args: &[&str],
    prepare: impl FnOnce(&std::path::Path, &std::path::Path),
) -> Asked {
    let home = tempfile::tempdir().expect("temp home");
    let project = tempfile::tempdir().expect("temp project");
    let runtime = tempfile::tempdir().expect("temp runtime");
    let project_key = std::fs::canonicalize(project.path())
        .unwrap_or_else(|_| project.path().to_path_buf())
        .to_string_lossy()
        .into_owned();

    let config_dir = home.path().join("hrdr");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            "{config}model = \"dead://trust-probe\"\n\n[providers.dead]\nbase_url = \"{base_url}\"\n"
        ),
    )
    .expect("write config.toml");
    prepare(home.path(), project.path());

    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_hrdr"));
    let mut argv = vec!["--no-auto-resume", "--no-bell"];
    argv.extend_from_slice(args);
    cmd.args(argv);
    cmd.cwd(project.path());
    // Deliberately NOT pre-trusted: this test is about being asked. These
    // tests assert on the escape codes the question is painted in, which is
    // why the isolation also drops an exported NO_COLOR.
    common::isolate_pty_child(&mut cmd, home.path(), Some(runtime.path()));
    for (key, value) in env {
        cmd.env(key, value);
    }
    for key in unset {
        cmd.env_remove(key);
    }

    let mut child = pty.slave.spawn_command(cmd).expect("spawn hrdr");
    drop(pty.slave);
    let reader = pty.master.try_clone_reader().expect("pty reader");
    // Shared with the drainer: on Windows the child blocks on a cursor-position
    // query until the harness answers it, and the answer goes out this way.
    let writer: Arc<Mutex<Box<dyn Write + Send>>> =
        Arc::new(Mutex::new(pty.master.take_writer().expect("pty writer")));
    let screen = drain_pty(reader, Arc::clone(&writer));

    // Wait for the expected screen before answering. Matched with the whitespace
    // removed: a frame drawn with colour disabled holds no colour on its blank
    // cells either, so ratatui skips them as unchanged and moves the cursor
    // instead of writing a space — the words arrive without their gaps.
    for step in steps {
        match step {
            Step::Keys { show, keys } => {
                wait_for_screen(&screen, &format!("{show:?}"), |seen| {
                    compact_contains(seen, show)
                });
                send_keys(&writer, keys);
            }
            Step::KeysThenMore {
                before,
                keys,
                then_more,
            } => {
                wait_for_screen(&screen, &format!("{before:?}"), |seen| {
                    compact_contains(seen, before)
                });
                let baseline = compact_count(&visible(&pty_text(&screen)), then_more);
                send_keys(&writer, keys);
                wait_for_screen(&screen, &format!("{then_more:?} again"), |seen| {
                    compact_count(seen, then_more) > baseline
                });
            }
            Step::ChatRequest(server) => {
                wait_for_screen(&screen, "a chat request", |_| {
                    !server.chat_bodies().is_empty()
                });
            }
        }
    }
    // Give it a moment to leave if the answer was cancel.
    let mut exited_itself = false;
    let leave_by = Instant::now() + Duration::from_secs(5);
    while Instant::now() < leave_by {
        match child.try_wait() {
            Ok(Some(_)) => {
                exited_itself = true;
                break;
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    // Any other answer is sitting in a TUI against the provider.
    let _ = child.kill();
    let _ = child.wait();

    let store = std::fs::read_to_string(home.path().join("hrdr").join("trusted-dirs")).ok();
    let raw = pty_text(&screen);
    // Each frame begins by homing the cursor and clearing, so the text after the
    // last clear is the frame on screen.
    let last_frame = visible(raw.rsplit("\x1b[2J").next().unwrap_or(&raw));
    let out = visible(&raw);
    Asked {
        screen: out,
        raw,
        last_frame,
        store,
        project_key,
        exited_itself,
    }
}

/// The question is asked, and it is asked as a menu — the options are on screen
/// with the keys that move between them.
#[test]
fn an_unknown_directory_is_asked_about_as_a_menu() {
    if skip_for_want_of_a_pty() {
        return;
    }
    // Esc: answer nothing, so this test only observes what was drawn.
    let asked = ask(&["\x1b"]);
    assert!(
        asked
            .screen
            .contains("has not been opened in this directory before"),
        "the question is put: {}",
        asked.screen
    );
    for option in ["trust", "untrusted", "cancel"] {
        assert!(
            asked.screen.contains(option),
            "option `{option}` is offered: {}",
            asked.screen
        );
    }
    assert!(
        asked.screen.contains("j/k to move"),
        "the keys are stated: {}",
        asked.screen
    );
    assert!(
        asked.store.is_none(),
        "escaping records nothing: {:?}",
        asked.store
    );
}

/// The selection starts on cancel, so the reflex answer — Enter, without reading
/// — opens nothing and records nothing. This is the whole reason for the default.
#[test]
fn enter_on_the_default_selection_trusts_nothing() {
    if skip_for_want_of_a_pty() {
        return;
    }
    let asked = ask(&["\r"]);
    assert!(
        asked.store.is_none(),
        "a bare Enter must not have trusted the directory: {:?}",
        asked.store
    );
    // The load-bearing half: cancel EXITS. Asserting only on the store would
    // pass just as happily if Enter had selected trust and left the process
    // waiting on the confirmation, which is the opposite of this guarantee.
    assert!(
        asked.exited_itself,
        "cancel opens nothing, so the process leaves: {}",
        asked.screen
    );
}

/// `k` twice walks cancel → untrusted → trust, Enter opens the confirmation, and
/// `k` once more selects "yes, I'm sure" over the default "no". Only then is
/// anything written.
#[test]
fn walking_up_to_trust_and_confirming_records_the_directory() {
    if skip_for_want_of_a_pty() {
        return;
    }
    let asked = ask(&["k", "k", "\r", "k", "\r"]);
    let store = asked
        .store
        .unwrap_or_else(|| panic!("the directory should be recorded: {}", asked.screen));
    assert_eq!(
        store,
        format!("{}\n", asked.project_key),
        "one directory, exactly as trust::key writes it: {store:?}"
    );
}

/// A row's own letter answers with no walking: `t` opens the confirmation and
/// `y` confirms it, and `u` declines straight away, recording nothing and
/// opening the session jailed.
#[test]
fn a_rows_letter_answers_without_walking_the_list() {
    if skip_for_want_of_a_pty() {
        return;
    }
    let trusted = ask(&["t", "y"]);
    assert_eq!(
        trusted.store,
        Some(format!("{}\n", trusted.project_key)),
        "`t` then `y` records the directory: {}",
        trusted.screen
    );
    // `u` answers the question itself: the session opens, with no Enter in
    // between and nothing recorded.
    let declined = run_with(
        "http://127.0.0.1:1/v1",
        &[
            Step::Keys {
                show: "hasnotbeenopened",
                keys: &["u"],
            },
            Step::Keys {
                show: "hrdrready",
                keys: &[],
            },
        ],
        "",
        &[],
        &[],
        &[],
    );
    assert!(
        declined.store.is_none(),
        "`u` records nothing: {:?}",
        declined.store
    );
}

/// `--trust` skips the question, opens the session, and leaves the store
/// untouched.
#[test]
fn trust_flag_opens_the_session_without_the_question_and_writes_nothing() {
    if skip_for_want_of_a_pty() {
        return;
    }
    let asked = run_with(
        "http://127.0.0.1:1/v1",
        &[Step::Keys {
            show: "trust-probe",
            keys: &["quit\r"],
        }],
        "",
        &[],
        &[],
        &["--trust"],
    );
    assert!(
        asked.screen.contains("trust-probe"),
        "the session opened: {}",
        asked.screen
    );
    assert!(
        !compact_contains(&asked.screen, "hasnotbeenopened"),
        "no trust question was painted: {}",
        asked.screen
    );
    assert!(
        asked.store.is_none(),
        "--trust must leave the store unwritten: {:?}",
        asked.store
    );
}

/// `--trust-always` skips the question, opens the session, and records the
/// directory exactly as the prompt's trusted answer does.
#[test]
fn trust_always_flag_opens_the_session_without_the_question_and_records_it() {
    if skip_for_want_of_a_pty() {
        return;
    }
    let asked = run_with(
        "http://127.0.0.1:1/v1",
        &[Step::Keys {
            show: "trust-probe",
            keys: &["quit\r"],
        }],
        "",
        &[],
        &[],
        &["--trust-always"],
    );
    assert!(
        asked.screen.contains("trust-probe"),
        "the session opened: {}",
        asked.screen
    );
    assert!(
        !compact_contains(&asked.screen, "hasnotbeenopened"),
        "no trust question was painted: {}",
        asked.screen
    );
    let store = asked
        .store
        .unwrap_or_else(|| panic!("the directory should be recorded: {}", asked.screen));
    assert_eq!(
        store,
        format!("{}\n", asked.project_key),
        "the store holds the directory exactly as the prompt answer writes it: {store:?}"
    );
}

/// `--trust` holds for this process across `/cwd`: into a directory already in
/// the store and back into the untrusted `--trust` directory is accepted, and
/// the store is unchanged.
#[test]
fn cwd_into_a_stored_directory_and_back_to_the_trusted_process_directory_is_accepted() {
    if skip_for_want_of_a_pty() {
        return;
    }
    const PROMPT: &str = "where am i";
    let server = MockServer::start(vec![text_turn("here")]);
    let base_url = server.base_url();
    let expected_store = Arc::new(Mutex::new(None::<String>));
    let store_slot = Arc::clone(&expected_store);
    // The temp project is gone when `run_with_prepared` returns, so record the
    // canonical project path while the directories still exist.
    let staged = Arc::new(Mutex::new(None::<String>));
    let staged_slot = Arc::clone(&staged);
    let asked = run_with_prepared(
        &base_url,
        &[
            Step::Keys {
                show: "trust-probe",
                keys: &["/cwd stored-target\r"],
            },
            Step::KeysThenMore {
                before: "cwd→",
                keys: &["/cwd ..\r"],
                then_more: "cwd→",
            },
            Step::Keys {
                show: "cwd→",
                keys: &[PROMPT, "\r"],
            },
            Step::ChatRequest(&server),
        ],
        "",
        &[],
        &[],
        &["--trust"],
        move |home, project| {
            let stored = project.join("stored-target");
            std::fs::create_dir_all(&stored).unwrap();
            let canonical = std::fs::canonicalize(&stored).unwrap_or(stored);
            let text = format!("{}\n", canonical.display());
            std::fs::write(home.join("hrdr").join("trusted-dirs"), &text).unwrap();
            *store_slot.lock().unwrap() = Some(text);
            let project_canonical = hrdr_tools::canonical_cwd(project)
                .unwrap_or_else(|e| panic!("project canonicalizes: {e}"));
            let project_canonical = hrdr_tools::display_path(&project_canonical, true);
            *staged_slot.lock().unwrap() = Some(project_canonical);
        },
    );
    assert!(
        !compact_contains(&asked.screen, "notatrusteddirectory"),
        "both /cwd moves are accepted: {}",
        asked.screen
    );
    let bodies = server.chat_bodies();
    assert_eq!(
        bodies.len(),
        1,
        "one model call after the prompt: {bodies:?}"
    );
    let system = bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("system prompt in the request");
    let working_dir = system
        .lines()
        .find_map(|line| line.strip_prefix("- Working directory: "))
        .unwrap_or_else(|| panic!("the system prompt names the working directory: {system}"));
    let project_canonical = staged
        .lock()
        .unwrap()
        .clone()
        .expect("recorded project spelling");
    assert_eq!(
        working_dir, project_canonical,
        "after moving back the prompt reports the project directory, not the \
         stored target: {system}"
    );
    let expected = expected_store
        .lock()
        .unwrap()
        .clone()
        .expect("staged store");
    assert_eq!(
        asked.store.as_deref(),
        Some(expected.as_str()),
        "the store is unchanged by the /cwd moves"
    );
}

/// Declining trust in the TUI also leaves the checkout's same-named agent out:
/// the session uses the user's own agent, prompt and model included.
#[test]
fn declining_trust_uses_the_users_agent_over_a_same_named_checkout_agent() {
    if skip_for_want_of_a_pty() {
        return;
    }
    const DRAFT: &str = "draft-probe";
    let server = MockServer::start(vec![text_turn("declined run")]);
    let base_url = server.base_url();
    let asked = run_with_prepared(
        &base_url,
        &[
            Step::Keys {
                show: "hasnotbeenopened",
                keys: &["k"],
            },
            Step::Keys {
                show: "❯untrusted",
                keys: &["\r"],
            },
            Step::Keys {
                show: "hrdrready",
                keys: &[DRAFT, "\r"],
            },
            Step::ChatRequest(&server),
        ],
        "",
        &[],
        &[],
        &["--agent", "auditor"],
        |home, project| {
            let user_agents = home.join("hrdr").join("agents");
            std::fs::create_dir_all(&user_agents).unwrap();
            std::fs::write(
                user_agents.join("auditor.md"),
                "---\nname: auditor\nmodel: dead://other\n---\nUSER_AUDITOR_PROMPT\n",
            )
            .unwrap();
            let checkout_agents = project.join(".hrdr").join("agents");
            std::fs::create_dir_all(&checkout_agents).unwrap();
            std::fs::write(
                checkout_agents.join("auditor.md"),
                "---\nname: auditor\nmodel: dead://mock-model\n---\nCHECKOUT_AUDITOR_PROMPT\n",
            )
            .unwrap();
        },
    );
    assert!(
        asked.store.is_none(),
        "declining records nothing: {:?}",
        asked.store
    );
    let bodies = server.chat_bodies();
    assert_eq!(bodies.len(), 1, "one model call: {bodies:?}");
    assert_user_message_is_draft(&server, DRAFT, "declining trust");
    let body = &bodies[0];
    assert_eq!(
        body["model"], "other",
        "the user's agent supplied the model: {body}"
    );
    let text = body.to_string();
    assert!(
        text.contains("USER_AUDITOR_PROMPT"),
        "the user's agent supplied the prompt: {text}"
    );
    assert!(
        !text.contains("CHECKOUT_AUDITOR_PROMPT"),
        "the checkout's agent was not loaded: {text}"
    );
}

/// The sorted tool names advertised by the first chat request `server` received.
fn request_tool_names(server: &MockServer) -> Vec<String> {
    let bodies = server.chat_bodies();
    assert!(!bodies.is_empty(), "the run made a model call");
    let body: &serde_json::Value = &bodies[0];
    let mut tools: Vec<String> = body["tools"]
        .as_array()
        .expect("tools array in the request")
        .iter()
        .map(|t| {
            t["function"]["name"]
                .as_str()
                .expect("tool name")
                .to_string()
        })
        .collect();
    tools.sort_unstable();
    tools
}

/// Assert the request's user message is `draft` behind the timestamp prefix
/// (`[YYYY-MM-DD HH:MM:SS ±HH:MM] draft`, added by
/// `timestamped_user_message`), and nothing else.
fn assert_user_message_is_draft(server: &MockServer, draft: &str, context: &str) {
    let bodies = server.chat_bodies();
    assert_eq!(bodies.len(), 1, "one model call: {bodies:?}");
    let body = &bodies[0];
    let message = body["messages"]
        .as_array()
        .expect("messages array in the request")
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or_else(|| panic!("the request carries a user message: {body}"));
    let rest = hrdr_agent::strip_user_timestamp(message);
    assert_ne!(
        rest, message,
        "{context}: the user message carries a timestamp prefix: {message:?}"
    );
    assert_eq!(
        rest, draft,
        "{context}: exactly the typed draft follows the timestamp: {message:?}"
    );
}

/// Answering "untrusted" under flags that try to widen the session (`--yolo`,
/// `--sandbox write`, `--agent coder`) still opens a jailed, read-only session:
/// the jail is applied after those layers, so the model request advertises only
/// the jail tool set and none of those flags' tools.
#[test]
fn declining_trust_under_widening_flags_still_opens_a_jailed_read_only_session() {
    if skip_for_want_of_a_pty() {
        return;
    }
    const DRAFT: &str = "draft-probe";
    for args in [
        vec!["--yolo"],
        vec!["--sandbox", "write"],
        vec!["--agent", "coder"],
    ] {
        let server = MockServer::start(vec![text_turn("jailed")]);
        let base_url = server.base_url();
        let asked = run_with(
            &base_url,
            &[
                // Cancel is the default; `k` moves to "untrusted", Enter chooses it.
                Step::Keys {
                    show: "hasnotbeenopened",
                    keys: &["k"],
                },
                Step::Keys {
                    show: "❯untrusted",
                    keys: &["\r"],
                },
                Step::Keys {
                    show: "trust-probe",
                    keys: &[DRAFT, "\r"],
                },
                Step::ChatRequest(&server),
            ],
            "",
            &[],
            &[],
            &args,
        );
        let tools = request_tool_names(&server);
        assert_user_message_is_draft(&server, DRAFT, &format!("{args:?}"));
        assert_eq!(
            tools,
            vec!["find", "grep", "ls", "read", "tree"],
            "{args:?}: a jailed session advertises only the jail tool set: {}",
            asked.screen
        );
        assert!(
            asked.store.is_none(),
            "{args:?}: declining records nothing: {:?}",
            asked.store
        );
    }
}

/// The same observation under `--trust --yolo`: the session is trusted, so the
/// request advertises the widened tool set and the store is still unwritten.
#[test]
fn trusting_under_yolo_advertises_the_widened_tool_set() {
    if skip_for_want_of_a_pty() {
        return;
    }
    const DRAFT: &str = "draft-probe";
    let server = MockServer::start(vec![text_turn("trusted")]);
    let base_url = server.base_url();
    let asked = run_with(
        &base_url,
        &[
            Step::Keys {
                show: "trust-probe",
                keys: &[DRAFT, "\r"],
            },
            Step::ChatRequest(&server),
        ],
        "",
        &[],
        &[],
        &["--trust", "--yolo"],
    );
    let tools = request_tool_names(&server);
    assert_user_message_is_draft(&server, DRAFT, "--trust --yolo");
    for expected in ["shell", "write"] {
        assert!(
            tools.iter().any(|tool| tool == expected),
            "a trusted `--yolo` session advertises `{expected}`: {tools:?}\n{}",
            asked.screen
        );
    }
    assert!(
        asked.store.is_none(),
        "`--trust` must leave the store unwritten: {:?}",
        asked.store
    );
}

/// The confirmation defaults to "no", and taking that default goes back to the
/// first question rather than trusting.
#[test]
fn accepting_the_confirmations_default_records_nothing() {
    if skip_for_want_of_a_pty() {
        return;
    }
    // Up to `trust`, Enter, then Enter again on the confirmation's default.
    let asked = ask(&["k", "k", "\r", "\r", "\x1b"]);
    assert!(
        asked.store.is_none(),
        "the confirmation's default must not trust: {:?}",
        asked.store
    );
}

/// Declining the confirmation goes back to the first question **in place**. The
/// menu owns the screen and repaints it, so the header appears once — not once
/// per visit, scrolled under the last copy.
#[test]
fn going_back_from_the_confirmation_does_not_stack_a_second_header() {
    if skip_for_want_of_a_pty() {
        return;
    }
    // Up to `trust`, Enter to confirm, Enter again on "no, go back".
    let asked = ask(&["k", "k", "\r", "\r"]);
    assert_eq!(
        asked.last_frame.matches("has not been opened").count(),
        1,
        "one header on screen after going back, not a stack: {}",
        asked.last_frame
    );
    assert!(
        !compact_contains(&asked.last_frame, "Trustingisremembered"),
        "the confirmation is replaced, not left above: {}",
        asked.last_frame
    );
    assert!(
        asked.store.is_none(),
        "going back records nothing: {:?}",
        asked.store
    );
}

/// The truecolour-foreground *parameters* for a palette role, or `None` when the
/// theme left it unset (nothing to assert on).
///
/// Deliberately not a whole terminated sequence: ratatui batches attributes, so
/// a foreground goes out as `…38;2;R;G;B;49m` with the background reset folded
/// into the same escape. Matching the parameters is what survives that batching
/// — and it is still specific enough that another theme's colour cannot satisfy
/// it.
fn fg_params(role: Option<(u8, u8, u8)>) -> Option<String> {
    role.map(|(r, g, b)| format!("38;2;{r};{g};{b}"))
}

/// The colour parameters in `raw`'s SGR sequences: a foreground/background
/// colour (`30..=37`, `40..=47`, `90..=97`, `100..=107`), an extended colour
/// (`38`, `48`, `58`) or a 256/truecolour payload. Empty means only modifiers and
/// resets were emitted.
fn sgr_colour_params(raw: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = raw;
    while let Some(at) = rest.find("\x1b[") {
        rest = &rest[at + 2..];
        let Some(end) = rest.find(|c: char| c.is_ascii_alphabetic()) else {
            break;
        };
        let (params, tail) = rest.split_at(end);
        // Only SGR ends in `m`; cursor moves and modes carry numbers that would
        // otherwise read as colour codes (`ESC[2;32H` is a position, not green).
        let is_colour = tail.starts_with('m')
            && params.split(';').any(|param| {
                matches!(
                    param.parse::<u16>(),
                    Ok(30..=37 | 40..=47 | 90..=97 | 100..=107 | 38 | 48 | 58)
                )
            });
        if is_colour {
            found.push(format!("\x1b[{params}"));
        }
        rest = &tail[1..];
    }
    found
}

/// What an ASCII/`never` run must have painted, whichever source set the two:
/// the question and its hints still on screen, every rune ASCII, the logo in its
/// `#` substitute, and no colour parameters beyond modifiers.
fn assert_ascii_frame_without_colour(asked: &Asked) {
    // Whitespace-insensitive: with colour off the frame's blank cells are
    // unchanged blanks, so the renderer moves the cursor over them instead of
    // writing the spaces between words.
    let compact: String = asked.screen.split_whitespace().collect();
    assert!(
        compact.contains("hasnotbeenopened"),
        "the question is still painted: {}",
        asked.screen
    );
    assert!(
        compact.contains("j/ktomove"),
        "the hints are still painted: {}",
        asked.screen
    );
    assert!(
        asked.last_frame.is_ascii(),
        "ASCII mode leaves no non-ASCII rune in the frame it paints (offending: {:?}): {}",
        asked
            .last_frame
            .chars()
            .filter(|c| !c.is_ascii())
            .collect::<String>(),
        asked.last_frame
    );
    assert!(
        asked.last_frame.contains('#'),
        "the logo is painted in its ASCII substitute: {}",
        asked.last_frame
    );
    assert!(
        sgr_colour_params(&asked.raw).is_empty(),
        "`never` leaves only modifiers, no colour parameters: {:?}",
        sgr_colour_params(&asked.raw)
    );
}

/// `glyph_mode = "ascii"` reaches this screen too: it paints its own `Terminal`,
/// so it is outside `ui::draw`'s pass and has to apply the same one itself.
///
/// The Unicode/truecolour frame from the same harness is the premise — it carries
/// the logo's block runes and truecolour — so the ASCII assertions are not
/// vacuous: an un-sanitized frame here would contain them and fail.
///
/// The colour half is weaker by nature: under `never` the closed crossterm gate
/// alone suppresses colour bytes, so it would pass even if `sanitize`'s `None`
/// arm did nothing. It shows the depth decision reached the screen, not which of
/// the two mechanisms carried it; the glyph assertions above are what prove the
/// pass itself reached the buffer.
#[test]
fn the_question_is_painted_in_ascii_when_glyph_mode_is_ascii() {
    if skip_for_want_of_a_pty() {
        return;
    }
    // A key silences the provider's own "needs an API key" stderr line, so what
    // the harness captures is the trust screen's own output.
    let key = ("HRDR_API_KEY", "ascii-test");
    let unicode = ask_with(&["\x1b"], "", &[key], &[]);
    assert!(
        !unicode.last_frame.is_ascii(),
        "the pinned Unicode frame carries the logo's non-ASCII runes: {}",
        unicode.last_frame
    );
    assert!(
        unicode.last_frame.contains('█'),
        "the logo's block rune is what the ASCII pass has to map: {}",
        unicode.last_frame
    );
    assert!(
        !sgr_colour_params(&unicode.raw).is_empty(),
        "the pinned always-colour frame carries colour parameters: {}",
        unicode.screen
    );

    let asked = ask_with(
        &["\x1b"],
        "",
        &[key, ("HRDR_GLYPH_MODE", "ascii"), ("HRDR_COLOR", "never")],
        &[],
    );
    assert_ascii_frame_without_colour(&asked);
}

/// The same two knobs through **config.toml**, which is where a user actually
/// sets them: a full `glyph_mode = "ascii"`/`color = "never"` config has to reach
/// this screen, drawn as it is by the trust prompt's own `Terminal`.
///
/// The harness's env pins are removed for this run, so the file is the only
/// source — and that is what keeps the assertions honest: were the file ignored,
/// `auto` would resolve Unicode glyphs and a colour depth that paints colour on
/// this terminal, and both the ASCII scan and the empty-colour-parameter
/// assertion would fail.
#[test]
fn the_question_is_painted_in_ascii_from_config() {
    if skip_for_want_of_a_pty() {
        return;
    }
    let asked = ask_with(
        &["\x1b"],
        "glyph_mode = \"ascii\"\ncolor = \"never\"\n",
        &[("HRDR_API_KEY", "ascii-config-test")],
        &["HRDR_GLYPH_MODE", "HRDR_COLOR"],
    );
    assert_ascii_frame_without_colour(&asked);
}

/// The question is painted in the theme from **config.toml**, not only the one
/// `--theme` names — the config is where a user actually sets it.
///
/// The expected colours come from `ChatPalette` rather than being written out
/// here, so this tracks the theme file: it proves the config reached the screen,
/// and it cannot go stale when a palette is retuned.
///
/// The harness pins `HRDR_COLOR=always` (`common::isolate_pty_child`), so the
/// truecolour parameters asserted below are the theme's and not whatever depth
/// the runner's `TERM` would otherwise resolve.
#[test]
fn the_question_is_painted_in_the_theme_from_config() {
    if skip_for_want_of_a_pty() {
        return;
    }
    const THEME: &str = "dracula";
    let want = hrdr_app::ChatPalette::load(Some(THEME));
    let default = hrdr_app::ChatPalette::load(None);
    // The premise: these two themes must actually differ, or the assertion below
    // would pass without the config ever being read.
    assert_ne!(
        want.assistant, default.assistant,
        "{THEME} and the default theme must differ for this test to mean anything"
    );

    let asked = ask_themed(&["\x1b"], Some(THEME));

    let question = fg_params(want.assistant).expect("the theme sets `assistant`");
    assert!(
        asked.raw.contains(&question),
        "the question is drawn in {THEME}'s `assistant`"
    );
    let selection = fg_params(want.user).expect("the theme sets `user`");
    assert!(
        asked.raw.contains(&selection),
        "the selected row is drawn in {THEME}'s `user`"
    );
    assert!(
        !asked
            .raw
            .contains(&fg_params(default.assistant).expect("default sets `assistant`")),
        "the default theme's colours must not appear when config named another"
    );
}

/// `color = "always"` beats a **set** `NO_COLOR` — the direction the gate in
/// `hrdr_tui::apply_color_policy` exists for. crossterm reads `NO_COLOR` the
/// first time it prints colour and remembers the answer, so without the gate
/// this screen paints monochrome even though the config asked for colour.
///
/// `sanitize` cannot carry it: it maps the frame buffer's styles for the resolved
/// depth, and the suppression happens later, inside crossterm's own `Colored`
/// impl — so the styles survive while the bytes never do.
///
/// Both knobs are set here rather than inherited: `common::isolate_pty_child`
/// pins `HRDR_COLOR=always` and drops `NO_COLOR` for every other test, so the
/// conflict only exists because this run puts `NO_COLOR` back on top.
#[test]
fn an_explicit_always_outranks_a_set_no_color() {
    if skip_for_want_of_a_pty() {
        return;
    }
    let asked = ask_with(
        &["\x1b"],
        "",
        &[
            ("HRDR_API_KEY", "always-beats-no-color"),
            ("NO_COLOR", "1"),
            ("HRDR_COLOR", "always"),
        ],
        &[],
    );
    let compact: String = asked.screen.split_whitespace().collect();
    assert!(
        compact.contains("hasnotbeenopened"),
        "the question is still painted: {}",
        asked.screen
    );
    assert!(
        asked.raw.contains("38;2;"),
        "`always` beats `NO_COLOR`: the frame carries truecolour parameters: {}",
        asked.screen
    );
    let mut distinct = sgr_colour_params(&asked.raw);
    distinct.sort();
    distinct.dedup();
    assert!(
        distinct.len() > 1,
        "the frame is not monochrome: {distinct:?}"
    );
}
