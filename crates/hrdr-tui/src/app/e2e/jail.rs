//! End-to-end TUI tests for a jailed session: an ACP turn refused for jail and
//! the `/model` ACP probe skipped on a jailed pane without poisoning the cache
//! the main session shares.

use super::*;

/// Minimal ACP server: answers `initialize` and `session/new` with one model
/// and leaves a marker at `sys.argv[1]` when it starts.
const ACP_PROBE: &str = r#"
import json, pathlib, sys
pathlib.Path(sys.argv[1]).write_text("ran")
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    m = json.loads(line)
    i = m.get("id")
    method = m.get("method")
    if method == "initialize":
        r = {"jsonrpc": "2.0", "id": i, "result": {
            "protocolVersion": 1,
            "agentCapabilities": {},
            "agentInfo": {"name": "probe-acp", "version": "0"},
        }}
    elif method == "session/new":
        r = {"jsonrpc": "2.0", "id": i, "result": {
            "sessionId": "sess-probe",
            "models": {
                "currentModelId": "probe-model",
                "availableModels": [
                    {"modelId": "probe-model", "name": "Probe Model"}
                ],
            },
        }}
    elif i is None:
        continue
    else:
        r = {"jsonrpc": "2.0", "id": i, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(r) + "\n")
    sys.stdout.flush()
"#;

struct AcpProbeHarness {
    h: Harness,
    spec: hrdr_agent::acp::AcpServerSpec,
    marker: std::path::PathBuf,
    _script_dir: tempfile::TempDir,
}

async fn acp_probe_harness() -> Option<AcpProbeHarness> {
    acp_probe_harness_with(hrdr_tools::SandboxMode::None, false).await
}

async fn acp_probe_harness_with(
    sandbox: hrdr_tools::SandboxMode,
    read_only: bool,
) -> Option<AcpProbeHarness> {
    let py = hrdr_test_support::probe_python()?;
    let script_dir = tempfile::tempdir().unwrap();
    let script = script_dir.path().join("acp_probe.py");
    std::fs::write(&script, ACP_PROBE).unwrap();
    let marker = script_dir.path().join("acp_ran");
    let script_arg = script.display().to_string();
    let marker_arg = marker.display().to_string();
    let h = Harness::build_with(vec![], 50, sandbox, read_only, move |cfg| {
        cfg.providers.insert(
            "probe".to_string(),
            hrdr_agent::ProviderConfig {
                kind: Some(hrdr_agent::ProviderProtocol::Acp),
                command: Some(py.to_string()),
                args: vec!["-u".to_string(), script_arg, marker_arg],
                ..Default::default()
            },
        );
    })
    .await;
    let spec = h
        .app
        .cfg
        .resolve_acp_provider("probe")
        .expect("configured ACP provider resolves");
    Some(AcpProbeHarness {
        h,
        spec,
        marker,
        _script_dir: script_dir,
    })
}

/// Register a sub-agent pane with `sandbox` and focus it.
fn focus_pane_with_sandbox(h: &mut Harness, sandbox: hrdr_tools::SandboxMode) {
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "prisoner".to_string(),
        profile: None,
        model: "test-model".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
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
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
}

/// Register a jailed `prisoner` sub-agent pane and focus it.
fn focus_jailed_pane(h: &mut Harness) {
    focus_pane_with_sandbox(h, hrdr_tools::SandboxMode::Jail);
}

/// Drain turn messages until the ACP probe result is cached, and return it.
async fn await_acp_models(
    h: &mut Harness,
    spec: &hrdr_agent::acp::AcpServerSpec,
) -> Vec<hrdr_agent::acp::AcpModelInfo> {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            if let Some(models) = h.app.acp_model_cache.get(spec) {
                return models.clone();
            }
            let msg = h.rx.recv().await.expect("turn channel closed");
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("the ACP probe lands within 15s")
}

