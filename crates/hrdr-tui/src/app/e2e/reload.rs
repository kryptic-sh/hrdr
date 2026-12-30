//! Config reload and the background discoveries that change a running app.

use super::*;

/// A reload of a VALID config applies it and says so: the hot reload (the mtime
/// poll) names the file in the style the new config chose, and `/reload` shows
/// the manual notice.
#[tokio::test]
async fn a_successful_config_reload_applies_it_and_says_so() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for style in [true, false] {
        std::fs::write(&path, format!("unix_style_paths = {style}\n")).unwrap();
        h.app.config_stamp = (None, None, None);
        h.app.maybe_reload_config();
        assert_eq!(h.app.cfg.unix_style_paths, style, "the reload applied");
        let expected = hrdr_app::reload_hot_message(style);
        assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()));

        std::fs::write(&path, format!("unix_style_paths = {}\n", !style)).unwrap();
        h.submit("/reload").await;
        assert_eq!(h.app.cfg.unix_style_paths, !style, "the reload applied");
        assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::RELOAD_MANUAL_MSG));
    }
}

/// The trust gate's answer and the jail it applied are the session's: a config
/// reload must not reset `project_trusted` to its default or let a file's
/// sandbox setting unjail the session.
#[tokio::test]
async fn a_config_reload_keeps_the_trust_gate_answer_and_its_jail() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    h.app.cfg.apply_untrusted_jail();
    std::fs::write(&path, "sandbox = \"none\"\nunix_style_paths = false\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert!(!h.app.cfg.unix_style_paths, "the reload applied");
    assert!(
        !h.app.cfg.project_trusted,
        "the session's trust answer survives the reload"
    );
    assert_eq!(
        h.app.cfg.sandbox,
        hrdr_tools::SandboxMode::Jail,
        "the jail the gate applied survives the reload"
    );
    assert!(
        !h.app.cfg.read_only,
        "jail holds without read_only, so the mode alone decides it"
    );
    assert_eq!(
        hrdr_agent::effective_sandbox(h.app.cfg.sandbox, h.app.cfg.read_only),
        hrdr_tools::SandboxMode::Jail,
        "the effective jail survives the reload"
    );
    assert_eq!(
        h.app.cfg.session_sandbox,
        hrdr_tools::SandboxMode::Jail,
        "the session sandbox the jail displaced survives the reload"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(hrdr_app::reload_hot_message(false).as_str()),
        "an untrusted folder's forced jail never announces a restart"
    );
}

/// A reload whose file and environment sandbox value did not change says nothing
/// about a restart, even when launch flags put the running session elsewhere.
#[tokio::test]
async fn a_reload_without_a_file_sandbox_change_says_nothing_about_a_restart() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    h.app.sync_panes();
    std::fs::write(&path, "theme = \"light\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.toasts.last_body(),
        Some(hrdr_app::reload_hot_message(h.app.cfg.unix_style_paths).as_str()),
        "an unrelated edit is not reported as a sandbox change"
    );
}

/// A read-only session keeps its `read` mode across a reload that requested
/// another sandbox: the config is left on the mode the agent really has.
#[tokio::test]
async fn a_reload_keeps_a_read_only_sessions_read_mode() {
    let _home = isolated_data_home();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::Read, true, |_| {}).await;
    h.app.sync_panes();
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "sandbox = \"jail\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert_eq!(
        hrdr_agent::effective_sandbox(h.app.cfg.sandbox, h.app.cfg.read_only),
        hrdr_tools::SandboxMode::Read,
        "the reloaded config represents the running read mode"
    );
}

/// The hot reload end to end: a save the OS watcher sees reaches the UI loop
/// as `ConfigChanged` and applies the new config. The other reload tests call
/// `maybe_reload_config` themselves, which skips this link.
#[tokio::test]
async fn a_config_save_reaches_the_loop_through_the_watcher() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let before = h.app.cfg.unix_style_paths;
    let _watch = h.app.start_config_watch();
    // Let the OS watcher register before touching the file.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    std::fs::write(&path, format!("unix_style_paths = {}\n", !before)).unwrap();
    let mut pings = 0usize;
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel closed");
            let is_config_changed = matches!(msg, TurnMsg::ConfigChanged);
            h.app.on_turn_msg(msg);
            if is_config_changed {
                pings += 1;
                if h.app.cfg.unix_style_paths == !before {
                    return;
                }
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for the watcher's reload ping to apply \
                 unix_style_paths = {} (received {pings} ConfigChanged ping(s), \
                 current unix_style_paths = {}, last toast = {:?})",
                !before,
                h.app.cfg.unix_style_paths,
                h.app.toasts.last_body()
            )
        });

    assert_eq!(h.app.cfg.unix_style_paths, !before, "the save was applied");
    let expected = hrdr_app::reload_hot_message(!before);
    assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()));
}

