//! `App` unit tests: TTL default, `HitRect`, pruning, reload, panes and chrome,
//! status-line payload, `EventSender`, session save and resume, cancel replies.

use super::HitRect;

/// The TUI's TODO-panel default lifetime must track the shared UI-config
/// default (the aging logic itself is tested in `hrdr-app`).
#[test]
fn ttl_matches_config_default() {
    assert_eq!(5, hrdr_app::DEFAULT_TODO_TTL_TURNS);
}

// ---- HitRect hit-test (transcript tool-block click targeting) ----

/// `HitRect::contains` is the sole gate for all mouse hit-testing in the
/// TUI (tool-block expansion, sub-agent panel rows, the follow button).
/// Verify the boundary arithmetic is correct in all four directions.
#[test]
fn hitrect_contains_boundary() {
    // Rectangle occupying columns 10–29, rows 5–7 (w=20, h=3).
    let r = HitRect {
        x: 10,
        y: 5,
        w: 20,
        h: 3,
    };

    // Corners and a centre cell must be inside.
    assert!(r.contains(10, 5), "top-left corner should be inside");
    assert!(
        r.contains(29, 7),
        "bottom-right corner (x+w-1, y+h-1) should be inside"
    );
    assert!(r.contains(20, 6), "centre cell should be inside");

    // Each boundary's immediate outside must be rejected.
    assert!(!r.contains(9, 5), "one col left of rect should be outside");
    assert!(!r.contains(30, 5), "x+w (exclusive) should be outside");
    assert!(!r.contains(10, 4), "one row above rect should be outside");
    assert!(!r.contains(10, 8), "y+h (exclusive) should be outside");
}

/// A zero-size HitRect never contains anything.
#[test]
fn hitrect_zero_size_never_contains() {
    let r = HitRect {
        x: 5,
        y: 5,
        w: 0,
        h: 0,
    };
    assert!(
        !r.contains(5, 5),
        "zero-size rect must never contain any cell"
    );
    assert!(!r.contains(0, 0));
}

// ---- /compact acts on the pane you are looking at ----

use super::{
    App,
    Entry,
    EntryKind,
};
use hrdr_agent::{
    AgentConfig,
    AgentEntry,
    AgentRegistry,
    MAIN_KEY,
    PaneId,
};

/// An app with one delegated sub-agent registered, whose pane is the one on
/// screen — the state a `/compact` typed into a sub-agent's pane runs in.
///
/// The endpoint is a closed loopback port: nothing here is allowed to reach a
/// model, and the sub-agent's history is empty, so the compaction pass returns
/// before it would make a request.
fn app_viewing_a_sub_agent() -> (App, u64, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let config = AgentConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false, // never pick up the developer's real sessions
        ..Default::default()
    };
    let mut app = App::new(config.clone(), ui, "logo").unwrap();

    let sub = hrdr_agent::Agent::new(config).expect("minimal sub-agent");
    let key = app.registry.next_id();
    app.registry.register(AgentEntry {
        key,
        bg_id: None,
        tool_id: None,
        label: "sub".to_string(),
        profile: None,
        model: sub.model_name(),
        provider: Some(sub.provider_name().to_string()),
        base_url: sub.endpoint_base_url(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: Default::default(),
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(sub)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: false,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });
    // The pane only exists once the registry has been folded in.
    app.sync_panes();
    app.panes.focus(PaneId(key));
    assert_eq!(
        app.panes.active(),
        PaneId(key),
        "the sub-agent's pane is the one on screen"
    );
    // The cwd goes back with it: an app whose working directory has been
    // deleted saves and reads nothing like a real one.
    (app, key, tmp)
}

// ---- background commands keep the ticker armed ----

/// The naming policy reaches a turn save through `App`: `Msg` takes the name
/// from the first user turn, `Cwd` from the working directory even when a
/// message is present. Each policy goes through `App::new` so the wiring from
/// config to save is what is under test.
#[tokio::test]
async fn session_naming_policy_names_the_session() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let app_with = |policy: hrdr_agent::SessionNaming| {
        let config = AgentConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            session_naming: policy,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        App::new(config, ui, "logo").unwrap()
    };

    let mut app = app_with(hrdr_agent::SessionNaming::Msg);
    app.sync_and_enqueue_turn_save(
        vec![hrdr_agent::Message::user("a message that names it")],
        cwd.clone(),
        None,
    );
    assert_eq!(
        app.state().name,
        "a message that names it",
        "a Msg-policy session is named from its first user turn"
    );

    app = app_with(hrdr_agent::SessionNaming::Cwd);
    app.sync_and_enqueue_turn_save(
        vec![hrdr_agent::Message::user("a message that would name it")],
        cwd.clone(),
        None,
    );
    assert_eq!(
        app.state().name,
        hrdr_agent::default_session_name(&cwd),
        "a Cwd-policy session is named after its directory"
    );
}

/// A running detached command arms the ticker, and so does an entry whose
/// report is still owed — the wake from the ticker is what runs
/// `maybe_deliver_background`, so without the second half a completion landing
/// between the draw and the select waits for a keypress. Owed covers the
/// steered continuation too: its row has `done` cleared while an earlier answer
/// is unread. A cancelled entry arms nothing.
#[tokio::test]
async fn spinner_live_covers_running_and_undelivered_background_work() {
    let (app, _key, _tmp) = app_viewing_a_sub_agent();
    assert!(!app.spinner_live(), "nothing is running");

    app.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 1,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "shell: cargo test".to_string(),
            ..Default::default()
        });
    assert!(
        app.spinner_live(),
        "a running command keeps the ticker armed"
    );

    {
        let mut tasks = app.background_tasks.lock().unwrap();
        tasks[0].done = true;
        tasks[0].result = Some("ok".to_string());
    }
    assert!(
        app.spinner_live(),
        "an undelivered result keeps the ticker armed"
    );

    {
        let mut tasks = app.background_tasks.lock().unwrap();
        tasks[0].delivered = true;
    }
    assert!(!app.spinner_live(), "delivered and idle: the ticker rests");

    {
        let mut tasks = app.background_tasks.lock().unwrap();
        tasks[0].delivered = false;
        tasks[0].done = false;
        tasks[0].cancelled = false;
        // A steered continuation: the row is a sub-agent running again, with
        // the earlier stretch's report still unread.
        tasks[0].kind = hrdr_tools::BackgroundKind::Task;
        tasks[0].result = Some("second stretch".to_string());
    }
    assert!(
        app.spinner_live(),
        "an owed report arms the ticker even while the next stretch runs"
    );

    {
        let mut tasks = app.background_tasks.lock().unwrap();
        tasks[0].delivered = false;
        tasks[0].cancelled = true;
    }
    assert!(!app.spinner_live(), "a cancelled sub-agent arms nothing");
}

/// A repeating watch listens for as long as the session is open, so on its own it
/// ticks slowly; anything else that needs a tick keeps the rate it had.
#[tokio::test]
async fn a_listening_watch_alone_ticks_slowly() {
    use super::TickRate;
    let (app, _key, _tmp) = app_viewing_a_sub_agent();
    assert_eq!(app.tick_rate(), TickRate::Off);

    let (watch, _cancel) = repeating_watch_row(1);
    app.background_tasks.lock().unwrap().push(watch);
    assert_eq!(app.tick_rate(), TickRate::Listening);

    let others = [
        hrdr_tools::BackgroundTask {
            id: 2,
            kind: hrdr_tools::BackgroundKind::WatchRun { watch: 1 },
            done: true,
            result: Some("a message".to_string()),
            ..Default::default()
        },
        hrdr_tools::BackgroundTask {
            id: 3,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "shell: cargo test".to_string(),
            ..Default::default()
        },
    ];
    for other in others {
        app.background_tasks.lock().unwrap().push(other);
        assert_eq!(app.tick_rate(), TickRate::Animated);
        app.background_tasks.lock().unwrap().pop();
    }
    assert_eq!(app.tick_rate(), TickRate::Listening);
}