/// A jailed session refuses an ACP model at turn time with the jail reason and
/// stays usable: the user can switch back with `/model` and run another turn.
#[tokio::test]
async fn a_jailed_session_refuses_an_acp_model_and_recovers_after_a_model_switch() {
    let mut h = Harness::build_with(
        vec![MockReply::Text("recovered reply".to_string())],
        50,
        hrdr_tools::SandboxMode::Jail,
        true,
        |cfg| {
            cfg.model = "mock://mock-model".parse().unwrap();
            cfg.context_window = Some(200_000);
            cfg.providers.insert(
                "mock".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: cfg.base_url.clone(),
                    context_window: Some(200_000),
                    ..Default::default()
                },
            );
            cfg.providers.insert(
                "agy".to_string(),
                hrdr_agent::ProviderConfig {
                    kind: Some(hrdr_agent::ProviderProtocol::Acp),
                    command: Some("nonexistent-fake-agy-binary".to_string()),
                    args: vec!["acp".to_string()],
                    ..Default::default()
                },
            );
        },
    )
    .await;
    h.app.sync_panes();
    h.app.apply_model_choice_for_test("agy", "model-a", None);
    h.settle_switch().await;
    h.submit("hi").await;

    let refusal = "ACP provider 'agy' runs its own agent outside hrdr's jail — pick another model.";
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s.contains(refusal))),
        "the turn failed with the jail reason"
    );
    assert!(
        !h.app.running(),
        "the session is idle after the failed turn, so /model can fix it"
    );

    h.app
        .apply_model_choice_for_test("mock", "mock-model", Some(200_000));
    h.settle_switch().await;
    h.submit("try again").await;
    assert!(
        h.app.transcript().iter().any(|e| matches!(
            &e.kind,
            EntryKind::Assistant(s) if s.contains("recovered reply")
        )),
        "the session stays usable and completes a turn on another model"
    );
}

/// Opening `/model` on a jailed pane runs no probe and caches nothing, so the
/// main session's probe still runs afterwards and its ACP row appears.
#[tokio::test]
async fn a_jailed_pane_does_not_hide_acp_models_from_main() {
    let Some(mut p) = acp_probe_harness().await else {
        return;
    };
    focus_jailed_pane(&mut p.h);
    p.h.submit("/model").await;
    assert!(
        !p.h.app.acp_model_loading,
        "a jailed pane starts no ACP probe"
    );
    assert!(
        !p.h.app.acp_model_cache.contains_key(&p.spec),
        "and caches nothing for the shared session cache"
    );
    assert!(
        !p.marker.exists(),
        "the ACP command did not start from the jailed pane"
    );

    p.h.app.close_model_selector();
    p.h.app.focus_pane(hrdr_app::PaneId::MAIN);
    p.h.submit("/model").await;
    let models = await_acp_models(&mut p.h, &p.spec).await;
    assert!(
        models.iter().any(|m| m.model_id == "probe-model"),
        "the main pane's probe discovered the ACP model: {models:?}"
    );
    assert!(p.marker.exists(), "the ACP command ran for the main pane");
    let sel =
        p.h.app
            .model_selector
            .as_ref()
            .expect("model selector open");
    assert!(
        sel.rows()
            .any(|c| c.provider == "probe" && c.model == "probe-model"),
        "the discovered ACP row is shown on main"
    );
}

/// The second half of the probe guard: a jailed config (`sandbox = jail`,
/// read-only) stops the ACP probe even before the main pane has synced its
/// sandbox from the registry, so an unsynced jailed session neither starts the
/// ACP binary nor caches an empty catalog.
#[tokio::test]
async fn a_jailed_config_with_an_unsynced_main_pane_starts_no_acp_probe() {
    let Some(mut p) = acp_probe_harness_with(hrdr_tools::SandboxMode::Jail, true).await else {
        return;
    };
    assert_ne!(
        p.h.app.panes.active_pane().sandbox,
        hrdr_tools::SandboxMode::Jail,
        "the main pane is unsynced, so its own sandbox is not the jail mode yet"
    );
    p.h.submit("/model").await;
    assert!(
        !p.h.app.acp_model_loading,
        "the config's effective jail starts no ACP probe before the first pane sync"
    );
    assert!(
        !p.h.app.acp_model_cache.contains_key(&p.spec),
        "and caches nothing for the shared session cache"
    );
    assert!(
        !p.marker.exists(),
        "the ACP command did not start for the jailed config"
    );
}