/// A config ping that arrives while the TUI event queue is full is delayed
/// until the loop drains, not lost: the poller in `hrdr_app::watch_config`
/// advances its stamp before it pings, so a dropped ping would wait for the
/// next event or `/reload`. The debounce thread blocks in `blocking_send`
/// instead.
#[tokio::test]
async fn a_full_event_queue_delays_the_config_ping_instead_of_losing_it() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let before = h.app.cfg.unix_style_paths;
    let _watch = h.app.start_config_watch();
    // Let the OS watcher register before touching the file.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Fill the queue to capacity, so the ping cannot land when it is sent.
    for _ in 0..super::super::TUI_EVENT_CAP {
        h.app
            .tx
            .try_send(TurnMsg::PeerReady)
            .expect("room while filling the queue");
    }
    std::fs::write(&path, format!("unix_style_paths = {}\n", !before)).unwrap();
    // Long enough for the debounce and a poller tick to try the ping while the
    // queue is still full.
    tokio::time::sleep(std::time::Duration::from_millis(2800)).await;

    // Draining the queue has to reveal the ping: the old `try_send` dropped it
    // and the poller already took the new stamp, so nothing would arrive.
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("the queue stays open");
            if matches!(msg, TurnMsg::ConfigChanged) {
                return msg;
            }
        }
    };
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), wait)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the config ping was lost while the event queue was full: no \
                 ConfigChanged arrived after draining the queue \
                 (unix_style_paths = {}, last toast = {:?})",
                h.app.cfg.unix_style_paths,
                h.app.toasts.last_body()
            )
        });
    h.app.on_turn_msg(msg);
    assert_eq!(
        h.app.cfg.unix_style_paths, !before,
        "the delayed ping carries the config change and applies it"
    );
}

/// Regression: if a save creates/truncates the config file to 0 bytes and then
/// writes the new body within the same coarse filesystem mtime tick, a reload
/// that observed the empty file must NOT prevent the follow-up ping from
/// reloading once the bytes land.
#[tokio::test]
async fn config_reload_detects_length_change_within_same_mtime_tick() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let before = h.app.cfg.unix_style_paths;

    // Step 1: simulate a create/truncate landing before any bytes are written.
    std::fs::write(&path, "").unwrap();
    let tick = std::fs::metadata(&path).unwrap().modified().unwrap();
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.cfg.unix_style_paths, before,
        "empty file keeps default"
    );
    assert_eq!(
        h.app.config_stamp,
        (
            Some(std::fs::canonicalize(&path).unwrap()),
            Some(tick),
            Some(0)
        )
    );

    // Step 2: write the body and pin mtime back to `tick`, simulating a write
    // that finishes inside the same filesystem timestamp granularity.
    let body = format!("unix_style_paths = {}\n", !before);
    std::fs::write(&path, &body).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(tick)
        .unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    assert_eq!(meta.modified().unwrap(), tick);
    assert_eq!(meta.len(), body.len() as u64);

    // Step 3: follow-up watcher ping must still reload because length changed.
    h.app.toasts = hjkl_holler::HollerBus::new();
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.cfg.unix_style_paths, !before,
        "reload must fire when length changes within the same mtime tick"
    );
    assert_eq!(
        h.app.config_stamp,
        (
            Some(std::fs::canonicalize(&path).unwrap()),
            Some(tick),
            Some(body.len() as u64)
        )
    );
    let expected = hrdr_app::reload_hot_message(!before);
    assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()));

    // Step 4: once mtime and length both match, a duplicate ping is a no-op.
    h.app.toasts = hjkl_holler::HollerBus::new();
    h.app.maybe_reload_config();
    assert_eq!(h.app.toasts.last_body(), None);
}