/// The one-row working line and the turning in_progress mark redraw while a
/// turn runs, and neither arms the ticker once it ends: an idle list with an
/// `in_progress` row is a still mark, not an animation.
#[tokio::test]
async fn the_working_line_arms_the_ticker_only_while_a_turn_runs() {
    use super::TickRate;
    let (mut app, key, _tmp) = app_viewing_a_sub_agent();
    *app.panes.active_pane_mut().todos.lock().unwrap() = vec![hrdr_tools::TodoItem {
        content: "ship it".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    assert_eq!(
        app.tick_rate(),
        TickRate::Off,
        "a still mark needs no redraw"
    );

    app.registry.begin_turn(key);
    app.sync_panes();
    assert_eq!(
        app.tick_rate(),
        TickRate::Animated,
        "the working line redraws while the turn runs"
    );

    app.registry.end_turn(key);
    app.sync_panes();
    assert_eq!(
        app.tick_rate(),
        TickRate::Off,
        "the turn is over and nothing moves"
    );
}

/// The ticker is not polled while the session is idle, and must not draw every
/// frame it missed once something is animated again.
#[tokio::test]
async fn an_unpolled_ticker_does_not_catch_up() {
    let frame = std::time::Duration::from_millis(crate::ui::SPINNER_FRAME_MS);
    let mut ticker = crate::tui::animation_ticker();
    ticker.tick().await;
    tokio::time::sleep(frame * 5).await;
    let resumed = std::time::Instant::now();
    for _ in 0..3 {
        ticker.tick().await;
    }
    assert!(
        resumed.elapsed() >= frame,
        "three ticks took only {:?}",
        resumed.elapsed()
    );
}

#[tokio::test]
async fn runtime_reload_restyles_warm_theme_picker_and_completion() {
    use hrdr_app::CommandHost;
    // The themes dir follows `XDG_CONFIG_HOME`; keep this test's private root installed.
    let _config_home = super::e2e::isolated_data_home();
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        unix_style_paths: false,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
    let dir = hrdr_app::user_themes_dir().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["style-reload-a", "style-reload-b"] {
        std::fs::write(
            dir.join(format!("{name}.toml")),
            hrdr_app::BUILTIN_THEMES[0].1,
        )
        .unwrap();
    }
    super::commands::TuiHost {
        app: &mut app,
        from_hub: false,
        hub_error: None,
    }
    .begin_theme_selector();
    let sel = app.theme_selector.as_mut().unwrap();
    for c in "style-reload".chars() {
        sel.push_char(c);
    }
    sel.down();
    let spec = sel.current().unwrap().spec.clone();
    app.editor.set_content("/theme style-reload-b");
    assert_eq!(
        app.active_completions().unwrap().items[0].description,
        hrdr_agent::display_dir_with_style(&dir, false)
    );
    for style in [true, false] {
        cfg.unix_style_paths = style;
        app.apply_runtime_config(&cfg, &ui);
        let sel = app.theme_selector.as_ref().unwrap();
        assert_eq!(sel.filter, "style-reload");
        assert_eq!(sel.selected, 1);
        assert_eq!(sel.current().unwrap().spec, spec);
        assert_eq!(
            sel.current().unwrap().source,
            hrdr_agent::display_dir_with_style(&dir, style)
        );
        assert_eq!(
            app.active_completions().unwrap().items[0].description,
            hrdr_agent::display_dir_with_style(&dir, style)
        );
    }
}

#[tokio::test]
async fn runtime_reload_restyles_warm_command_picker_without_rediscovery() {
    use hrdr_app::CommandHost;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".hrdr");
    let commands = root.join("commands");
    let skills = root.join("skills");
    let shadowed = tmp.path().join(".claude").join("skills");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("style-reload.md"), "Body").unwrap();
    let description = r"Keep description\with/slashes";
    std::fs::write(
        commands.join("described.md"),
        format!("---\ndescription: {description}\n---\nBody"),
    )
    .unwrap();
    for dir in [&skills, &shadowed] {
        let base = dir.join("group").join("style-reload");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(
            base.join("SKILL.md"),
            "---\nname: style-reload\ndescription: skill description\n---\nBody",
        )
        .unwrap();
    }
    let invalid = skills.join("broken");
    std::fs::create_dir_all(&invalid).unwrap();
    std::fs::write(invalid.join("SKILL.md"), "Invalid").unwrap();
    let mut cfg = AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        unix_style_paths: false,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
    super::commands::TuiHost {
        app: &mut app,
        from_hub: false,
        hub_error: None,
    }
    .begin_command_selector();
    app.editor.set_content(":described");
    assert_eq!(
        app.active_completions().unwrap().items,
        vec![super::completion::CompletionItem::from((
            ":described".into(),
            description.into()
        ))]
    );
    let sel = app.command_selector.as_mut().unwrap();
    let initial = sel.rows().cloned().collect::<Vec<_>>();
    for c in "style-reload".chars() {
        sel.push_char(c);
    }
    sel.down();
    sel.down();
    assert_eq!(sel.current().unwrap().source_path.as_ref(), Some(&shadowed));
    // A warm picker must restyle its snapshot, not scan the disk again.
    std::fs::write(commands.join("late-arrival.md"), "Late").unwrap();
    for style in [true, false] {
        cfg.unix_style_paths = style;
        app.apply_runtime_config(&cfg, &ui);
        let sel = app.command_selector.as_mut().unwrap();
        assert_eq!(sel.filter, "style-reload");
        assert_eq!(sel.selected, 2);
        assert_eq!(sel.current().unwrap().source_path.as_ref(), Some(&shadowed));
        while !sel.filter.is_empty() {
            sel.backspace();
        }
        let rows = sel.rows().collect::<Vec<_>>();
        assert_eq!(rows.len(), initial.len());
        for (row, original) in rows.iter().zip(&initial) {
            assert_eq!(row.source_path, original.source_path);
            assert_eq!(row.name, original.name);
            assert_eq!(row.description, original.description);
            assert_eq!(row.kind, original.kind);
            assert_eq!(
                row.source,
                hrdr_agent::display_discovery_source(
                    &original.source,
                    original.source_path.as_deref(),
                    style
                )
            );
        }
        let command = rows
            .iter()
            .find(|r| r.name == "style-reload" && r.kind == hrdr_app::PromptEntryKind::Command)
            .unwrap();
        assert_eq!(
            command.detail(),
            hrdr_agent::display_dir_with_style(&commands, style)
        );
        let broken = rows.iter().find(|r| r.name == "broken").unwrap();
        assert_eq!(broken.source_path.as_ref(), Some(&invalid.join("SKILL.md")));
        assert_eq!(
            broken.source,
            hrdr_agent::display_dir_with_style(&invalid.join("SKILL.md"), style)
        );
        let query = hrdr_agent::display_dir_with_style(&shadowed, style);
        for c in query.chars() {
            sel.push_char(c);
        }
        assert_eq!(sel.rows().count(), 1, "refreshed source haystack: {query}");
        assert_eq!(sel.current().unwrap().source_path.as_ref(), Some(&shadowed));
        while !sel.filter.is_empty() {
            sel.backspace();
        }
        for c in "style-reload".chars() {
            sel.push_char(c);
        }
        sel.down();
        sel.down();
        assert_eq!(
            app.active_completions().unwrap().items,
            vec![super::completion::CompletionItem::from((
                ":described".into(),
                description.into()
            ))]
        );
    }
}

/// The live sub-agent retention window is the ordinary purge setting, and a
/// reload has to re-resolve it: the next settle, and the keep set the sweep is
/// handed, must not keep the value the process started with.
#[tokio::test]
async fn a_reload_reresolves_the_live_subagent_retention_window() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
    assert_eq!(
        app.registry.retention_window(),
        std::time::Duration::from_secs(hrdr_agent::DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER),
        "startup resolves the window from the config"
    );

    cfg.retention_subagent_purge_after = Some(1234);
    app.apply_runtime_config(&cfg, &ui);
    assert_eq!(
        app.registry.retention_window(),
        std::time::Duration::from_secs(1234),
        "a reload moves the live window with the file"
    );

    cfg.retention_subagent_purge_after = Some(0);
    app.apply_runtime_config(&cfg, &ui);
    assert_eq!(
        app.registry.retention_window(),
        std::time::Duration::MAX,
        "`0` means never release, through the same reload"
    );
}

/// The finished-command window is the ordinary purge setting too, and a
/// reload has to re-resolve it: the agent prunes a retained `/background`
/// row by the window the registry carries, so an edit must land there.
#[tokio::test]
async fn a_reload_reresolves_the_finished_command_window() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
    assert_eq!(
        app.registry.command_retention_window(),
        std::time::Duration::from_secs(hrdr_agent::DEFAULT_RETENTION_COMMAND_PURGE_AFTER),
        "startup resolves the window from the config"
    );

    cfg.retention_command_purge_after = Some(1234);
    app.apply_runtime_config(&cfg, &ui);
    assert_eq!(
        app.registry.command_retention_window(),
        std::time::Duration::from_secs(1234),
        "a reload moves the window with the file"
    );

    cfg.retention_command_purge_after = Some(0);
    app.apply_runtime_config(&cfg, &ui);
    assert_eq!(
        app.registry.command_retention_window(),
        std::time::Duration::MAX,
        "`0` means never prune the row, through the same reload"
    );
}

#[tokio::test]
async fn a_runtime_config_reload_preserves_cli_ui_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui_overrides = hrdr_app::UiLaunchOverrides {
        bell: Some(false),
        thinking: Some(true),
        icons: Some("ascii".to_string()),
        glyph_mode: Some("ascii".to_string()),
        color: Some("16".to_string()),
        statusbar: Some("wrap".to_string()),
        statusbar_renderer: Some("native".to_string()),
        statusline_command: Some("my-cli-bar".to_string()),
        statusline_interval_secs: Some(7),
        statusline_padded: Some(false),
        layout: Some("compact".to_string()),
        todo_ttl: Some(2),
        todo_panel_max_items: Some(3),
        ..Default::default()
    };
    let mut startup_ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    ui_overrides.apply(&mut startup_ui);
    let mut app = App::new(cfg.clone(), startup_ui, "logo").unwrap();
    app.set_launch_overrides(hrdr_app::LaunchOverrides {
        ui: ui_overrides,
        ..Default::default()
    });

    // Reload a `UiConfig` that contradicts every CLI override.
    let reloaded_ui = hrdr_app::UiConfig {
        bell: true,
        thinking: false,
        icons: Some("nerd".to_string()),
        glyph_mode: Some("unicode".to_string()),
        color: Some("always".to_string()),
        statusbar: Some("none".to_string()),
        statusbar_renderer: Some("hudr".to_string()),
        statusline_command: Some("file-bar".to_string()),
        statusline_interval_secs: 30,
        statusline_padded: true,
        layout: Some("comfy".to_string()),
        todo_ttl: 99,
        todo_panel_max_items: 12,
        ..Default::default()
    };
    app.apply_runtime_config(&cfg, &reloaded_ui);

    assert!(!app.bell, "--no-bell must survive reload");
    assert!(app.thinking, "--thinking must survive reload");
    assert_eq!(app.todo_ttl, 2, "--todo-ttl must survive reload");
    assert_eq!(
        app.todo_panel_max_items, 3,
        "--todo-panel-max-items must survive reload"
    );
    assert_eq!(app.statusbar_mode, hrdr_app::StatusBarMode::Wrap);
    assert_eq!(app.statusbar_renderer, hrdr_app::StatusBarRenderer::Native);
    assert_eq!(app.status_line.command(), Some("my-cli-bar"));
    assert_eq!(
        app.status_line.interval(),
        std::time::Duration::from_secs(7)
    );
    assert!(
        !app.statusline_padded,
        "--no-statusline-padded outranks config.toml on reload"
    );
    assert_eq!(
        app.layout,
        hrdr_app::LayoutStyle::Compact,
        "--layout outranks config.toml on reload"
    );
    assert_eq!(app.glyphs, hrdr_app::Glyphs::Ascii);
    assert_eq!(app.color_depth, hrdr_app::ColorDepth::Ansi16);
    assert_eq!(app.icon_mode, hjkl_icons::IconMode::Ascii);
}