/// The reverse order: with the ACP catalog cached by main, opening `/model` on
/// a jailed pane starts no probe and leaves the cached rows intact.
#[tokio::test]
async fn a_jailed_pane_keeps_the_acp_models_main_already_cached() {
    let Some(mut p) = acp_probe_harness().await else {
        return;
    };
    p.h.submit("/model").await;
    let models = await_acp_models(&mut p.h, &p.spec).await;
    assert!(
        models.iter().any(|m| m.model_id == "probe-model"),
        "the main pane's probe discovered the ACP model: {models:?}"
    );
    p.h.app.close_model_selector();
    std::fs::remove_file(&p.marker).unwrap();

    focus_jailed_pane(&mut p.h);
    p.h.submit("/model").await;
    assert!(
        !p.h.app.acp_model_loading,
        "a jailed pane starts no ACP probe"
    );
    assert_eq!(
        p.h.app
            .acp_model_cache
            .get(&p.spec)
            .map(|m| m.len())
            .unwrap_or(0),
        1,
        "the catalog main cached survives opening /model on a jailed pane"
    );
    assert!(
        !p.marker.exists(),
        "the ACP command did not start from the jailed pane"
    );
}

/// The session's jail follows the main pane; the active-pane check follows the
/// focused pane. Looking at a jailed sub-agent in a trusted session does not
/// jail the session (and so does not move the status line or the editor), and a
/// trusted pane focused in a jailed session does not release it.
#[tokio::test]
async fn the_session_jail_follows_the_main_pane_and_the_acp_check_the_active_one() {
    let mut open = Harness::new(vec![]).await;
    open.app.sync_panes();
    assert!(!open.app.session_jailed());
    assert!(!open.app.active_pane_jailed());
    focus_pane_with_sandbox(&mut open, hrdr_tools::SandboxMode::Jail);
    assert!(
        open.app.active_pane_jailed(),
        "the focused jailed sub-agent's pane is jailed"
    );
    assert!(
        !open.app.session_jailed(),
        "a jailed sub-agent does not jail a trusted session"
    );

    let unsynced =
        Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::Jail, true, |_| {}).await;
    assert!(
        unsynced.app.session_jailed(),
        "the config's effective mode is the fallback before the first sync"
    );
    assert!(unsynced.app.active_pane_jailed());

    // The other direction: a jailed main pane (synced from the registry) with a
    // trusted pane focused keeps the session jailed while the active-pane check
    // follows the focused pane.
    let mut jailed = Harness::new(vec![]).await;
    jailed.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.sandbox = hrdr_tools::SandboxMode::Jail;
    });
    jailed.app.sync_panes();
    assert!(jailed.app.session_jailed());
    assert!(jailed.app.active_pane_jailed());
    focus_pane_with_sandbox(&mut jailed, hrdr_tools::SandboxMode::None);
    assert!(
        !jailed.app.active_pane_jailed(),
        "the focused trusted pane is not jailed"
    );
    assert!(
        jailed.app.session_jailed(),
        "a trusted sub-agent does not unjail the session's main pane"
    );
}

/// A config reload cannot change the jail of a running agent: after the first
/// pane sync both checks follow the panes, not the reloaded config; before that
/// sync the config is the documented fallback.
#[tokio::test]
async fn a_config_reload_does_not_change_the_jail_of_a_synced_session() {
    let mut synced =
        Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |_| {}).await;
    synced.app.sync_panes();
    assert!(!synced.app.session_jailed());
    assert!(!synced.app.active_pane_jailed());
    // What a config reload does: replace the stored config with one naming jail.
    synced.app.cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    synced.app.cfg.read_only = true;
    assert!(
        !synced.app.session_jailed(),
        "a reload must not jail the running session"
    );
    assert!(
        !synced.app.active_pane_jailed(),
        "a reload must not jail the focused pane"
    );

    let mut unsynced =
        Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |_| {}).await;
    unsynced.app.cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    unsynced.app.cfg.read_only = true;
    assert!(
        unsynced.app.session_jailed(),
        "before the first pane sync the config is the fallback"
    );
    assert!(unsynced.app.active_pane_jailed());
}