/// A config file that is a link, swapped for another file with the same
/// modified time and byte length, reloads: only the path `canonicalize`
/// resolves the link to differs, so a guard on time and length alone never
/// fires for the swap.
#[tokio::test]
async fn a_config_link_swapped_to_another_file_with_the_same_stamp_reloads() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let first = path.with_file_name("first.toml");
    let second = path.with_file_name("second.toml");
    std::fs::write(&first, "# one config\n").unwrap();
    std::fs::write(&second, "# one config\n").unwrap();
    // Same length, same modified time: only the resolved path separates them.
    let stamp = std::fs::metadata(&first).unwrap().modified().unwrap();
    std::fs::File::options()
        .write(true)
        .open(&second)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    if !hrdr_test_support::symlink_or_skip(&first, &path) {
        return;
    }

    // The first target loads and the link's stamp is recorded as the baseline.
    h.app.maybe_reload_config();
    let meta = std::fs::metadata(&path).unwrap();
    assert_eq!(
        h.app.config_stamp,
        (
            Some(std::fs::canonicalize(&path).unwrap()),
            meta.modified().ok(),
            Some(meta.len())
        ),
        "the first target's stamp is recorded"
    );
    h.app.toasts = hjkl_holler::HollerBus::new();

    // Swap the link to the other file: same time, same length, new path.
    std::fs::remove_file(&path).unwrap();
    if !hrdr_test_support::symlink_or_skip(&second, &path) {
        return;
    }
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.toasts.last_body(),
        Some(hrdr_app::reload_hot_message(h.app.cfg.unix_style_paths).as_str()),
        "the swapped link must reload — only its resolved path differs"
    );
}

#[tokio::test]
async fn config_diagnostic_path_style_reload_failures_keep_active_state() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for active in [true, false] {
        std::fs::write(&path, format!("unix_style_paths = {active}\n")).unwrap();
        h.app.apply_config_reload(true);
        let dir = h.app.dir.clone();
        let bell = h.app.bell;
        for manual in [true, false] {
            for text in [
                format!(
                    "unix_style_paths = {}\nmax_tokens = 'C:\\reason\\unchanged'\n",
                    !active
                ),
                "unix_style_paths = 'false'\n".into(),
                "unix_style_paths = false\nbroken = [\n".into(),
                format!(
                    "unix_style_paths = {}\nsandbox_writable_roots = ['relative\\root']\n",
                    !active
                ),
            ] {
                std::fs::write(&path, &text).unwrap();
                let expected = hrdr_agent::AgentConfig::reload_checked(active)
                    .err()
                    .unwrap();
                let expected = hrdr_app::reload_invalid_message(&expected);
                h.app.config_stamp = (None, None, None);
                if manual {
                    h.submit("/reload").await;
                } else {
                    h.app.maybe_reload_config();
                }
                assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()), "{text}");
                assert_eq!(h.app.cfg.unix_style_paths, active);
                assert_eq!(h.app.dir, dir);
                assert_eq!(h.app.bell, bell);
                let meta = std::fs::metadata(&path).unwrap();
                assert_eq!(
                    h.app.config_stamp,
                    (
                        Some(std::fs::canonicalize(&path).unwrap()),
                        meta.modified().ok(),
                        Some(meta.len())
                    )
                );
                let diagnostic = if text.contains("sandbox_writable_roots") {
                    let label =
                        hrdr_tools::display_path(std::path::Path::new(r"relative\root"), active);
                    format!("sandbox_writable_roots entries must be absolute paths: {label:?}")
                } else {
                    format!(
                        "{}: could not parse config file:",
                        hrdr_tools::display_path(&path, active)
                    )
                };
                assert!(expected.contains(&diagnostic), "{expected}");
            }
        }
        std::fs::write(&path, format!("unix_style_paths = {}\n", !active)).unwrap();
        h.app.config_stamp = (None, None, None);
        h.app.maybe_reload_config();
        assert_eq!(h.app.cfg.unix_style_paths, !active);
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(
            h.app.config_stamp,
            (
                Some(std::fs::canonicalize(&path).unwrap()),
                meta.modified().ok(),
                Some(meta.len())
            )
        );
    }
}