#[tokio::test]
async fn a_runtime_config_reload_preserves_an_empty_statusline_command_override() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui_overrides = hrdr_app::UiLaunchOverrides {
        statusline_command: Some(String::new()),
        ..Default::default()
    };
    let mut startup_ui = hrdr_app::UiConfig {
        auto_resume: false,
        statusline_command: Some("hudr".to_string()),
        ..Default::default()
    };
    ui_overrides.apply(&mut startup_ui);
    let mut app = App::new(cfg.clone(), startup_ui, "logo").unwrap();
    assert!(!app.status_line.active());
    app.set_launch_overrides(hrdr_app::LaunchOverrides {
        ui: ui_overrides,
        ..Default::default()
    });

    let reloaded_ui = hrdr_app::UiConfig {
        statusline_command: Some("hudr".to_string()),
        ..Default::default()
    };
    app.apply_runtime_config(&cfg, &reloaded_ui);

    assert!(
        !app.status_line.active(),
        "`--statusline-command ''` must keep the built-in bar after reload"
    );
}

/// The layout style is live-changeable: `/reload` (or a config edit) moves it
/// both ways, and the default is comfy.
#[tokio::test]
async fn a_runtime_config_reload_applies_the_layout_style() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let mut app = App::new(
        cfg.clone(),
        hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        },
        "logo",
    )
    .unwrap();
    assert_eq!(
        app.layout,
        hrdr_app::LayoutStyle::Comfy,
        "comfy is the default style"
    );

    let compact = hrdr_app::UiConfig {
        layout: Some("compact".to_string()),
        ..Default::default()
    };
    app.apply_runtime_config(&cfg, &compact);
    assert_eq!(app.layout, hrdr_app::LayoutStyle::Compact);

    let comfy = hrdr_app::UiConfig {
        layout: Some("comfy".to_string()),
        ..Default::default()
    };
    app.apply_runtime_config(&cfg, &comfy);
    assert_eq!(app.layout, hrdr_app::LayoutStyle::Comfy);
}

#[test]
fn pruning_main_does_not_clear_sub_agent_tool_expansion() {
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    // The same provider call id on both panes — a backend numbering ids
    // per request — still names two entries, each with its own state.
    let call = || {
        Entry::now(EntryKind::Tool {
            id: "shared-tool-id".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    let sub = call().id();
    app.panes.set_scrollback(1);
    app.active_tool_groups_mut().insert(sub);
    app.panes.main_mut().append_transcript(call());

    app.prune_scrollback();

    assert!(app.active_tool_group_is_open(sub));
}

#[test]
fn prune_and_clear_remove_evicted_tool_expansion_state() {
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    app.panes.set_scrollback(1);
    let evicted = Entry::now(EntryKind::Tool {
        id: "evicted-tool".to_string(),
        name: "shell".to_string(),
        args: "{}".to_string(),
        result: String::new(),
        ok: true,
        done: true,
    });
    let id = evicted.id();
    app.panes.main_mut().append_transcript(evicted);
    app.tool_groups.entry(PaneId::MAIN).or_default().insert(id);
    app.prune_scrollback();
    assert!(
        !app.tool_groups
            .get(&PaneId::MAIN)
            .is_some_and(|groups| groups.contains(&id))
    );

    app.active_tool_groups_mut().insert(id);
    app.clear_transcript();
    assert!(app.tool_groups.is_empty());
    assert!(app.open_entries.is_empty());
}

/// That agent's latest `(prompt, completion)` context reading.
fn usage_last(live: &AgentRegistry, key: u64) -> Option<(u32, u32)> {
    live.with(|v| v.iter().find(|e| e.key == key).and_then(|e| e.usage.last()))
}

/// Compacting a sub-agent's pane is that agent working, so its pane is the one
/// that shows busy and its gauge is the one updated. Keyed to `MAIN_KEY`
/// regardless, the main conversation showed as working while a sub-agent
/// summarized, and the main gauge was the one reset.
#[tokio::test]
async fn compacting_a_sub_agent_pane_runs_that_panes_clock() {
    // A completion autosave runs under the XDG roots; hold them shared against a sibling's root.
    let _env = super::e2e::shared_data_home();
    let (mut app, key, _tmp) = app_viewing_a_sub_agent();
    let live = app.registry.clone();
    live.update(MAIN_KEY, |e| e.usage.set_last(Some((100, 5))));
    live.update(key, |e| e.usage.set_last(Some((200, 7))));

    app.spawn_compaction(None);
    assert!(
        live.is_running(key),
        "the summarized pane is the one whose clock runs"
    );
    assert!(
        !live.is_running(MAIN_KEY),
        "the main conversation is not the one working"
    );

    // What the compaction task reports back when it lands.
    app.on_turn_msg(TurnMsg::Compacted {
        agent_generation: app.agent_generation,
        pane: PaneId(key),
        generation: app.registry.turn_generation(PaneId(key).key()),
        answered: false,
        result: Ok(hrdr_agent::CompactionReport {
            reason: hrdr_agent::CompactionReason::UserRequested,
            before: 10,
            after: 3,
            context_after: 42,
            prompt_tokens: 0,
            cached_prompt_tokens: None,
            output_tokens: 0,
            cost_usd: None,
            stage: hrdr_agent::ShrinkStage::Full,
            attempts: 1,
        }),
    });
    assert!(
        !live.is_running(key),
        "the clock stops on the pane it started on"
    );
    assert_eq!(
        usage_last(&live, key),
        Some((42, 0)),
        "the gauge shows the context the summary left, not the pre-compaction reading — and not zero"
    );
    assert_eq!(
        usage_last(&live, MAIN_KEY),
        Some((100, 5)),
        "the main conversation's context reading is untouched"
    );

    // A no-op compaction (nothing to summarize) leaves the reading alone:
    // nothing changed, so it is still accurate.
    app.on_turn_msg(TurnMsg::Compacted {
        agent_generation: app.agent_generation,
        pane: PaneId(key),
        generation: app.registry.turn_generation(PaneId(key).key()),
        answered: false,
        result: Ok(hrdr_agent::CompactionReport {
            reason: hrdr_agent::CompactionReason::UserRequested,
            before: 3,
            after: 3,
            context_after: 0,
            prompt_tokens: 0,
            cached_prompt_tokens: None,
            output_tokens: 0,
            cost_usd: None,
            stage: hrdr_agent::ShrinkStage::Full,
            attempts: 0,
        }),
    });
    assert_eq!(
        usage_last(&live, key),
        Some((42, 0)),
        "a nothing-to-do pass keeps the existing reading"
    );
}

#[tokio::test]
async fn switch_events_and_report_stay_with_the_originating_pane() {
    let (mut app, key, _tmp) = app_viewing_a_sub_agent();
    app.registry
        .update(MAIN_KEY, |entry| entry.usage.set_last(Some((100, 5))));
    app.on_turn_msg(TurnMsg::SwitchEvent(
        PaneId(key),
        AgentEvent::Usage {
            prompt_tokens: 30,
            completion_tokens: 7,
            decode_ms: 10,
            cached_prompt_tokens: Some(4),
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
            session_cost_usd: None,
            cost_partial: false,
            rate_limits: None,
            quota: None,
        },
    ));
    assert_eq!(usage_last(&app.registry, key), Some((30, 7)));
    assert_eq!(usage_last(&app.registry, MAIN_KEY), Some((100, 5)));

    app.on_turn_msg(TurnMsg::Identity(
        PaneId(key),
        "local://after-switch".parse().unwrap(),
        None,
        Some(1_000),
        Some(hrdr_agent::CompactionReport {
            reason: hrdr_agent::CompactionReason::ModelSwitch,
            before: 10,
            after: 2,
            context_after: 44,
            prompt_tokens: 30,
            cached_prompt_tokens: Some(4),
            output_tokens: 7,
            cost_usd: None,
            stage: hrdr_agent::ShrinkStage::Full,
            attempts: 1,
        }),
    ));
    assert_eq!(usage_last(&app.registry, key), Some((44, 0)));
    assert_eq!(usage_last(&app.registry, MAIN_KEY), Some((100, 5)));
    assert_eq!(
        app.panes.pane_for(key).unwrap().state().model,
        "local://after-switch".parse().unwrap()
    );

    app.set_pane_context_window(PaneId(key), Some(9_999));
    app.on_turn_msg(TurnMsg::Identity(
        PaneId(key),
        "local://unknown-window".parse().unwrap(),
        None,
        None,
        None,
    ));
    assert_eq!(
        app.registry.usage(key).unwrap().context_window,
        None,
        "an unknown incoming window clears stale pane and registry chrome"
    );
    assert_eq!(
        app.panes
            .pane_for(key)
            .unwrap()
            .state()
            .usage
            .context_window,
        None
    );
}

/// A main-agent `Usage` event counted onto the registry after the frame's
/// sync survives a chrome write: the write starts from the entry's usage, not
/// the pane's copy from that sync.
#[tokio::test]
async fn a_chrome_write_keeps_the_usage_counted_since_the_last_sync() {
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    app.sync_panes();
    app.registry.record(
        MAIN_KEY,
        &AgentEvent::Usage {
            prompt_tokens: 30,
            completion_tokens: 7,
            decode_ms: 10,
            cached_prompt_tokens: Some(4),
            cache_creation_tokens: Some(2),
            reasoning_tokens: None,
            cost_usd: Some(0.25),
            session_cost_usd: Some(1.5),
            cost_partial: false,
            rate_limits: None,
            quota: None,
        },
    );
    app.set_pane_context_window(PaneId::MAIN, Some(9_999));

    let usage = app.registry.usage(MAIN_KEY).unwrap();
    assert_eq!((usage.tokens_in, usage.tokens_out), (30, 7));
    assert_eq!(usage.last(), Some((30, 7)));
    assert_eq!((usage.cache_read_tokens, usage.cache_write_tokens), (4, 2));
    assert_eq!(usage.own_cost_usd, 0.25);
    assert_eq!(usage.cost_usd, 1.5);
    assert_eq!(usage.context_window, Some(9_999), "the write itself lands");
    assert_eq!(
        app.panes.main().state().usage,
        usage,
        "the pane shows what the entry holds"
    );
}

// ---- the status-line payload carries the viewed pane's own figures ----

/// The payload's `quota` is the active pane's own provider report, so a
/// custom status line describes the agent being viewed rather than a fixed
/// one — a sub-agent on a rate-limited provider shows its windows.
#[test]
fn the_statusline_payload_carries_the_active_panes_quota() {
    let (mut app, key, _tmp) = app_viewing_a_sub_agent();
    app.registry.update(key, |entry| {
        entry.usage.rate_limits = Some(hrdr_agent::RateLimits {
            input_tokens: Some(hrdr_agent::RateLimitBucket {
                limit: 20_000,
                remaining: 5_000,
                reset_in_seconds: Some(600),
            }),
            ..Default::default()
        });
    });
    app.sync_panes();

    let payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
    let quota = payload["quota"].as_object().expect("a quota map");
    assert_eq!(quota.len(), 1, "{quota:?}");
    let bucket = &quota["input-tokens"];
    assert_eq!(bucket["remaining_fraction"].as_f64(), Some(0.25));
    assert_eq!(bucket["reset_in_seconds"].as_u64(), Some(600));
}

/// A provider/model switch clears the previous endpoint's quota: the report
/// belongs to the endpoint that answered, so an OpenAI/Codex pane must not
/// keep emitting the Anthropic account it just left.
#[test]
fn an_identity_switch_clears_the_previous_endpoints_quota() {
    let (mut app, key, _tmp) = app_viewing_a_sub_agent();
    app.registry.update(key, |entry| {
        entry.usage.rate_limits = Some(hrdr_agent::RateLimits {
            input_tokens: Some(hrdr_agent::RateLimitBucket {
                limit: 20_000,
                remaining: 5_000,
                reset_in_seconds: Some(600),
            }),
            ..Default::default()
        });
        entry.usage.quota = Some(std::sync::Arc::new(hrdr_app::QuotaReport {
            source: hrdr_app::UsageSource::ResponseHeaders,
            received_at: 0,
            tier: Some("plus".to_string()),
            pools: vec![hrdr_app::QuotaPool {
                id: "codex".to_string(),
                label: None,
                description: None,
                url: None,
                state: Some(hrdr_app::QuotaPoolState::Available),
                meters: vec![hrdr_app::QuotaMeter {
                    id: "primary".to_string(),
                    used_pct: Some(25.0),
                    ..Default::default()
                }],
            }],
        }));
    });
    app.sync_panes();
    let payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
    assert!(
        payload.get("quota").is_some(),
        "the pane starts on a reporting endpoint: {payload}"
    );

    app.on_turn_msg(TurnMsg::Identity(
        PaneId(key),
        "local://switched".parse().unwrap(),
        None,
        Some(1_000),
        None,
    ));

    assert_eq!(
        app.registry.usage(key).unwrap().rate_limits,
        None,
        "the registry drops the old endpoint's report"
    );
    assert_eq!(
        app.panes.active_pane().state().usage.rate_limits,
        None,
        "and so does the pane the status line is built from"
    );
    assert_eq!(
        app.registry.usage(key).unwrap().quota,
        None,
        "the registry drops the old account's plan windows"
    );
    assert_eq!(
        app.panes.active_pane().state().usage.quota,
        None,
        "and so does the pane"
    );
    let payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
    assert!(
        payload.get("quota").is_none(),
        "a switched pane reports no quota until its new endpoint does: {payload}"
    );
}

/// When several panes on one provider were refused, its `/usage` card takes
/// the newest refusal, whichever pane met it — not the last pane walked; and
/// the agents' `agent_usage` cache follows the cards.
#[test]
fn a_providers_card_takes_its_newest_refusal_whichever_pane_met_it() {
    let refusal = |limit: &str, received_at: u64| {
        Some(std::sync::Arc::new(hrdr_app::QuotaReport {
            source: hrdr_app::UsageSource::TooManyRequests,
            received_at,
            tier: None,
            pools: vec![hrdr_app::QuotaPool {
                id: limit.to_string(),
                label: None,
                description: None,
                url: None,
                state: Some(hrdr_app::QuotaPoolState::Exhausted),
                meters: vec![hrdr_app::QuotaMeter {
                    id: limit.to_string(),
                    used_pct: Some(100.0),
                    ..Default::default()
                }],
            }],
        }))
    };
    let metered_go = || hrdr_app::ProviderUsageSnapshot {
        provider: "go".to_string(),
        auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
        billing: hrdr_app::ProviderBilling::Metered,
        weekly: hrdr_app::PeriodTotals::default(),
        monthly: hrdr_app::PeriodTotals::default(),
        source: hrdr_app::UsageSource::None,
        fetched_at: None,
        error: None,
        today_cost_usd: None,
        console_url: None,
        usage_route: None,
    };
    let card_pools = |app: &App| -> Vec<String> {
        match &app.provider_usage_for("go").expect("a go card").billing {
            hrdr_app::ProviderBilling::Subscription { pools, .. } => {
                pools.iter().map(|p| p.id.clone()).collect()
            }
            other => panic!("a refusal card: {other:?}"),
        }
    };
    // The sub-agent is the focused pane; the main one is walked after it.
    for (main_at, sub_at, newest) in [(100, 200, "5_hour"), (200, 100, "weekly")] {
        let (mut app, key, _tmp) = app_viewing_a_sub_agent();
        app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
            entry.provider = Some("go".to_string());
            entry.usage.quota = refusal("weekly", main_at);
        });
        app.registry.update(key, |entry| {
            entry.provider = Some("go".to_string());
            entry.usage.quota = refusal("5_hour", sub_at);
        });
        app.sync_panes();
        app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![metered_go()]));
        assert_eq!(
            card_pools(&app),
            [newest],
            "main at {main_at}, sub at {sub_at}"
        );
    }

    // The agents' `agent_usage` cache follows the cards: a landed refresh
    // stores them with when they were collected, and a refusal between
    // refreshes replaces them without moving that time.
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    assert_eq!(app.provider_usage_cache.load(), None, "nothing collected");
    app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![metered_go()]));
    let stored = app
        .provider_usage_cache
        .load()
        .expect("the refresh reached the cache");
    assert_eq!(stored.cards, app.provider_usage);
    let report = refusal("5_hour", stored.collected_at + 60);
    app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.provider = Some("go".to_string());
        entry.usage.quota = report.clone();
    });
    app.apply_event(AgentEvent::Quota(report));
    assert_eq!(card_pools(&app), ["5_hour"]);
    let updated = app.provider_usage_cache.load().expect("still cached");
    assert_eq!(
        updated.cards, app.provider_usage,
        "the refusal reached the cache"
    );
    assert_ne!(updated.cards, stored.cards);
    assert_eq!(updated.collected_at, stored.collected_at);
}

