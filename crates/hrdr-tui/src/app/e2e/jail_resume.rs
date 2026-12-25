//! End-to-end TUI tests for resuming a conversation that was held in jail: the
//! interactive confirmation, the non-interactive hub path and the open-lock.

use super::*;

/// A harness whose folder is trusted and whose current session is not jailed.
async fn trusted_harness() -> Harness {
    Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.project_trusted = true;
    })
    .await
}

/// Save a `jailed: true` conversation under this harness's working directory
/// and return its id and file path.
fn save_jailed_session(h: &Harness, marker: &str) -> (String, std::path::PathBuf) {
    let saved = hrdr_app::SessionState {
        name: format!("jailed-{marker}"),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        jailed: true,
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user(marker),
        ],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let id = outcome.id.clone();
    drop(outcome);
    let path = hrdr_app::session_file_path(&h.app.current_cwd(), &id);
    (id, path)
}

/// Interactive auto-resume of a jailed session in a trusted folder: Enter keeps
/// it jailed, installs the jail policy and tool set, and lets the deferred
/// startup work run once the prompt is answered.
#[tokio::test]
async fn interactive_auto_resume_enter_stays_jailed_and_runs_deferred_startup_work() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "enter-jailed");
    let (session, lock) = hrdr_app::Session::open_path(&path, true).unwrap();
    h.app.adopt_auto_resume(id.clone(), session, lock, None);
    assert!(
        h.app.pending_jailed_resume.is_some(),
        "a jailed session in a trusted folder arms the prompt"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("was held in jail")),
        "the prompt is shown"
    );
    h.app.deferred_startup_checks = true;
    h.press(KeyCode::Enter);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Enter answers the prompt"
    );
    assert!(h.app.session_jailed(), "Enter stays jailed");
    assert_eq!(
        h.app.agent.sandbox_policy().mode,
        hrdr_tools::SandboxMode::Jail,
        "the main agent runs under the jail policy"
    );
    let agent = h.app.agent.lock().await;
    let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["find", "grep", "ls", "read", "tree"]);
    drop(agent);
    assert_eq!(
        h.app.state().id.as_deref(),
        Some(id.as_str()),
        "the jailed session was adopted"
    );
    assert!(
        !h.app.deferred_startup_checks,
        "the deferred startup work ran after the prompt was answered"
    );
}

/// The resume replaces the agent and its registry: a watch left in the old one
/// would run on, unreachable, under the sandbox the jail was to replace.
#[tokio::test]
async fn a_resume_into_jail_stops_the_repeating_watches_of_the_session_left() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
    let left = std::sync::Arc::clone(&h.app.background_tasks);
    left.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id: 41,
        kind: hrdr_tools::BackgroundKind::Command,
        command_type: hrdr_tools::ShellCommandType::Watch,
        label: "watch: listen".to_string(),
        repeating_command: Some("listen".to_string()),
        cancel_notify: Some(std::sync::Arc::clone(&cancel)),
        ..Default::default()
    });
    let stopped = cancel.notified();
    tokio::pin!(stopped);
    stopped.as_mut().enable();

    let (id, path) = save_jailed_session(&h, "stops-watches");
    h.app.resume_locked_path(id, &path);
    h.press(KeyCode::Enter);
    assert!(h.app.session_jailed(), "Enter stays jailed");
    assert!(
        !std::sync::Arc::ptr_eq(&left, &h.app.background_tasks),
        "the registry was replaced"
    );
    assert!(left.lock().unwrap().is_empty());
    tokio::time::timeout(std::time::Duration::from_secs(5), stopped)
        .await
        .expect("the watch is told to stop");
}

/// `y` — plain or Shift+Y, as crossterm reports a shifted letter — resumes the
/// jailed conversation outside jail.
#[tokio::test]
async fn interactive_jailed_resume_y_and_shift_y_allow_outside_jail() {
    for (label, key) in [
        ("y", KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        (
            "Shift+Y",
            KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT),
        ),
    ] {
        let mut h = trusted_harness().await;
        h.app.sync_panes();
        let (id, path) = save_jailed_session(&h, label);
        h.app.resume_locked_path(id.clone(), &path);
        assert!(
            h.app.pending_jailed_resume.is_some(),
            "{label}: the prompt is armed"
        );
        h.app.on_key(key);
        h.app.sync_panes();
        assert!(
            h.app.pending_jailed_resume.is_none(),
            "{label}: the key answers the prompt"
        );
        assert!(
            !h.app.session_jailed(),
            "{label}: the outside-jail resume stays unjailed"
        );
        assert_eq!(
            h.app.state().id.as_deref(),
            Some(id.as_str()),
            "{label}: the jailed session was adopted"
        );
        let agent = h.app.agent.lock().await;
        let names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
        assert!(
            names.iter().any(|n| n == "shell"),
            "{label}: the outside-jail tool set is in place: {names:?}"
        );
    }
}

/// Esc cancels the active resume, keeps the current session, and releases the
/// saved session's open-lock so it can be opened again.
#[tokio::test]
async fn interactive_jailed_resume_esc_cancels_and_releases_the_lock() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "esc-cancel");
    h.app.resume_locked_path(id, &path);
    assert!(h.app.pending_jailed_resume.is_some());
    h.press(KeyCode::Esc);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Esc answers the prompt"
    );
    assert!(
        !h.app.session_jailed(),
        "cancelling does not jail the session"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("resume cancelled")),
        "the cancellation is reported"
    );
    let reopened = hrdr_app::Session::open_path(&path, true);
    assert!(
        reopened.is_ok(),
        "the cancelled resume released its open-lock"
    );
}