#[tokio::test]
async fn config_mutation_path_style_tui_forwarding_and_mtime() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for style in [true, false] {
        h.app.cfg.unix_style_paths = style;
        h.app.config_stamp = (None, None, None);
        std::fs::write(&path, b"\xffinvalid UTF-8").unwrap();
        let label = hrdr_tools::display_path(&path, style);
        h.app
            .persist_setting("theme", hrdr_agent::ConfigValue::Str(r"C:\value\unchanged"));
        assert_eq!(
            h.app.toasts.last_body(),
            Some(format!("couldn't save 'theme' to config: reading config file {label}").as_str())
        );
        assert_eq!(h.app.config_stamp, (None, None, None));
        h.app.unpersist_setting("theme");
        assert_eq!(
            h.app.toasts.last_body(),
            Some(format!("couldn't update config: reading config file {label}").as_str())
        );
        assert_eq!(h.app.config_stamp, (None, None, None));
        assert_eq!(std::fs::read(&path).unwrap(), b"\xffinvalid UTF-8");

        std::fs::write(&path, "# preserved\n").unwrap();
        h.app
            .persist_setting("theme", hrdr_agent::ConfigValue::Str(r"C:\value\unchanged"));
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(
            h.app.config_stamp,
            (
                Some(std::fs::canonicalize(&path).unwrap()),
                meta.modified().ok(),
                Some(meta.len())
            )
        );
        h.app.toasts = hjkl_holler::HollerBus::new();
        h.app.maybe_reload_config();
        assert_eq!(h.app.toasts.last_body(), None);
        let doc = hrdr_agent::read_config_file::<serde_json::Value>().unwrap();
        assert_eq!(doc["theme"].as_str(), Some(r"C:\value\unchanged"));
        h.app.config_stamp = (None, None, None);
        h.app.unpersist_setting("theme");
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(
            h.app.config_stamp,
            (
                Some(std::fs::canonicalize(&path).unwrap()),
                meta.modified().ok(),
                Some(meta.len())
            )
        );
        h.app.toasts = hjkl_holler::HollerBus::new();
        h.app.maybe_reload_config();
        assert_eq!(h.app.toasts.last_body(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# preserved\n");
    }
}

#[tokio::test]
async fn session_read_diagnostics_restyle_on_reload_without_rewriting_files() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();
    let broken = hrdr_app::session_file_path(&cwd, "broken");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    let json = r#"{"version":"C:\\reason\\unchanged"}"#;
    std::fs::write(&broken, json).unwrap();
    let reason = serde_json::from_str::<hrdr_app::Session>(json)
        .unwrap_err()
        .to_string();
    let mtime = std::fs::metadata(&broken).unwrap().modified().unwrap();
    // Only this test's cwd directory is ours: see `isolated_data_home`.
    let sessions = hrdr_app::list_sessions(true)
        .into_iter()
        .filter(|meta| meta.path.parent() == broken.parent())
        .collect();
    h.app.session_selector = Some(crate::app::session_selector(sessions));
    h.app.session_selector.as_mut().unwrap().push_char('b');
    h.render();
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        h.app.apply_config_reload(true);
        let expected_path = hrdr_tools::display_path(&broken, style);
        let expected = format!("parsing {expected_path}: {reason}");
        let sel = h.app.session_selector.as_ref().unwrap();
        assert_eq!(sel.filter, "b");
        assert_eq!(sel.selected, 0);
        let meta = sel.current().unwrap();
        assert_eq!(meta.path, broken);
        assert_eq!(meta.id, "broken");
        assert_eq!(meta.error.as_deref(), Some(expected.as_str()));
        h.render();
        assert_eq!(
            h.app.session_rows.as_ref().unwrap().rows[0].4.as_deref(),
            Some(expected.as_str())
        );
        h.app.resume_locked_path("broken".into(), &broken);
        assert_eq!(
            h.app.toasts.last_body(),
            Some(format!("can't load session broken: parsing {expected_path}").as_str())
        );
        h.app.fork_session("broken".into(), &broken);
        assert_eq!(
            h.app.toasts.last_body(),
            Some(
                format!("couldn't fork session broken: reading {expected_path}: {expected}")
                    .as_str()
            )
        );
        assert_eq!(h.app.current_cwd(), cwd);
        assert!(h.app.state().id.is_none());
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), json);
        assert_eq!(
            std::fs::metadata(&broken).unwrap().modified().unwrap(),
            mtime
        );
    }
}