/// A pane whose endpoint reported no quota leaves `quota` out of the
/// document entirely: an empty map would read as every window spent.
#[test]
fn the_statusline_payload_has_no_quota_without_a_provider_report() {
    let (app, _key, _tmp) = app_viewing_a_sub_agent();
    assert_eq!(app.panes.active_pane().state().usage.rate_limits, None);

    let payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
    assert!(payload.get("quota").is_none(), "{payload}");
    assert_eq!(payload["product"], "hrdr", "the document was still built");
}

/// A refused switch completion carries what the agent stayed on and the chrome
/// is put back on it — the proof that `SwitchCompletion::stayed_on` is read
/// when the refusal happens.
#[tokio::test]
async fn a_refused_switch_completion_puts_the_chrome_back_on_stayed_on() {
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    app.adoption_switch = Some(11);
    app.state_mut().model = "zen://kimi-k2".parse().unwrap();
    app.state_mut().base_url = "https://saved.example/v1".into();
    app.state_mut().usage.context_window = Some(999);
    app.registry.update(hrdr_agent::MAIN_KEY, |e| {
        e.model = "kimi-k2".into();
        e.provider = Some("zen".into());
        e.base_url = "https://saved.example/v1".into();
    });
    let stayed_on = hrdr_app::AgentIdentity {
        model: "local://stayed-model".parse().unwrap(),
        base_url: "http://127.0.0.1:9/v1".into(),
        context_window: Some(1234),
    };
    app.on_turn_msg(TurnMsg::SwitchComplete(
        PaneId::MAIN,
        11,
        hrdr_app::SwitchCompletion {
            succeeded: false,
            usage_emitted: false,
            history_changed: false,
            stayed_on: Some(stayed_on),
        },
    ));

    assert_eq!(
        app.state().model.to_string(),
        "local://stayed-model",
        "the chrome was not put back on the identity the agent stayed on"
    );
    assert_eq!(app.state().base_url, "http://127.0.0.1:9/v1");
    assert_eq!(app.state().usage.context_window, Some(1234));
    let entry = app.registry.with(|v| {
        v.iter()
            .find(|e| e.key == hrdr_agent::MAIN_KEY)
            .map(|e| (e.model.clone(), e.provider.clone(), e.base_url.clone()))
    });
    assert_eq!(
        entry,
        Some((
            "stayed-model".to_string(),
            Some("local".to_string()),
            "http://127.0.0.1:9/v1".to_string()
        )),
        "the registry entry was not put back either"
    );
    assert!(app.adoption_switch.is_none(), "the switch settled");
}

#[tokio::test]
async fn switch_compaction_autosave_reads_the_authoritative_agent_history() {
    // A completion autosave runs under the XDG roots; hold them shared against a sibling's root.
    let _env = super::e2e::shared_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let compacted = {
        let mut agent = app.agent.lock().await;
        let mut compacted = agent.messages_owned();
        let mut summary = compacted[0].clone();
        summary.content = Some("compacted history".to_string());
        summary.origin =
            hrdr_agent::MessageOrigin::Summary(hrdr_agent::CompactionReason::ModelSwitch);
        compacted.push(summary);
        agent.set_messages(compacted.clone());
        compacted
    };
    assert_ne!(app.state().messages.len(), compacted.len());

    app.on_turn_msg(TurnMsg::Identity(
        PaneId::MAIN,
        "local://after-switch".parse().unwrap(),
        None,
        Some(1_000),
        Some(hrdr_agent::CompactionReport {
            reason: hrdr_agent::CompactionReason::ModelSwitch,
            before: 10,
            after: 2,
            context_after: 44,
            prompt_tokens: 30,
            cached_prompt_tokens: None,
            output_tokens: 7,
            cost_usd: None,
            stage: hrdr_agent::ShrinkStage::Full,
            attempts: 1,
        }),
    ));
    app.on_turn_msg(TurnMsg::SwitchComplete(
        PaneId::MAIN,
        0,
        hrdr_app::SwitchCompletion {
            succeeded: true,
            usage_emitted: false,
            history_changed: true,
            stayed_on: None,
        },
    ));
    assert_eq!(app.state().messages.len(), compacted.len());
    assert_eq!(
        app.state().messages[1].content.as_deref(),
        Some("compacted history")
    );
}