/// The non-interactive hub resume path leaves a jailed conversation jailed
/// unless an explicit typed flag asked otherwise.
#[tokio::test]
async fn hub_resume_of_a_jailed_session_stays_jailed_by_default() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "hub-default");
    h.app
        .resume_locked_path_origin(id.clone(), &path, true)
        .expect("hub resume succeeds");
    h.app.sync_panes();
    assert!(h.app.session_jailed(), "hub resume stays jailed by default");
    assert_eq!(
        h.app.agent.sandbox_policy().mode,
        hrdr_tools::SandboxMode::Jail,
        "the hub-resumed main agent runs under the jail policy"
    );
    assert_eq!(h.app.state().id.as_deref(), Some(id.as_str()));
    let agent = h.app.agent.lock().await;
    let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["find", "grep", "ls", "read", "tree"]);
}

/// An explicit typed outside-jail flag lets the non-interactive hub resume path
/// adopt the jailed conversation outside jail.
#[tokio::test]
async fn hub_resume_of_a_jailed_session_proceeds_outside_jail_when_explicitly_requested() {
    let mut h = trusted_harness().await;
    h.app.set_launch_overrides(hrdr_app::LaunchOverrides {
        trust_flag: true,
        ..Default::default()
    });
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "hub-explicit");
    h.app
        .resume_locked_path_origin(id.clone(), &path, true)
        .expect("hub resume succeeds");
    h.app.sync_panes();
    assert!(
        !h.app.session_jailed(),
        "the explicit flag allows outside jail"
    );
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "no interactive prompt is armed on the hub path"
    );
    assert_eq!(h.app.state().id.as_deref(), Some(id.as_str()));
    let agent = h.app.agent.lock().await;
    let names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    assert!(
        names.iter().any(|n| n == "shell"),
        "the outside-jail tool set is in place: {names:?}"
    );
}

/// Staying jailed on a fork that cannot be opened reports the fork failure and
/// leaves the active session's agent, config and `jailed` state untouched.
#[tokio::test]
async fn stay_jailed_fork_failure_leaves_the_active_session_untouched() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (source_id, path) = save_jailed_session(&h, "fork-fail");
    std::fs::remove_file(&path).unwrap();
    let policy_before = h.app.agent.sandbox_policy();
    assert_ne!(
        policy_before.mode,
        hrdr_tools::SandboxMode::Jail,
        "the harness starts unjailed"
    );
    h.app.pending_jailed_resume = Some(crate::app::PendingJailedResume::Fork { source_id, path });
    h.press(KeyCode::Enter);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Enter answers the prompt"
    );
    assert!(
        !h.app.session_jailed(),
        "a failed fork does not jail the session"
    );
    assert!(
        !h.app.state().jailed,
        "a failed fork leaves state.jailed untouched"
    );
    assert!(
        Arc::ptr_eq(&policy_before, &h.app.agent.sandbox_policy()),
        "a failed fork leaves the active agent in place"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("couldn't fork session")),
        "the fork failure is reported"
    );
}

/// Staying jailed on a busy jailed source whose fork minted cleanly but cannot
/// build a jailed agent reports the refusal, leaves the active session's agent,
/// config and `jailed` state untouched, and removes the orphan fork's files.
#[tokio::test]
async fn stay_jailed_fork_agent_init_failure_cleans_up_orphan_fork() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (source_id, path) = save_jailed_session(&h, "fork-init-fail");
    let dir = path.parent().expect("session dir").to_path_buf();
    let session_files = || {
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.ends_with(".json")
                    || n.ends_with(".jsonl")
                    || n.ends_with(".jsonl.zst")
                    || n.ends_with(".open.lock")
            })
            .collect();
        names.sort_unstable();
        names
    };
    let policy_before = h.app.agent.sandbox_policy();
    assert_ne!(
        policy_before.mode,
        hrdr_tools::SandboxMode::Jail,
        "the harness starts unjailed"
    );
    let before = session_files();
    assert!(
        before.contains(&format!("{source_id}.json")),
        "the source session's snapshot is on disk: {before:?}"
    );
    h.app.cfg.max_cost = Some(f64::NAN);
    h.app.pending_jailed_resume = Some(crate::app::PendingJailedResume::Fork { source_id, path });
    h.press(KeyCode::Enter);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Enter answers the prompt"
    );
    assert!(
        !h.app.session_jailed(),
        "a failed jailed agent does not jail the session"
    );
    assert!(
        !h.app.state().jailed,
        "a failed jailed agent leaves state.jailed untouched"
    );
    assert!(
        Arc::ptr_eq(&policy_before, &h.app.agent.sandbox_policy()),
        "a failed jailed agent leaves the active agent policy in place"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("resume refused")),
        "the refusal is reported"
    );
    assert_eq!(
        session_files(),
        before,
        "the orphan fork left files behind in the session directory"
    );
}

/// `/new` in an unjailed session clears `state.jailed`, even when the prior
/// conversation was a jailed session opened outside jail.
#[tokio::test]
async fn new_in_an_unjailed_session_clears_jailed_state() {
    let mut h = trusted_harness().await;
    h.app.set_launch_overrides(hrdr_app::LaunchOverrides {
        trust_flag: true,
        ..Default::default()
    });
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "new-clears-jailed");
    h.app
        .resume_locked_path_origin(id, &path, true)
        .expect("the explicit flag allows the resume");
    assert!(!h.app.session_jailed(), "the session is not jailed");
    assert!(
        h.app.state().jailed,
        "the adopted jailed conversation carries jailed = true"
    );
    h.submit("/new").await;
    assert!(
        !h.app.state().jailed,
        "/new in an unjailed session clears jailed"
    );
}