#[tokio::test]
async fn session_style_reload_repairs_metadata_and_preserves_picker_snapshot() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let broken = h._tmp.path().join("broken.json");
    std::fs::write(&broken, "{{{").unwrap();
    let meta = |id: &str| hrdr_app::SessionMeta {
        id: id.into(),
        name: id.into(),
        cwd: String::new(),
        updated: 0,
        model: None,
        path: h._tmp.path().join(format!("{id}.json")),
        error: None,
    };
    let mut corrupt = meta("broken");
    corrupt.name.clear();
    corrupt.error = Some(format!(
        "{:#}",
        hrdr_app::Session::load_path(&broken, true).unwrap_err()
    ));
    let choices = vec![corrupt, meta("match-a"), meta("match-b"), meta("hidden")];
    let paths: Vec<_> = choices.iter().map(|m| m.path.clone()).collect();
    h.app.session_selector = Some(crate::app::session_selector(choices));
    let sel = h.app.session_selector.as_mut().unwrap();
    for c in "match".chars() {
        sel.push_char(c);
    }
    sel.down();
    assert_eq!(sel.selected, 1);
    assert_eq!(sel.current().unwrap().path, paths[2]);
    h.render();

    let mut repaired = hrdr_app::Session::new(hrdr_app::SessionState {
        name: "match repaired".into(),
        cwd: h
            ._tmp
            .path()
            .join("searchable-workspace")
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    });
    repaired.updated = 1_700_000_000;
    std::fs::write(&broken, serde_json::to_vec(&repaired).unwrap()).unwrap();
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        h.app.apply_config_reload(true);
        let sel = h.app.session_selector.as_ref().unwrap();
        assert_eq!(sel.filter, "match");
        assert_eq!(sel.current().unwrap().path, paths[2]);
        let fixed = sel
            .rows()
            .find(|m| m.path == broken)
            .expect("repaired name searchable");
        assert_eq!(fixed.id, "broken");
        assert_eq!(fixed.name, repaired.state.name);
        assert_eq!(fixed.cwd, repaired.state.cwd);
        assert_eq!(fixed.updated, repaired.updated);
        assert_eq!(fixed.error, None);
        h.render();
        let row = &h.app.session_rows.as_ref().unwrap().rows[0];
        assert_eq!(row.0, "broken");
        assert_eq!(row.1, repaired.state.name);
        assert_eq!(row.4, None);
    }
    let sel = h.app.session_selector.as_mut().unwrap();
    while !sel.filter.is_empty() {
        sel.backspace();
    }
    assert_eq!(
        sel.rows().map(|m| m.path.clone()).collect::<Vec<_>>(),
        paths
    );
    for c in "searchable-workspace".chars() {
        sel.push_char(c);
    }
    assert_eq!(sel.rows().count(), 1);
    assert_eq!(sel.current().unwrap().path, broken);
    for c in "no-such-session".chars() {
        sel.push_char(c);
    }
    assert!(sel.current().is_none());
    let empty_filter = sel.filter.clone();
    h.render();
    hrdr_agent::persist_setting(
        "unix_style_paths",
        hrdr_agent::ConfigValue::Bool(false),
        false,
    )
    .unwrap();
    h.app.apply_config_reload(true);
    let sel = h.app.session_selector.as_mut().unwrap();
    assert_eq!(sel.filter, empty_filter);
    assert!(sel.current().is_none());
    assert_eq!(sel.selected, 0);
    while !sel.filter.is_empty() {
        sel.backspace();
    }
    assert_eq!(
        sel.rows().map(|m| m.path.clone()).collect::<Vec<_>>(),
        paths
    );
}