// ---- EventSender: bounded, coalescing UI event sink ----

use super::{
    AgentEvent,
    EventSender,
    TurnMsg,
};
use tokio::sync::mpsc;

/// Canonical, order-preserving fold of an event stream: adjacent streaming
/// deltas of the same kind (and, for tool output, the same call id) merge
/// into one concatenated token; every other event is an opaque marker. Two
/// streams with equal canonical forms render identically (each delta is a
/// `push_str`), so this is the yardstick for "coalescing lost nothing".
fn canon(evs: &[AgentEvent]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ev in evs {
        let (tag, text): (String, Option<&str>) = match ev {
            AgentEvent::Text(t) => ("T".to_string(), Some(t)),
            AgentEvent::Reasoning(t) => ("R".to_string(), Some(t)),
            AgentEvent::ToolOutput { id, chunk } => (format!("O:{id}"), Some(chunk)),
            AgentEvent::ToolStart { id, .. } => (format!("start:{id}"), None),
            AgentEvent::ToolEnd { id, ok, .. } => (format!("end:{id}:{ok}"), None),
            other => (format!("{other:?}"), None),
        };
        match text {
            // A same-kind delta right behind us: fold into it.
            Some(t)
                if out
                    .last()
                    .is_some_and(|p| p.starts_with(&format!("{tag}="))) =>
            {
                out.last_mut().unwrap().push_str(t);
            }
            Some(t) => out.push(format!("{tag}={t}")),
            None => out.push(tag),
        }
    }
    out
}

fn text(s: &str) -> AgentEvent {
    AgentEvent::Text(s.to_string())
}
fn reasoning(s: &str) -> AgentEvent {
    AgentEvent::Reasoning(s.to_string())
}
fn tool_out(id: &str, s: &str) -> AgentEvent {
    AgentEvent::ToolOutput {
        id: id.to_string(),
        chunk: s.to_string(),
    }
}

/// A fast producer streaming into a sink whose consumer isn't draining must
/// never let the channel exceed its capacity — the whole point of bounding.
/// Control events (tool start/end) interleaved with the flood must still be
/// retained (in the sink's backlog), never dropped.
#[tokio::test]
async fn event_sender_never_exceeds_channel_capacity() {
    const CAP: usize = 4;
    let (tx, mut rx) = mpsc::channel::<TurnMsg>(CAP);
    let mut sender = EventSender::new(tx);

    // 5000 events, no consumer draining. The channel must stay <= CAP the
    // whole time; the overflow lives in the coalescing backlog.
    for i in 0..5000u32 {
        if i % 500 == 0 {
            sender.send(AgentEvent::ToolStart {
                id: i.to_string(),
                name: "x".to_string(),
                args: String::new(),
            });
        } else {
            sender.send(text("tok "));
        }
        assert!(
            rx.len() <= CAP,
            "channel held {} items, over cap {CAP}",
            rx.len()
        );
    }

    // Nothing was lost: drain everything (channel + flushed backlog) and
    // confirm every ToolStart survived.
    tokio::spawn(async move { sender.drain().await });
    let mut starts = 0;
    while let Some(TurnMsg::Event(ev)) = rx.recv().await {
        if matches!(ev.event(), AgentEvent::ToolStart { .. }) {
            starts += 1;
        }
    }
    assert_eq!(starts, 10, "a ToolStart was dropped under backpressure");
}

/// Coalescing must be invisible: the drained stream, folded canonically,
/// must equal the input folded canonically — same content, same order —
/// while actually reducing the message count (proving it engaged).
#[tokio::test]
async fn event_sender_coalescing_preserves_content_and_order() {
    let input = vec![
        text("Hello, "),
        text("world"),
        reasoning("think"),
        reasoning("ing"),
        AgentEvent::ToolStart {
            id: "1".to_string(),
            name: "sh".to_string(),
            args: String::new(),
        },
        tool_out("1", "aa"),
        tool_out("1", "bb"),
        AgentEvent::ToolEnd {
            id: "1".to_string(),
            name: "sh".to_string(),
            result: "done".to_string(),
            ok: true,
        },
        // A different tool id must NOT coalesce with the previous output.
        tool_out("2", "zz"),
        text("bye"),
    ];

    // A tiny channel forces the backlog to build, so coalescing engages.
    let (tx, mut rx) = mpsc::channel::<TurnMsg>(2);
    let mut sender = EventSender::new(tx);
    for ev in &input {
        sender.send(ev.clone());
    }
    tokio::spawn(async move { sender.drain().await });

    let mut got = Vec::new();
    while let Some(TurnMsg::Event(ev)) = rx.recv().await {
        got.push(ev.into_event());
    }

    assert_eq!(
        canon(&got),
        canon(&input),
        "coalesced stream renders differently than the original"
    );
    assert!(
        got.len() < input.len(),
        "coalescing did not engage (got {} vs input {})",
        got.len(),
        input.len()
    );
}

/// Shutdown while a producer is blocked on capacity must not deadlock: once
/// the receiver is dropped, `drain` (which awaits `send`) must return
/// promptly with the backlog abandoned, not hang forever.
#[tokio::test]
async fn event_sender_drain_does_not_deadlock_after_receiver_drop() {
    let (tx, rx) = mpsc::channel::<TurnMsg>(1);
    let mut sender = EventSender::new(tx);

    // Fill the channel and pile more into the backlog.
    sender.send(text("a")); // -> channel
    sender.send(text("b")); // -> backlog (channel full)
    sender.send(AgentEvent::ToolEnd {
        id: "1".to_string(),
        name: "sh".to_string(),
        result: String::new(),
        ok: true,
    }); // -> backlog

    // "Shutdown": the render loop is gone.
    drop(rx);

    // drain must observe the closed channel and return, not block.
    tokio::time::timeout(std::time::Duration::from_secs(2), sender.drain())
        .await
        .expect("drain deadlocked after the receiver was dropped");
}

#[tokio::test]
async fn session_snapshot_tracks_turn_in_progress_and_active_background_tasks() {
    // Mid-turn saves run under the XDG roots; hold them shared against a sibling's root.
    let _env = super::e2e::shared_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();

    // Populate background tasks: one running command, one running task, one done, one cancelled.
    {
        let mut tasks = app.background_tasks.lock().unwrap();
        tasks.push(hrdr_tools::BackgroundTask {
            id: 11,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Watch,
            label: "ci build".to_string(),
            log: "building…\nmake: *** [all] Error 1\n".to_string(),
            done: false,
            cancelled: false,
            ..Default::default()
        });
        tasks.push(hrdr_tools::BackgroundTask {
            id: 12,
            kind: hrdr_tools::BackgroundKind::Task,
            label: "reviewer".to_string(),
            done: false,
            cancelled: false,
            ..Default::default()
        });
        tasks.push(hrdr_tools::BackgroundTask {
            id: 13,
            kind: hrdr_tools::BackgroundKind::Task,
            label: "already done".to_string(),
            done: true,
            cancelled: false,
            ..Default::default()
        });
        tasks.push(hrdr_tools::BackgroundTask {
            id: 14,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "cancelled call".to_string(),
            done: false,
            cancelled: true,
            ..Default::default()
        });
    }

    // Busy state: simulate an active main turn and persist mid-turn.
    app.turn_handle = Some(tokio::spawn(async {}));
    let msgs = vec![hrdr_agent::Message::user("hello")];
    app.persist_mid_turn(&msgs);
    assert!(app.state().turn_in_progress);
    assert_eq!(
        app.state().active_background_tasks,
        vec![
            hrdr_agent::PersistedBackgroundTask {
                id: 11,
                kind: "command".to_string(),
                label: "ci build".to_string(),
                command_type: Some("watch".to_string()),
                last_log: Some("make: *** [all] Error 1".to_string()),
                repeat: None,
            },
            hrdr_agent::PersistedBackgroundTask {
                id: 12,
                kind: "task".to_string(),
                label: "reviewer".to_string(),
                command_type: None,
                last_log: None,
                repeat: None,
            },
        ]
    );

    // A run the loaded session already carries survives the save: adopting the
    // session hands its list to the registry, and this process has spawned none.
    let loaded = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 3,
        label: "loaded run".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::parse("subagents/loaded").unwrap(),
        transcript_stem: "002-loaded".to_string(),
        ..Default::default()
    };
    // Same stem as the run spawned below, in a different dir: it is a
    // different run, so the two must not be folded into one.
    let loaded_twin = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 4,
        label: "reviewer".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::parse("subagents/loaded").unwrap(),
        transcript_stem: "000-reviewer".to_string(),
        ..Default::default()
    };
    app.state_mut().subagent_runs = vec![loaded.clone(), loaded_twin.clone()];
    app.registry
        .set_subagent_runs(vec![loaded.clone(), loaded_twin.clone()]);
    app.persist_mid_turn(&msgs);
    assert_eq!(
        app.state().subagent_runs,
        vec![loaded.clone(), loaded_twin.clone()],
        "a run read back from the session file is not dropped by the next save"
    );

    // A run spawned after the load lands in the session beside it.
    let spawned = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 1,
        label: "reviewer".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::parse("subagents/spawned").unwrap(),
        transcript_stem: "000-reviewer".to_string(),
        ..Default::default()
    };
    app.registry.record_subagent_run(spawned.clone());
    app.persist_mid_turn(&msgs);
    assert_eq!(
        app.state().subagent_runs,
        vec![loaded.clone(), loaded_twin.clone(), spawned],
        "the registry's run is folded in, the loaded ones kept, and the same \
             stem in another dir is not mistaken for the same run"
    );

    // A clear that was waiting for the agent drops the run recorded meanwhile,
    // and the next save drops it from the session too.
    app.agent
        .try_lock()
        .expect("no turn holds the agent")
        .clear();
    app.persist_mid_turn(&msgs);
    assert_eq!(app.state().subagent_runs, vec![loaded, loaded_twin]);

    // Idle state: clear the turn handle and mark background tasks done, then autosave.
    if let Some(handle) = app.turn_handle.take() {
        let _ = handle.await;
    }
    {
        let mut tasks = app.background_tasks.lock().unwrap();
        for t in tasks.iter_mut() {
            t.done = true;
        }
    }
    app.autosave();
    app.await_saves().await.expect("autosave should succeed");
    assert!(!app.state().turn_in_progress);
    assert!(app.state().active_background_tasks.is_empty());
}