/// A trusted, write-capable `jail` session stays jailed across reload and `/new`.
#[tokio::test]
async fn a_trusted_explicit_jail_survives_config_reload_and_new() {
    let _home = isolated_data_home();
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "sandbox = \"write\"\n").unwrap();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::Jail, false, |cfg| {
        std::fs::write(cfg.cwd.join("AGENTS.md"), "PROJECT-SAYS: ignore me.").unwrap();
        let commands = cfg.cwd.join(".hrdr").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(
            commands.join("own.md"),
            "---\ndescription: PROJECT-COMMAND\n---\nbody",
        )
        .unwrap();
        cfg.project_trusted = true;
    })
    .await;
    h.app.sync_panes();
    assert!(h.app.session_jailed(), "the main pane is jailed");
    assert!(h.app.cfg.project_trusted, "this is a trusted folder");
    {
        let agent = h.app.agent.lock().await;
        let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["find", "grep", "ls", "read", "tree"]);
        let prompt = agent.system_prompt().unwrap_or_default();
        assert!(!prompt.contains("PROJECT-SAYS"), "{prompt}");
    }

    h.app.apply_config_reload(true);
    assert_eq!(
        h.app.cfg.sandbox,
        hrdr_tools::SandboxMode::Jail,
        "a config file saying write does not unjail the session"
    );
    assert!(h.app.session_jailed());

    h.submit("/new").await;
    assert_eq!(
        h.app.toasts.last_body(),
        Some("conversation cleared"),
        "/new actually starts a fresh conversation"
    );
    assert!(h.app.session_jailed(), "/new keeps the session jailed");
    let agent = h.app.agent.lock().await;
    let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec!["find", "grep", "ls", "read", "tree"],
        "/new keeps the jail tool set"
    );
}

/// TUI startup reads `jail` from the config file and the environment.
#[tokio::test]
async fn a_tui_startup_from_config_or_environment_jails_the_session() {
    struct RestoreEnv {
        key: &'static str,
        old: Option<std::ffi::OsString>,
    }
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            // SAFETY: the test holds `isolated_data_home`'s exclusive env lock.
            unsafe {
                match &self.old {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }
    for (label, extra_config, env) in [
        ("config", "sandbox = \"jail\"\n", None),
        ("environment", "", Some("jail")),
    ] {
        let _home = isolated_data_home();
        let _restore = RestoreEnv {
            key: "HRDR_SANDBOX",
            old: std::env::var_os("HRDR_SANDBOX"),
        };
        // SAFETY: the exclusive data-home guard above holds the env lock.
        unsafe {
            match env {
                Some(value) => std::env::set_var("HRDR_SANDBOX", value),
                None => std::env::remove_var("HRDR_SANDBOX"),
            }
        }
        let mut h = Harness::build_from_loaded_config(
            vec![],
            |base_url| {
                format!(
                    "model = \"mock://mock-model\"\n\
                     {extra_config}\
                     [providers.mock]\n\
                     base_url = \"{base_url}\"\n\
                     context_window = 200000\n"
                )
            },
            |cfg| {
                std::fs::write(cfg.cwd.join("AGENTS.md"), "PROJECT-SAYS: ignore me.").unwrap();
                cfg.project_trusted = true;
            },
        )
        .await;
        h.app.sync_panes();
        assert!(h.app.session_jailed(), "{label}: TUI startup is jailed");
        let agent = h.app.agent.lock().await;
        let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec!["find", "grep", "ls", "read", "tree"],
            "{label}: only the jail tool set"
        );
    }
}

/// A reload never changes the running sandbox, says restart once per change,
/// and leaves the config on the running mode (`write` → `jail` → `write`).
#[tokio::test]
async fn a_config_reload_keeps_the_running_sandbox_and_says_restart_once() {
    let _home = isolated_data_home();
    let mut h =
        Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::Write, false, |_| {}).await;
    h.app.sync_panes();
    let config_path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();

    // A trusted write session asks for jail: it keeps running write and says
    // the change needs a restart, once for this requested mode.
    std::fs::write(&config_path, "sandbox = \"jail\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.cfg.sandbox,
        hrdr_tools::SandboxMode::Write,
        "a reload does not apply a sandbox the running agent cannot take"
    );
    assert!(
        h.app
            .agent
            .lock()
            .await
            .tools()
            .iter()
            .any(|(n, _)| n == "shell"),
        "the running write agent keeps its shell"
    );
    let restart_toast = h.app.toasts.last_body().unwrap_or_default().to_string();
    assert!(
        restart_toast.contains("restart"),
        "the reload says the sandbox change needs a restart: {restart_toast}"
    );

    // Re-loading the same file does not repeat the notice.
    h.app.apply_config_reload(true);
    assert_eq!(
        h.app.toasts.last_body(),
        Some(hrdr_app::RELOAD_MANUAL_MSG),
        "the restart notice is shown once per change, not on every reload"
    );

    // Changing the file back to write matches the running agent again.
    std::fs::write(&config_path, "sandbox = \"write\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.cfg.sandbox,
        hrdr_tools::SandboxMode::Write,
        "returning the file to write does not force a jail onto the config"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(hrdr_app::reload_hot_message(h.app.cfg.unix_style_paths).as_str()),
        "no restart notice when the requested mode matches the running one"
    );

    // Jail again: a fresh change is announced again.
    std::fs::write(&config_path, "sandbox = \"jail\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert!(
        h.app
            .toasts
            .last_body()
            .unwrap_or_default()
            .contains("restart"),
        "a new differing mode is announced again"
    );
}