#[tokio::test]
async fn path_style_reload_updates_cwd_chrome_and_warm_session_picker() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let initial_cwd = h.app.current_cwd();
    let initial_expected = if cfg!(windows) {
        initial_cwd.replace('\\', "/")
    } else {
        initial_cwd.clone()
    };
    assert_eq!(h.app.dir, initial_expected);
    let cwd = h._tmp.path().join("nested");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = hrdr_tools::canonical_cwd(&cwd).unwrap();
    hrdr_agent::trust::trust(&cwd, true).expect("trust the nested directory");
    h.type_str(&format!("/cwd {}", cwd.display()));
    h.press(KeyCode::Enter);
    let raw_cwd = cwd.to_string_lossy().into_owned();
    assert_eq!(
        h.app.dir,
        if cfg!(windows) {
            raw_cwd.replace('\\', "/")
        } else {
            raw_cwd.clone()
        }
    );
    let slug = hrdr_agent::cwd_slug(&raw_cwd);
    let session_path = h._tmp.path().join("session.json");
    h.app.session_selector = Some(crate::app::session_selector(vec![hrdr_app::SessionMeta {
        id: "path-style".into(),
        name: "Path style".into(),
        cwd: raw_cwd.clone(),
        updated: jiff::Timestamp::now().as_second() as u64,
        model: None,
        path: session_path.clone(),
        error: None,
    }]));
    h.render();
    let width = h.app.session_rows.as_ref().unwrap().inner_w;
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        let agent = h.app.agent.clone();
        let guard = agent.lock().await;
        h.app.apply_config_reload(true);
        let expected = if cfg!(windows) && style {
            raw_cwd.replace('\\', "/")
        } else {
            raw_cwd.clone()
        };
        assert_eq!(
            h.app.dir, expected,
            "chrome updates before the agent unlocks"
        );
        h.render();
        let cache = h.app.session_rows.as_ref().unwrap();
        assert_eq!(cache.inner_w, width);
        assert_eq!(cache.filter, "");
        assert_eq!(cache.rows[0].3, expected);
        let meta = h
            .app
            .session_selector
            .as_ref()
            .unwrap()
            .rows()
            .next()
            .unwrap();
        assert_eq!(meta.cwd, raw_cwd);
        assert_eq!(meta.id, "path-style");
        assert_eq!(meta.path, session_path);
        assert_eq!(guard.cwd(), cwd);
        drop(guard);
        assert_eq!(h.app.current_cwd(), raw_cwd);
        assert_eq!(hrdr_agent::cwd_slug(&h.app.current_cwd()), slug);
        let selector = h.app.session_selector.take();
        // The header's fixed overhead sits well under the default width, so a
        // width of the default plus the path's display width always fits the
        // cwd row on one row, however long the temp directory is.
        let width = u16::try_from(
            usize::from(Harness::DEFAULT_WIDTH)
                + unicode_width::UnicodeWidthStr::width(expected.as_str()),
        )
        .expect("test terminal width");
        // The `/cwd` toast and the manual-reload toast (`reloaded config (theme,
        // effort, toggles)`) sit over the header path.
        h.app.toasts = hjkl_holler::HollerBus::new();
        let screen = h.render_w(width);
        assert!(screen.contains(&expected), "{screen}");
        h.app.session_selector = selector;
    }
}

#[tokio::test]
async fn path_style_reload_reaches_following_tool_results() {
    let _home = isolated_data_home();
    let replies = [false, true]
        .into_iter()
        .flat_map(|_| {
            [
                MockReply::ToolCall {
                    name: "read".into(),
                    args: r#"{"path":"nested/missing"}"#.into(),
                },
                MockReply::Text("done".into()),
            ]
        })
        .collect();
    let mut h = Harness::new(replies).await;
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        let agent = h.app.agent.clone();
        let guard = agent.lock().await;
        h.app.apply_config_reload(true);
        tokio::task::yield_now().await;
        drop(guard);
        assert_eq!(agent.lock().await.unix_style_paths(), style);
        h.submit("read the missing file").await;
        let result = h
            .app
            .transcript()
            .iter()
            .rev()
            .find_map(|entry| match &entry.kind {
                EntryKind::Tool {
                    name,
                    result,
                    done: true,
                    ..
                } if name == "read" => Some(result),
                _ => None,
            })
            .expect("the real read tool completed");
        let suffix = if cfg!(windows) && !style {
            r"nested\missing"
        } else {
            "nested/missing"
        };
        assert!(result.contains(suffix), "{result}");
    }
}