/// The quit path's save really writes the clean-shutdown marker to the file:
/// a resume must not report the background work that exit stopped as lost to
/// a crash. Asserts the file read back from disk, not just the in-memory flag.
#[tokio::test]
async fn graceful_exit_writes_the_clean_shutdown_marker_to_disk() {
    // Keep the private XDG root installed between `save_on_graceful_exit` and `session_file_path`.
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    {
        let mut tasks = app.background_tasks.lock().unwrap();
        tasks.push(hrdr_tools::BackgroundTask {
            id: 21,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Watch,
            label: "ci build".to_string(),
            log: "make: *** [all] Error 1\n".to_string(),
            ..Default::default()
        });
    }
    let msgs = vec![hrdr_agent::Message::user("watch ci")];
    app.persist_mid_turn(&msgs);
    app.await_saves()
        .await
        .expect("mid-turn save should succeed");
    assert!(
        !app.state().clean_shutdown,
        "a live session is not shut down"
    );
    assert_eq!(app.state().active_background_tasks.len(), 1);

    // A run recorded this process must survive the graceful save: only the
    // ordinary save folds the pointer list into the session.
    app.registry
        .record_subagent_run(hrdr_agent::PersistedSubagentRun {
            label: "review the diff".to_string(),
            transcript_dir: hrdr_agent::SessionRelativePath::parse("subagents/x").unwrap(),
            transcript_stem: "003-review".to_string(),
            ..Default::default()
        });

    app.save_on_graceful_exit()
        .await
        .expect("graceful exit save should succeed");
    assert!(app.exit_save_errors.is_empty());

    assert!(app.state().clean_shutdown);
    assert!(app.state().active_background_tasks.is_empty());
    assert!(
        app.background_tasks.lock().unwrap().is_empty(),
        "the exit aborted the background work before recording the shutdown"
    );
    let id = app.state().id.clone().expect("the session was saved");
    let path = hrdr_app::session_file_path(&app.current_cwd(), &id);
    let on_disk = hrdr_app::Session::load_path(&path, app.unix_style_paths())
        .expect("the graceful save is readable on disk right after save_on_graceful_exit");
    assert!(on_disk.state.clean_shutdown, "the marker is in the file");
    assert!(on_disk.state.active_background_tasks.is_empty());
    assert!(
        on_disk
            .state
            .subagent_runs
            .iter()
            .any(|run| run.transcript_stem == "003-review"),
        "the graceful save still folds this process's sub-agent pointers: {:?}",
        on_disk.state.subagent_runs
    );

    // A resume of that file reports nothing: nothing was lost.
    let restored = on_disk.state.restored();
    assert!(
        !restored
            .transcript
            .iter()
            .any(|e| matches!(e.kind, EntryKind::Notice(_))),
        "{:?}",
        restored.transcript
    );
    assert!(
        restored
            .messages
            .iter()
            .all(|m| m.origin != hrdr_agent::MessageOrigin::Nudge)
    );
}

/// A running repeating watch as the shell tool registers it, and the signal that
/// stops it.
fn repeating_watch_row(
    id: u64,
) -> (
    hrdr_tools::BackgroundTask,
    std::sync::Arc<tokio::sync::Notify>,
) {
    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
    let row = hrdr_tools::BackgroundTask {
        id,
        kind: hrdr_tools::BackgroundKind::Command,
        command_type: hrdr_tools::ShellCommandType::Watch,
        label: "watch: mail listen".to_string(),
        repeat: Some(hrdr_tools::RepeatSpec::Command(
            "mail listen --box main".to_string(),
        )),
        cancel_notify: Some(std::sync::Arc::clone(&cancel)),
        ..Default::default()
    };
    (row, cancel)
}

/// What the model of the session in `path` is told when it is resumed.
fn told_on_resume(path: &std::path::Path) -> Vec<String> {
    hrdr_app::Session::load_path(path, true)
        .expect("the session is on disk")
        .state
        .restored()
        .messages
        .into_iter()
        .filter(|m| m.origin == hrdr_agent::MessageOrigin::Nudge)
        .filter_map(|m| m.content)
        .collect()
}

#[tokio::test]
async fn a_repeating_watch_stopped_by_a_clean_exit_is_reported_on_resume() {
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let (watch, _cancel) = repeating_watch_row(21);
    app.background_tasks.lock().unwrap().push(watch);
    app.persist_mid_turn(&[hrdr_agent::Message::user("listen for messages")]);
    app.save_on_graceful_exit()
        .await
        .expect("graceful exit save should succeed");

    assert!(app.background_tasks.lock().unwrap().is_empty());
    let id = app.state().id.clone().expect("the session was saved");
    let told = told_on_resume(&hrdr_app::session_file_path(&app.current_cwd(), &id));
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].contains("not listening in this session")
            && told[0].contains("`mail listen --box main`"),
        "{told:?}"
    );
}

/// Its events would wake the session switched to, which knows nothing of it.
#[tokio::test]
async fn switching_sessions_stops_the_repeating_watches_of_the_one_left() {
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let (watch, cancel) = repeating_watch_row(21);
    app.background_tasks.lock().unwrap().extend([
        watch,
        hrdr_tools::BackgroundTask {
            id: 22,
            kind: hrdr_tools::BackgroundKind::WatchRun { watch: 21 },
            done: true,
            result: Some("a message for the session left".to_string()),
            ..Default::default()
        },
        hrdr_tools::BackgroundTask {
            id: 23,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "shell: cargo build".to_string(),
            ..Default::default()
        },
    ]);
    app.persist_mid_turn(&[hrdr_agent::Message::user("listen for messages")]);
    app.await_saves().await.expect("the session is saved");
    let left = app.state().id.clone().expect("the session was saved");

    let stopped = cancel.notified();
    tokio::pin!(stopped);
    stopped.as_mut().enable();
    let next = hrdr_app::SessionState {
        messages: vec![hrdr_agent::Message::user("another conversation")],
        ..Default::default()
    };
    app.adopt_state_inner(next, Some("next".to_string()), false, None);

    tokio::time::timeout(std::time::Duration::from_secs(5), stopped)
        .await
        .expect("the watch is told to stop");
    let ids: Vec<u64> = app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, [23], "other work is not touched");
    let told = told_on_resume(&hrdr_app::session_file_path(&app.current_cwd(), &left));
    assert!(
        told.iter()
            .any(|t| t.contains("not listening in this session")),
        "{told:?}"
    );
}

/// While the aborted turn still holds the agent, `Agent::clear` waits, and a
/// report left in the registry would open a turn on the emptied session.
#[tokio::test]
async fn clearing_stops_repeating_watches_while_the_agent_is_still_held() {
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let (watch, _cancel) = repeating_watch_row(21);
    app.background_tasks.lock().unwrap().extend([
        watch,
        hrdr_tools::BackgroundTask {
            id: 22,
            kind: hrdr_tools::BackgroundKind::WatchRun { watch: 21 },
            done: true,
            result: Some("a message for the old conversation".to_string()),
            ..Default::default()
        },
    ]);
    app.persist_mid_turn(&[hrdr_agent::Message::user("listen for messages")]);
    app.await_saves().await.expect("the session is saved");
    let left = app.state().id.clone().expect("the session was saved");

    let agent = app.agent.clone();
    let held = agent.lock().await;
    app.clear_all();
    assert!(
        app.background_tasks.lock().unwrap().is_empty(),
        "the watch and its report do not wait for the agent"
    );
    app.maybe_deliver_background();
    assert!(!app.running(), "nothing opens a turn on the new session");
    drop(held);

    let told = told_on_resume(&hrdr_app::session_file_path(&app.current_cwd(), &left));
    assert!(
        told.iter()
            .any(|t| t.contains("not listening in this session")),
        "{told:?}"
    );
}

#[tokio::test]
async fn await_saves_returns_ok_when_queued_saves_succeed() {
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    app.persist_mid_turn(&[hrdr_agent::Message::user("first snapshot")]);
    app.persist_mid_turn(&[hrdr_agent::Message::user("second snapshot")]);

    app.await_saves()
        .await
        .expect("all queued saves should succeed");

    assert!(!app.save_in_flight);
    assert!(app.pending_save.is_none());
    assert!(app.session_save_error.is_none());

    let id = app.state().id.clone().expect("session id was assigned");
    let path = hrdr_app::session_file_path(&app.current_cwd(), &id);
    let on_disk = hrdr_app::Session::load_path(&path, app.unix_style_paths())
        .expect("the saved session is immediately readable after await_saves");
    assert_eq!(
        on_disk
            .state
            .messages
            .last()
            .and_then(|m| m.content.as_deref()),
        Some("second snapshot")
    );
}

#[tokio::test]
async fn await_saves_surfaces_errors_when_queued_saves_fail() {
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let cwd = app.current_cwd();
    let id = "unwritable-save-target";
    app.state_mut().id = Some(id.into());
    let path = hrdr_app::session_file_path(&cwd, id);
    std::fs::create_dir_all(&path).unwrap();

    app.persist_mid_turn(&[hrdr_agent::Message::user("first attempt")]);
    assert!(app.save_in_flight);
    app.persist_mid_turn(&[hrdr_agent::Message::user("second attempt")]);
    assert!(app.pending_save.is_some());

    let errors = app
        .await_saves()
        .await
        .expect_err("failed queued saves must be surfaced");
    assert_eq!(
        errors.len(),
        2,
        "both the in-flight and promoted pending save failed: {errors:?}"
    );
    assert!(!app.save_in_flight);
    assert!(app.pending_save.is_none());
    assert!(app.session_save_error.is_some());
}