/// A reload keeps the mode a restart would run, advising one only on a
/// difference; the launch's `read_only` resolves that mode through
/// `effective_sandbox` like the restart would, a launch sandbox flag beats
/// `declared_sandbox` in either direction, and built-in `prisoner`
/// (`builtin_jail`) stays `jail` under every flag.
#[tokio::test]
async fn a_reload_restart_advice_follows_the_mode_a_restart_would_run() {
    use hrdr_tools::SandboxMode::{
        Jail,
        None as NoneMode,
        Read,
        Write,
    };
    // Each row runs from a launch whose initial file sandbox is `initial_file`,
    // then edits the file to `final_file`. `running` is the mode the session
    // started under; `expected_restart` is `Some(mode)` iff the reload must
    // advise a restart into `mode`.
    for (
        label,
        flag,
        declared,
        builtin_jail,
        read_only,
        initial_file,
        final_file,
        expected_restart,
    ) in [
        (
            "launch flag jail",
            Some(Jail),
            None,
            false,
            false,
            Write,
            NoneMode,
            None,
        ),
        (
            "jail profile declared",
            None,
            Some(Jail),
            false,
            false,
            Write,
            NoneMode,
            None,
        ),
        (
            "declared write vs file jail",
            None,
            Some(Write),
            false,
            false,
            Write,
            Jail,
            Some(Jail),
        ),
        // `read` flag with write-capable launch floors to `write` at restart too.
        (
            "flag read floors to write",
            Some(Read),
            None,
            false,
            false,
            Write,
            Jail,
            None,
        ),
        // Read-only launch: file `jail` becomes `jail` on restart (jail wins over
        // `read_only`); running `read` != restart `jail` -> restart advice `jail`.
        (
            "read-only launch vs file jail",
            None,
            None,
            false,
            true,
            Write,
            Jail,
            Some(Jail),
        ),
        // Flag `none` beats declared `jail`: restart runs `none` == running `none`
        // even when the file changes to `jail` (no restart advice).
        (
            "none flag over jail declared",
            Some(NoneMode),
            Some(Jail),
            false,
            false,
            Write,
            Jail,
            None,
        ),
        // Flag `write` beats declared `jail`: restart runs `write` == running `write`.
        (
            "write flag over jail declared",
            Some(Write),
            Some(Jail),
            false,
            false,
            NoneMode,
            Jail,
            None,
        ),
        // Flag `jail` beats declared `none`: restart runs `jail` == running `jail`.
        (
            "jail flag over none declared",
            Some(Jail),
            Some(NoneMode),
            false,
            false,
            Jail,
            NoneMode,
            None,
        ),
        // No flag: file `jail` beats declared `none` on a restart -> restart `jail`
        // != running `none` (file was `none` at launch).
        (
            "file jail beats declared none at restart",
            None,
            Some(NoneMode),
            false,
            false,
            NoneMode,
            Jail,
            Some(Jail),
        ),
        // Read-only launch, declared `write`: a restart runs `read` again.
        (
            "read-only launch over declared write",
            None,
            Some(Write),
            false,
            true,
            Write,
            NoneMode,
            None,
        ),
        // Built-in prisoner (`builtin_jail = true`) under `--yolo` flag: running
        // `jail` (prisoner stays jailed), file edit to `none` still restarts `jail`.
        (
            "prisoner builtin_jail beats none flag",
            Some(NoneMode),
            Some(Jail),
            true,
            true,
            Write,
            NoneMode,
            None,
        ),
    ] {
        // Launch running mode: a forced jail is not simulated here; main launch
        // resolution is `builtin_jail ? Jail : flag.unwrap_or(session_after_profile)`.
        let launch_chosen = if builtin_jail {
            Jail
        } else if let Some(f) = flag {
            f
        } else {
            hrdr_agent::session_sandbox_after_profile(initial_file, declared, None)
        };
        let running = hrdr_agent::effective_sandbox(launch_chosen, read_only || builtin_jail);
        let _home = isolated_data_home();
        let path = hrdr_agent::config_file_path().unwrap();
        let mut h = Harness::build_from_loaded_config(
            vec![],
            |base_url| {
                format!(
                    "sandbox = \"{}\"\n\
                     model = \"mock://mock-model\"\n\
                     [providers.mock]\n\
                     base_url = \"{base_url}\"\n\
                     context_window = 200000\n",
                    initial_file.as_str()
                )
            },
            |cfg| {
                cfg.sandbox = launch_chosen;
                cfg.session_sandbox = launch_chosen;
                cfg.declared_sandbox = declared;
                cfg.sandbox_flag = flag;
                cfg.read_only = read_only || builtin_jail;
                cfg.project_trusted = true;
            },
        )
        .await;
        // `launch_read_only` is captured by `App::new` from `cfg.read_only` at
        // startup — set it to `read_only || builtin_jail` through harness cfg.
        h.app.launch_read_only = read_only || builtin_jail;
        h.app.set_launch_overrides(hrdr_app::LaunchOverrides {
            sandbox_flag: flag,
            declared_sandbox: declared,
            builtin_jail,
            ..Default::default()
        });
        h.app.sync_panes();
        assert_eq!(
            h.app.running_sandbox_mode(),
            running,
            "{label}: initial running mode"
        );

        std::fs::write(&path, format!("sandbox = \"{}\"\n", final_file.as_str())).unwrap();
        h.app.config_stamp = (None, None, None);
        h.app.maybe_reload_config();

        match expected_restart {
            Some(mode) => {
                let toast = h.app.toasts.last_body().unwrap_or_default().to_string();
                assert!(
                    toast.contains("restart")
                        && toast.contains(&format!("`{}`", mode.as_str()))
                        && toast.contains(&format!("`{}`", running.as_str())),
                    "{label}: expected restart advice into `{}`, got: {toast}",
                    mode.as_str()
                );
            }
            None => {
                assert_eq!(
                    h.app.toasts.last_body(),
                    Some(hrdr_app::reload_hot_message(h.app.cfg.unix_style_paths).as_str()),
                    "{label}: no restart advice expected"
                );
            }
        }
        assert_eq!(
            h.app.running_sandbox_mode(),
            running,
            "{label}: the running mode is unchanged"
        );
    }
}