#[tokio::test]
async fn path_style_reload_rebuilds_warm_tool_headers_without_changing_payloads() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true;
    h.app.cfg.unix_style_paths = true;
    let args = r#"{"path":"docs/backlog.md","old_string":"a\\b/c","new_string":"x\\y/z"}"#;
    let result = "@@ -1 +1 @@\n-a\\b/c\n+x\\y/z";
    let idx = h.app.transcript().len();
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "path-style".into(),
        name: "edit".into(),
        args: args.into(),
        result: result.into(),
        ok: true,
        done: true,
    }));
    assert!(h.render().contains("edit docs/backlog.md"));
    let warm = crate::ui::block_cache_ptr(h.app.render_cache_id, idx);
    assert!(warm.is_some());
    h.render();
    assert_eq!(crate::ui::block_cache_ptr(h.app.render_cache_id, idx), warm);
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        h.app.apply_config_reload(true);
        assert_eq!(h.app.cfg.unix_style_paths, style);
        assert!(crate::ui::block_cache_ptr(h.app.render_cache_id, idx).is_none());
        let screen = h.render();
        let expected = if cfg!(windows) && !style {
            r"edit docs\backlog.md"
        } else {
            "edit docs/backlog.md"
        };
        assert!(screen.contains(expected), "{screen}");
        assert!(crate::ui::block_cache_ptr(h.app.render_cache_id, idx).is_some());
        let EntryKind::Tool {
            args: actual_args,
            result: actual_result,
            ..
        } = &h.app.transcript()[idx].kind
        else {
            panic!("tool disappeared")
        };
        assert_eq!(actual_args, args);
        assert_eq!(actual_result, result);
    }
}

/// A background file-watcher setup finishing for an earlier directory must be
/// discarded once `/cwd` has bumped `file_watcher_generation`, while the
/// matching generation installs the new watcher.
#[tokio::test]
async fn stale_file_watcher_ready_message_is_discarded_after_cwd_change() {
    let mut h = Harness::new(vec![]).await;
    h.app.defer_startup_io = true;
    let stale_gen = h.app.file_watcher_generation;

    let next_dir = tempfile::tempdir().unwrap();
    let next_path = hrdr_tools::canonical_cwd(next_dir.path()).unwrap();
    hrdr_agent::trust::trust(&next_path, true).expect("trust the next directory");
    h.type_str(&format!("/cwd {}", next_path.display()));
    h.press(KeyCode::Enter);
    let current_gen = h.app.file_watcher_generation;
    assert!(
        current_gen > stale_gen,
        "cwd change must advance file_watcher_generation"
    );
    assert!(
        h.app.file_watcher.is_none(),
        "cwd change drops the previous watcher while the new one arms"
    );

    let stale_watcher = notify::recommended_watcher(|_| {}).expect("construct dummy watcher");
    h.app.on_turn_msg(TurnMsg::FileWatcherReady {
        generation: stale_gen,
        watcher: Box::new(stale_watcher),
    });
    assert!(
        h.app.file_watcher.is_none(),
        "stale FileWatcherReady must be discarded"
    );

    h.wait_for("current file watcher", |m| {
        matches!(
            m,
            TurnMsg::FileWatcherReady { generation, .. } if *generation == current_gen
        )
    })
    .await;
    assert!(
        h.app.file_watcher.is_some(),
        "matching FileWatcherReady installs the new watcher"
    );
}