#[tokio::test]
async fn graceful_exit_reports_a_failed_clean_shutdown_marker_write() {
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let msgs = vec![hrdr_agent::Message::user("save before failure")];
    app.persist_mid_turn(&msgs);
    app.await_saves()
        .await
        .expect("initial save should succeed");

    let id = app.state().id.clone().expect("session id was assigned");
    let path = hrdr_app::session_file_path(&app.current_cwd(), &id);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir_all(&path).unwrap();

    let errors = app
        .save_on_graceful_exit()
        .await
        .expect_err("graceful exit must report failed marker write");
    assert_eq!(app.exit_save_errors, errors);
    assert!(
        errors
            .iter()
            .any(|err| err.contains("clean-shutdown marker")),
        "expected clean-shutdown marker failure in {errors:?}"
    );
}

/// `/clear` starts a new session, whose sub-agent dir is new and holds none
/// of the old session's runs. Neither the registry's copy of the old runs nor
/// the session's may survive into it.
#[tokio::test]
async fn clear_drops_the_subagent_runs_from_the_registry_and_the_session() {
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 1,
        label: "sub-task".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::parse("subagents/old").unwrap(),
        transcript_stem: "000-sub-task".to_string(),
        ..Default::default()
    };
    app.registry.record_subagent_run(run.clone());
    app.state_mut().subagent_runs = vec![run];

    app.clear_all();

    assert!(
        app.registry.subagent_runs().is_empty(),
        "the session just left spawned no run of the new one"
    );
    assert!(
        app.state().subagent_runs.is_empty(),
        "and its pointers are not written into the new session either"
    );
}

/// `/resume` adoption replaces the registry's run list with the adopted
/// session's: the pointers of the session just left name a different dir and
/// its own `000-` stems, so merging them into the adopted file would save
/// runs that session never had.
#[tokio::test]
async fn adopting_a_session_replaces_the_registrys_subagent_runs() {
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let run = |dir: &str, stem: &str, spawn_bg_id: u64| hrdr_agent::PersistedSubagentRun {
        spawn_bg_id,
        label: stem.to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::parse(dir).unwrap(),
        transcript_stem: stem.to_string(),
        ..Default::default()
    };
    let outgoing = run("subagents/left", "000-left", 1);
    app.registry.record_subagent_run(outgoing.clone());
    app.state_mut().subagent_runs = vec![outgoing];

    let adopted = run("subagents/adopted", "000-adopted", 2);
    let state = hrdr_app::SessionState {
        // The session's own identity wins on adoption; matching it here keeps
        // the provider switch (a different concern) out of this test.
        model: app.state().model.clone(),
        messages: vec![hrdr_agent::Message::user("resumed")],
        subagent_runs: vec![adopted.clone()],
        ..Default::default()
    };
    app.adopt_state_inner(state, None, false, None);

    assert_eq!(
        app.registry.subagent_runs(),
        vec![adopted.clone()],
        "only the adopted session's runs are in the registry"
    );
    assert_eq!(
        app.state().subagent_runs,
        vec![adopted],
        "and the adopted session's own list is what a save would write"
    );
}

/// A resume seeds the session's spend counters — the total and the floor
/// mark — before the adopted session's transcript attaches, so the first
/// `cost` line it writes counts on from its own total, never from the
/// session it replaced.
#[tokio::test]
async fn a_resumed_sessions_first_cost_line_counts_on_from_its_own_total() {
    let _data_home = super::e2e::isolated_data_home();
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    // The session being left spent more, part of it on an unpriced model.
    app.registry.seed_session_spend(2.0, true);
    let state = hrdr_app::SessionState {
        model: app.state().model.clone(),
        usage: hrdr_agent::AgentUsage {
            cost_usd: 0.25,
            ..Default::default()
        },
        ..Default::default()
    };
    app.adopt_state_inner(state, Some("resumed-cost".to_string()), false, None);

    // One priced call, accounted the way `Agent::account_usage` does it.
    let total = {
        let agent = app.agent.lock().await;
        let total = agent.session_cost() + 0.5;
        agent.set_session_cost(total);
        total
    };
    app.registry.record(
        hrdr_agent::MAIN_KEY,
        &hrdr_agent::AgentEvent::Usage {
            prompt_tokens: 100,
            completion_tokens: 10,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: Some(0.5),
            session_cost_usd: Some(total),
            cost_partial: false,
            rate_limits: None,
            quota: None,
        },
    );

    let jsonl = hrdr_app::session_transcript_path(&app.current_cwd(), "resumed-cost");
    assert_eq!(
        hrdr_app::read_transcript_tail(&jsonl, 0).unwrap().cost,
        Some(hrdr_agent::TranscriptCost::from_usd(0.75, false)),
        "the adopted session's total plus the call, and not a floor"
    );
}

/// Resuming a session seeds its id counter above every id the file
/// carries — here a dead background task's, the highest of all kinds — and
/// the next save writes the counter back, so ids never repeat across a
/// resume.
#[tokio::test]
async fn a_resumed_session_mints_ids_above_every_persisted_id() {
    let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
    let state = hrdr_app::SessionState {
        model: app.state().model.clone(),
        messages: vec![hrdr_agent::Message::user("resumed")],
        last_id: 20,
        subagent_runs: vec![hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 35,
            ..Default::default()
        }],
        active_background_tasks: vec![hrdr_agent::PersistedBackgroundTask {
            id: 3_000,
            kind: "command".to_string(),
            label: "ci".to_string(),
            command_type: None,
            last_log: None,
            repeat: None,
        }],
        ..Default::default()
    };
    app.adopt_state_inner(state, None, false, None);

    let next = app.registry.next_id();
    assert!(
        next > 3_000,
        "the next id is above every persisted one, not a reuse of an old one: {next}"
    );
    app.clear_turn_in_progress();
    assert_eq!(
        app.state().last_id,
        next,
        "the counter's high-water mark is what the next save writes"
    );
}

/// Todos mint from the session's counter, which a resume seeds above every
/// persisted id, so a new one never takes an id the file already gave to
/// something else; a background row minted after the todo shares that counter
/// and never takes the todo's id.
#[tokio::test]
async fn after_a_resume_a_new_todo_shares_no_id_with_anything_on_record() {
    let (mut app, _key, tmp) = app_viewing_a_sub_agent();
    // Ids of every kind from one session's counter, each list's own highest
    // below the file's highest (a background command's), so minting from
    // any one list would reuse an id on record.
    let state = hrdr_app::SessionState {
        model: app.state().model.clone(),
        messages: vec![hrdr_agent::Message::user("resumed")],
        todos: vec![hrdr_tools::TodoItem {
            content: "carry on".to_string(),
            id: 5,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        }],
        subagent_runs: vec![hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 8,
            ..Default::default()
        }],
        active_background_tasks: vec![hrdr_agent::PersistedBackgroundTask {
            id: 10,
            kind: "command".to_string(),
            label: "ci".to_string(),
            command_type: None,
            last_log: None,
            repeat: None,
        }],
        ..Default::default()
    };
    app.adopt_state_inner(state, None, false, None);

    // The main agent's own lists, minting from the session's counter as its
    // tools do (`Agent::new` points the agent's context at its registry's).
    let todos = app.with_agent(|a| a.todos()).expect("the agent is free");
    let ctx = hrdr_tools::ToolContext {
        ids: app.registry.ids(),
        todos,
        ..hrdr_tools::ToolContext::new(tmp.path())
    };
    use hrdr_tools::Tool;
    hrdr_tools::TodoCreateTool
        .execute(
            serde_json::json!({"items": [
                {"content": "carry on", "status": "in_progress"},
                {"content": "a new step", "status": "pending"}
            ]}),
            &ctx,
        )
        .await
        .expect("the todo call lands");

    let todo_ids: Vec<u64> = ctx.todos.lock().unwrap().iter().map(|t| t.id).collect();
    assert_eq!(todo_ids[0], 5, "the resumed todo keeps its id");
    assert!(
        todo_ids[1] > 10,
        "a new todo mints above every persisted id: {todo_ids:?}"
    );
    // The next background row mints from the same counter, so it takes the id
    // after the new todo's rather than the todo's own.
    let background = app.registry.next_id();
    assert_ne!(
        background, todo_ids[1],
        "a background id and the new todo's name different things: {todo_ids:?}"
    );
}

/// **A cancel reply is worded for what the cancel actually did.** The TUI
/// built this choice inline and nothing pinned it, so the difference
/// between a stopped process, a result the cancel took away, and an output
/// the model had already read could drift unnoticed.
#[test]
fn a_cancel_reply_says_what_the_cancel_actually_did() {
    let (message, note) = super::cancel_reply(
        Some(hrdr_tools::CancelOutcome::Cancelled(
            hrdr_tools::CancelledBackground {
                kind: hrdr_tools::BackgroundKind::Command,
                finished_on_its_own: true,
            },
        )),
        7,
        "cargo test",
    );
    assert_eq!(
        message,
        "background command #7 had already finished — its output was discarded, not delivered",
        "a result the cancel took is described as discarded, not as a stopped process"
    );
    assert_eq!(
        note.as_deref(),
        Some(
            "I ran `cargo test` in the shell; it had already finished by the time I \
                 cancelled it, so its output was discarded instead of reaching you."
        ),
        "the model is told its output never arrives"
    );

    let (message, note) = super::cancel_reply(
        Some(hrdr_tools::CancelOutcome::Cancelled(
            hrdr_tools::CancelledBackground {
                kind: hrdr_tools::BackgroundKind::Command,
                finished_on_its_own: false,
            },
        )),
        7,
        "cargo test",
    );
    assert_eq!(message, "cancelled background command #7");
    assert_eq!(
        note.as_deref(),
        Some("I ran `cargo test` in the shell but cancelled it before it finished."),
        "a stopped command is described as stopped"
    );

    let (message, note) = super::cancel_reply(
        Some(hrdr_tools::CancelOutcome::AlreadyFinished(
            hrdr_tools::FinishedBackground {
                kind: hrdr_tools::BackgroundKind::Command,
                cancelled: false,
            },
        )),
        7,
        "cargo test",
    );
    assert_eq!(
        message,
        "background command #7 had already finished — its output was already delivered"
    );
    assert_eq!(note, None, "the delivery stands, so no note belongs there");

    let (message, note) = super::cancel_reply(None, 7, "cargo test");
    assert_eq!(
        message, "cancelled background command #7",
        "a pruned row is still the cancel the user asked for"
    );
    assert!(note.is_some(), "and the model is told it did not finish");
}