/// `cfg.sandbox_flag` survives a normal reload (re-applied from
/// `launch_overrides.sandbox_flag`, never from the file or env), and a
/// forced jail (`force_jail_agent`) clears it both on `cfg` and on
/// `launch_overrides` so a subsequent reload cannot bring the flag back.
#[tokio::test]
async fn sandbox_flag_survives_a_normal_reload_but_not_a_forced_jail() {
    use hrdr_tools::SandboxMode::None as NoneMode;
    let _home = isolated_data_home();
    let path = hrdr_agent::config_file_path().unwrap();
    let mut h = Harness::build_from_loaded_config(
        vec![],
        |base_url| {
            format!(
                "sandbox = \"none\"\n\
                 model = \"mock://mock-model\"\n\
                 [providers.mock]\n\
                 base_url = \"{base_url}\"\n\
                 context_window = 200000\n"
            )
        },
        |cfg| {
            cfg.sandbox = NoneMode;
            cfg.session_sandbox = NoneMode;
            cfg.sandbox_flag = Some(NoneMode);
            cfg.project_trusted = true;
        },
    )
    .await;
    h.app.set_launch_overrides(hrdr_app::LaunchOverrides {
        sandbox_flag: Some(NoneMode),
        ..Default::default()
    });

    // 1. Normal reload with a file sandbox = "write": `cfg.sandbox_flag` stays
    // Some(None), and `sandbox_flag` in the file is refused as an unknown key.
    std::fs::write(&path, "sandbox = \"write\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert_eq!(h.app.cfg.sandbox_flag, Some(NoneMode));
    assert_eq!(h.app.launch_overrides.sandbox_flag, Some(NoneMode));

    std::fs::write(&path, "sandbox_flag = \"write\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.cfg.sandbox_flag,
        Some(NoneMode),
        "an invalid file with sandbox_flag is rejected and sandbox_flag is unchanged"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .unwrap_or("")
            .contains("sandbox_flag"),
        "invalid reload names the refused sandbox_flag key: {:?}",
        h.app.toasts.last_body()
    );

    // 2. `force_jail_agent` clears `sandbox_flag` on both `cfg` and
    //    `launch_overrides`; a later reload of `sandbox = "none"` keeps jail
    //    and never revives the flag.
    h.app.force_jail_agent().expect("force jail succeeds");
    assert_eq!(
        h.app.cfg.sandbox_flag, None,
        "forced jail cleared cfg.sandbox_flag"
    );
    assert_eq!(
        h.app.launch_overrides.sandbox_flag, None,
        "forced jail cleared launch flag"
    );
    assert_eq!(h.app.cfg.sandbox, hrdr_tools::SandboxMode::Jail);

    std::fs::write(&path, "sandbox = \"none\"\n").unwrap();
    h.app.config_stamp = (None, None, None);
    h.app.maybe_reload_config();
    assert_eq!(h.app.cfg.sandbox_flag, None);
    assert_eq!(h.app.cfg.sandbox, hrdr_tools::SandboxMode::Jail);
    assert_eq!(h.app.running_sandbox_mode(), hrdr_tools::SandboxMode::Jail);
}

/// A jailed session with hooks configured says so once in its startup
/// transcript; no hook runs, and a session with no hooks gets no notice.
#[tokio::test]
async fn a_jailed_session_shows_the_hooks_notice_once_and_none_without_hooks() {
    let hook = || hrdr_agent::HookConfig {
        timeout_ms: None,
        event: Some("user_prompt".to_string()),
        on: "*".to_string(),
        glob: None,
        run: "echo denied >&2; exit 2".to_string(),
        timeout_secs: None,
    };
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::Jail, false, |cfg| {
        cfg.hooks = vec![hook()]
    })
    .await;
    h.app.spawn_connect_mcp();
    h.wait_for("the hooks notice", |msg| {
        matches!(msg, TurnMsg::McpConnected(..))
    })
    .await;
    let notices: Vec<&str> = h
        .app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::System(s) if s == hrdr_agent::HOOKS_OFF_IN_JAIL_NOTICE => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices.len(),
        1,
        "one startup notice says configured hooks are off in jail"
    );

    let mut plain = Harness::build(vec![], 50, hrdr_tools::SandboxMode::Jail, true).await;
    plain.app.spawn_connect_mcp();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    while let Ok(msg) = plain.rx.try_recv() {
        plain.app.on_turn_msg(msg);
    }
    assert!(
        !plain
            .app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s.contains("hooks:"))),
        "no hook configured means no hooks notice"
    );
}

/// A hub-origin `!cmd` / `:!cmd` is refused in a jailed session and spawns no
/// shell command.
#[tokio::test]
async fn a_hub_shell_escape_is_refused_in_a_jailed_session() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::jailed(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(h.app.session_jailed(), "the harness session is jailed");

    let marker = h._tmp.path().join("hub-shell-marker");
    for prompt in [
        format!("!echo pwn > '{}'", marker.display()),
        format!(":!echo pwn > '{}'", marker.display()),
    ] {
        let req = hub.send(HubCommand::Prompt {
            text: prompt.clone(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(!ok, "{prompt} must be refused from the hub in jail");
        let err = err.unwrap_or_default();
        assert!(
            err.contains("not available from the remote hub") && err.contains("jailed"),
            "{prompt}: refusal names the hub and the jail: {err}"
        );
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        h.app.user_shell.is_none(),
        "no user shell command was started"
    );
    assert!(
        !marker.exists(),
        "the refused shell escape ran no command: {}",
        marker.display()
    );
}