/// Deferred startup leaves `commands` and `skills` empty until
/// `spawn_discover_extensions` delivers `TurnMsg::ExtensionsDiscovered`,
/// invalidates the completion cache on arrival, and ignores a stale generation
/// after a newer directory change.
#[tokio::test]
async fn extensions_discovered_populates_commands_and_skills_and_discards_stale_generation() {
    let _env = shared_data_home();
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    std::fs::create_dir_all(cwd.join(".hrdr/commands")).unwrap();
    std::fs::write(
        cwd.join(".hrdr/commands/hello.md"),
        "---\ndescription: say hello\n---\nHello!",
    )
    .unwrap();
    let skill_dir = cwd.join(".hrdr/skills/greet");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: greet\ndescription: greet the user\n---\nGreet nicely.",
    )
    .unwrap();

    let config = AgentConfig {
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app =
        App::new_with_options(config, ui, TEST_LOGO, false, true, test_clipboard).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    assert!(
        app.commands.is_empty(),
        "deferred startup must not discover commands synchronously"
    );
    assert!(
        app.skills.skills.is_empty(),
        "deferred startup must not discover skills synchronously"
    );

    // The popup is computed, and remembered, before the commands are there.
    app.editor.set_content(":hello");
    assert!(app.active_completions().is_none());

    app.spawn_discover_extensions();
    let first_gen = app.extensions_generation;
    let before_comp_gen = app.completion_generation;
    let (generation, commands, skills) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let msg = rx.recv().await.expect("turn channel closed");
                match msg {
                    TurnMsg::ExtensionsDiscovered {
                        generation,
                        commands,
                        skills,
                    } => return (generation, commands, skills),
                    other => app.on_turn_msg(other),
                }
            }
        })
        .await
        .expect("timed out waiting for ExtensionsDiscovered");
    assert_eq!(generation, first_gen);
    let stale_commands = commands.clone();
    let stale_skills = skills.clone();

    app.on_turn_msg(TurnMsg::ExtensionsDiscovered {
        generation,
        commands,
        skills,
    });
    assert!(
        app.commands.iter().any(|c| c.name == "hello"),
        "discovered project command should be populated"
    );
    assert!(
        app.skills.skills.iter().any(|s| s.name == "greet"),
        "discovered project skill should be populated"
    );
    assert!(
        app.completion_generation > before_comp_gen,
        "ExtensionsDiscovered must bump completion_generation"
    );
    let offered = app
        .active_completions()
        .expect("a popup for the text that had none before");
    assert_eq!(offered.items[0].insertion, ":hello", "not a stale popup");

    let other = tempfile::tempdir().unwrap();
    let other = hrdr_tools::canonical_cwd(other.path()).unwrap();
    hrdr_agent::trust::trust(&other, true).expect("trust the other directory");
    {
        let mut host = super::super::commands::TuiHost {
            app: &mut app,
            from_hub: false,
            hub_error: None,
        };
        assert!(hrdr_app::dispatch(
            &mut host,
            &format!("/cwd {}", other.display())
        ));
    }
    assert!(
        app.extensions_generation > first_gen,
        "cwd change must advance extensions_generation"
    );
    assert!(!app.commands.iter().any(|c| c.name == "hello"));
    assert!(!app.skills.skills.iter().any(|s| s.name == "greet"));

    app.on_turn_msg(TurnMsg::ExtensionsDiscovered {
        generation: first_gen,
        commands: stale_commands,
        skills: stale_skills,
    });
    assert!(
        !app.commands.iter().any(|c| c.name == "hello"),
        "stale ExtensionsDiscovered must not overwrite newer commands"
    );
    assert!(
        !app.skills.skills.iter().any(|s| s.name == "greet"),
        "stale ExtensionsDiscovered must not overwrite newer skills"
    );
}

/// `spawn_connect_mcp` runs MCP server connection on a background task and
/// delivers the resulting notices through `TurnMsg::McpConnected` without
/// blocking startup.
#[tokio::test]
async fn spawn_connect_mcp_delivers_reports_without_blocking_startup() {
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.mcp.push(hrdr_agent::McpServerConfig {
            name: "stub".to_string(),
            command: None,
            args: Vec::new(),
            env: std::collections::HashMap::new(),
            url: None,
            transport: None,
            headers: std::collections::HashMap::new(),
            disabled: false,
        });
    })
    .await;

    h.app.spawn_connect_mcp();
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s.contains("MCP 'stub'"))),
        "spawn_connect_mcp must deliver notices asynchronously via TurnMsg"
    );

    h.wait_for("mcp connected", |m| matches!(m, TurnMsg::McpConnected(..)))
        .await;
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s.contains("MCP 'stub' skipped"))),
        "McpConnected notice should be surfaced in the transcript"
    );
}

/// A config reload while the agent lock is busy still applies its temperature:
/// the change is process-scoped pending work, not a `try_lock` that skips.
#[tokio::test]
async fn a_config_reload_while_the_agent_lock_is_busy_still_sets_temperature() {
    let mut h = Harness::new(vec![]).await;
    let mut cfg = h.app.cfg.clone();
    cfg.temperature = Some(0.4);
    let ui = hrdr_app::UiConfig::load();

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.apply_runtime_config(&cfg, &ui);
    drop(guard);

    assert_eq!(
        h.app.agent.lock().await.temperature(),
        Some(0.4),
        "the queued config reload was dropped by the busy lock"
    );
}