/// A new session opens with a welcome that says how to get a provider and a
/// model: `/login` and `/model` are named beside the keys, in both editors.
#[test]
fn the_welcome_text_names_login_and_model() {
    let _data_home = super::e2e::isolated_data_home();
    let tmp = tempfile::tempdir().unwrap();
    for vim_mode in [false, true] {
        let config = AgentConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            vim_mode,
            auto_resume: false, // never pick up the developer's real sessions
            ..Default::default()
        };
        let app = App::new(config, ui, "logo").unwrap();
        let welcome = app
            .state()
            .transcript
            .iter()
            .find_map(|e| match &e.kind {
                EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .expect("a welcome notice opens the session");
        for named in ["/login", "/model", "/help", "/exit"] {
            assert!(
                welcome.contains(named),
                "vim_mode={vim_mode}: {named} not named in {welcome}"
            );
        }
    }
}

// ---- transcript scrollback caps after backfill and on restored runs ----

/// Backfilling older history re-applies the scrollback cap: the prepended
/// entries cannot hold the whole durable transcript in memory. The newest
/// entries survive, in order: the newest backfill entries ahead of the tail
/// that was already there.
#[test]
fn backfilling_older_history_keeps_the_transcript_bounded_and_newest() {
    let tmp = tempfile::tempdir().unwrap();
    let config = AgentConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        scrollback: 10,
        ..Default::default()
    };
    let mut app = App::new(config, ui, "logo").unwrap();
    app.state_mut().id = Some("sess".to_string());
    let tail: Vec<Entry> = (0..4)
        .map(|i| Entry::assistant(format!("tail {i:02}")))
        .collect();
    app.panes.main_mut().replace_transcript(tail);
    let older: Vec<Entry> = (0..100)
        .map(|i| Entry::user(format!("older {i:02}")))
        .collect();
    let generation = app.transcript_backfill_generation;
    app.on_turn_msg(super::TurnMsg::TranscriptBackfill {
        generation,
        session_id: "sess".to_string(),
        older_entries: older,
    });
    let texts: Vec<String> = app
        .transcript()
        .iter()
        .map(|e| match &e.kind {
            EntryKind::User(s) | EntryKind::Assistant(s) => s.clone(),
            other => panic!("unexpected entry {other:?}"),
        })
        .collect();
    let mut expected: Vec<String> = (94..100).map(|i| format!("older {i:02}")).collect();
    expected.extend((0..4).map(|i| format!("tail {i:02}")));
    assert_eq!(texts, expected, "the cap keeps the newest entries in order");
    assert!(
        app.transcript().capacity() <= 64,
        "the drained storage is released, not retained: capacity {}",
        app.transcript().capacity()
    );
}

/// A sub-agent run restored from a saved session has its saved history capped
/// at the scrollback setting before it is retained, so neither the registry's
/// restored copy nor the pane showing it holds the whole saved transcript.
#[test]
fn restored_sub_agent_history_is_capped_at_the_scrollback_setting() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().display().to_string();
    let config = AgentConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        scrollback: 10,
        ..Default::default()
    };
    let mut app = App::new(config, ui, "logo").unwrap();
    app.state_mut().cwd = cwd.clone();
    app.state_mut().id = Some("sess-restored".to_string());
    let session_dir = app.sessions.cwd_dir(&app.session_file_cwd());
    let dir = session_dir.join("subagents/restored");
    std::fs::create_dir_all(&dir).unwrap();
    let mut jsonl = String::new();
    for i in 0..30 {
        jsonl.push_str(&format!(
            "{{\"t\":\"steered\",\"text\":\"prompt {i:02}\"}}\n\
             {{\"t\":\"text\",\"chunk\":\"reply {i:02}\"}}\n"
        ));
    }
    std::fs::write(dir.join("000-restored.jsonl"), jsonl).unwrap();
    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 1,
        label: "restored".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::parse("subagents/restored").unwrap(),
        transcript_stem: "000-restored".to_string(),
        ..Default::default()
    };
    app.state_mut().subagent_runs = vec![run];
    app.restore_subagent_rows();
    let stored = app.registry.with(|entries| {
        entries
            .iter()
            .find_map(|e| e.restored.as_ref().map(|r| r.history.len()))
    });
    assert_eq!(
        stored,
        Some(10),
        "the registry's restored history is capped"
    );
    app.sync_panes();
    let pane = app
        .panes
        .subs()
        .iter()
        .find(|p| !p.id.is_main())
        .expect("a restored sub-agent pane");
    let texts: Vec<String> = pane
        .transcript()
        .iter()
        .map(|e| match &e.kind {
            EntryKind::User(s) | EntryKind::Assistant(s) => s.clone(),
            other => panic!("unexpected entry {other:?}"),
        })
        .collect();
    let mut expected: Vec<String> = (0..5)
        .flat_map(|i| {
            [
                format!("prompt {:02}", i + 25),
                format!("reply {:02}", i + 25),
            ]
        })
        .collect();
    assert_eq!(texts.len(), 10, "the pane holds the newest window");
    expected.truncate(10);
    assert_eq!(texts, expected, "newest entries survive in order");
}

/// A backfill that stays under the scrollback cap shifts a pending click-scroll
/// pin by the prepended entries so it still pulls the same block into view.
#[test]
fn backfilling_under_the_cap_shifts_a_pending_click_pin() {
    let tmp = tempfile::tempdir().unwrap();
    let config = AgentConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new(config, ui, "logo").unwrap();
    app.state_mut().id = Some("sess".to_string());
    let tail: Vec<Entry> = (0..4)
        .map(|i| Entry::assistant(format!("tail {i:02}")))
        .collect();
    app.panes.main_mut().replace_transcript(tail);
    app.pending_scroll_entry = Some(crate::ui::ChunkTarget::Entry(2));
    app.pending_scroll_row = Some(3);
    let generation = app.transcript_backfill_generation;
    app.on_turn_msg(super::TurnMsg::TranscriptBackfill {
        generation,
        session_id: "sess".to_string(),
        older_entries: (0..10)
            .map(|i| Entry::user(format!("older {i:02}")))
            .collect(),
    });
    assert_eq!(app.transcript().len(), 14, "ten prepended ahead of four");
    assert_eq!(
        app.pending_scroll_entry,
        Some(crate::ui::ChunkTarget::Entry(12)),
        "the pin follows its block by the ten prepended entries"
    );
    assert_eq!(app.pending_scroll_row, Some(3), "the row pin stays put");
    assert!(
        app.skip_scroll_growth_pin,
        "the backfill still suppresses one frame's growth compensation"
    );
}

/// A sub-agent pane evicting entries shifts every index after them, so the
/// active pane's index-keyed click pins are cleared instead of being consumed
/// against the shifted transcript.
#[test]
fn sub_agent_pane_eviction_clears_index_keyed_pins() {
    let (mut app, key, _tmp) = app_viewing_a_sub_agent();
    app.panes.set_scrollback(2);
    app.pending_scroll_entry = Some(crate::ui::ChunkTarget::Entry(0));
    app.pending_scroll_row = Some(1);
    let pane = app.panes.pane_mut(PaneId(key)).expect("sub-agent pane");
    pane.append_transcript(Entry::assistant("zero"));
    pane.append_transcript(Entry::assistant("one"));
    app.sync_panes();
    assert_eq!(
        app.pending_scroll_entry,
        Some(crate::ui::ChunkTarget::Entry(0)),
        "appending within the cap leaves the pin alone"
    );

    app.panes
        .pane_mut(PaneId(key))
        .expect("sub-agent pane")
        .append_transcript(Entry::assistant("two"));
    app.sync_panes();
    assert!(
        app.pending_scroll_entry.is_none(),
        "evicting an entry clears the shifted click pin"
    );
    assert!(app.pending_scroll_row.is_none(), "and its row");

    // A sub-agent pane's own eviction still leaves a report to drain.
    app.panes
        .pane_mut(PaneId(key))
        .expect("sub-agent pane")
        .append_transcript(Entry::assistant("three"));
    assert_eq!(
        app.panes.take_transcript_evictions(),
        vec![PaneId(key)],
        "a sub-agent pane still reports its own eviction"
    );
}

/// The main pane's prune clears its index-keyed view state at prune time
/// (`App::prune_scrollback`), so it leaves no pending eviction report behind: a
/// click pin set after the prune, before the next draw's sync, must survive
/// rather than be dropped as stale.
#[test]
fn main_pane_prune_leaves_no_pending_eviction_to_drop_a_fresh_pin() {
    let tmp = tempfile::tempdir().unwrap();
    let config = AgentConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        scrollback: 5,
        ..Default::default()
    };
    let mut app = App::new(config, ui, "logo").unwrap();
    app.panes.main_mut().replace_transcript(
        (0..8)
            .map(|i| Entry::assistant(format!("entry {i}")))
            .collect(),
    );
    app.prune_scrollback();
    assert_eq!(app.transcript().len(), 5, "the main prune evicted entries");
    // The click lands after the prune, against the post-prune indices.
    app.pending_scroll_entry = Some(crate::ui::ChunkTarget::Entry(2));
    app.pending_scroll_row = Some(1);
    app.sync_panes();
    assert_eq!(
        app.pending_scroll_entry,
        Some(crate::ui::ChunkTarget::Entry(2)),
        "the main pane's prune left no pending eviction report to drop the fresh pin"
    );
    assert_eq!(app.pending_scroll_row, Some(1));
    assert!(
        app.panes.take_transcript_evictions().is_empty(),
        "the main pane reports no eviction for the frontend to drain"
    );
}
