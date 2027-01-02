//! The state a settled run saves, and the agent rebuilt from it.

use super::*;

use crate::delegation::{
    JailDirs,
    Reload,
};
use hrdr_llm::media::{
    Attachment,
    MediaType,
};

/// A run whose state cannot be written says so on its transcript, and still
/// delivers its report.
#[tokio::test]
async fn a_run_whose_state_cannot_be_saved_says_so() {
    use hrdr_tools::Tool;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let ts = ts_dir.path().to_path_buf();
    // While the run's request is in flight its transcript exists: put a
    // directory where its state file goes.
    let server = MockServer::start_with_body_hook(
        vec![MockResp::Sse(vec![
            text_chunk("c1", "sub work done"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ])],
        move |_, _| {
            for entry in std::fs::read_dir(&ts).unwrap().flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    let _ = std::fs::create_dir(path.with_extension("json"));
                }
            }
        },
    )
    .await;
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    let args = json!({"prompt": "do the sub task", "description": "probe"});

    tool.execute(args, &ctx).await.unwrap();
    let result = await_background(&tool, &ctx).await;

    assert!(
        result.contains("sub work done"),
        "delivered result: {result}"
    );
    let (_path, events) = read_events(ts_dir.path());
    assert!(
        events.iter().any(|e| matches!(
            e,
            transcript_log::Record::Notice { msg } if msg.contains("could not be saved")
        )),
        "the failed save is on the transcript: {events:?}"
    );
}

/// Credentials the parent holds, which no saved file may carry.
const SECRET_KEY: &str = "sentinel-api-key-do-not-save";
const SECRET_HEADER: &str = "sentinel-header-value-do-not-save";

/// The project's instructions when a run is spawned, and after it was saved.
const RULE_AT_SPAWN: &str = "project-rule-at-spawn";
const RULE_AFTER_SAVE: &str = "project-rule-after-save";

/// The persona of the profiled runs.
const PERSONA: &str = "You check things.";

/// A parent on a configured provider with a key, a header and prompt caching on,
/// so the cache split shows in what an Anthropic request says.
fn parent_cfg(base_url: &str, cwd: &std::path::Path) -> AgentConfig {
    let mut cfg = test_cfg(base_url.to_string(), cwd);
    let headers = [("x-test-auth".to_string(), SECRET_HEADER.to_string())];
    cfg.model = "mock://test-model".parse().unwrap();
    cfg.api_key = Some(SECRET_KEY.to_string());
    cfg.headers = headers.to_vec();
    cfg.prompt_cache = Some("on".to_string());
    cfg.providers.insert(
        "mock".to_string(),
        crate::ProviderConfig {
            base_url: base_url.to_string(),
            api_key: Some(SECRET_KEY.to_string()),
            headers: headers.into_iter().collect(),
            ..Default::default()
        },
    );
    cfg
}

/// What kind of run a test spawns.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Plain,
    Profiled,
    Jailed,
}

/// A run that has settled: its parent's config, the live sub-agent and what was
/// recorded and saved of it.
pub(super) struct SettledRun {
    cfg: AgentConfig,
    pub(super) agent: crate::AgentHandle,
    /// The registry the run is in, its key there, and what cancels it.
    pub(super) live: crate::AgentRegistry,
    pub(super) key: u64,
    pub(super) bg_handles: crate::delegation::BgHandles,
    pub(super) ctx: hrdr_tools::ToolContext,
    pub(super) record: crate::PersistedSubagentRun,
    session_dir: std::path::PathBuf,
    /// The headers and body of every request so far.
    pub(super) requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    _server: MockServer,
    cwd: tempfile::TempDir,
    _ts_dir: tempfile::TempDir,
}

impl SettledRun {
    /// Spawn one read-only sub-agent that reads a file and reports, leaving
    /// `later` queued for the requests after it.
    pub(super) async fn spawn(kind: Kind, later: Vec<MockResp>) -> Self {
        use hrdr_tools::Tool;
        let mut responses = vec![
            MockResp::Sse(vec![
                tool_start_chunk("t1", "call_1", "read"),
                tool_args_chunk("t1", r#"{"path":"note.txt"}"#),
                tool_calls_stop_chunk("t1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c1", "sub work done"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
        ];
        responses.extend(later);
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = requests.clone();
        let server = MockServer::start_with_request_hook(responses, move |_, headers, body| {
            captured
                .lock()
                .unwrap()
                .push((headers.to_string(), body.to_string()));
        })
        .await;
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("note.txt"), "a note").unwrap();
        std::fs::write(cwd.path().join("AGENTS.md"), RULE_AT_SPAWN).unwrap();
        let ts_dir = tempfile::tempdir().unwrap();
        let cfg = parent_cfg(&server.base_url(), cwd.path());

        let mut base = crate::subagent_base_config(&cfg);
        base.read_only = true;
        let runtime =
            super::new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
        let live = crate::AgentRegistry::new();
        let profile = crate::SubagentProfile {
            name: "checker".to_string(),
            prompt: Some(PERSONA.to_string()),
            read_only: Some(true),
            sandbox: (kind == Kind::Jailed).then_some(hrdr_tools::SandboxMode::Jail),
            temperature: Some(0.3),
            effort: Some("high".to_string()),
            max_steps: Some(7),
            ..Default::default()
        };
        let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
            test_child_dir(ts_dir.path()),
        ))));
        let bg_handles = crate::delegation::BgHandles::default();
        let tool = SubagentTool::new(
            base,
            runtime,
            vec![profile],
            bg_handles.clone(),
            std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            cell,
            live.clone(),
        );
        let ctx = hrdr_tools::ToolContext::new(cwd.path());
        let mut args = json!({"prompt": "read the note", "description": "probe", "cwd": "."});
        if kind != Kind::Plain {
            args["agent"] = json!("checker");
        }
        tool.execute(args, &ctx).await.unwrap();
        let result = await_background(&tool, &ctx).await;
        assert!(result.contains("sub work done"), "{result}");

        // Loaded again if it has been unloaded already; held from here, it
        // stays.
        let key = live.with(|v| v[0].key);
        let (agent, _) = live.handle(key).expect("the run's agent loads");
        let record = live.subagent_runs().remove(0);
        let session_dir = ts_dir.path().parent().unwrap().to_path_buf();
        SettledRun {
            cfg,
            agent,
            live,
            key,
            bg_handles,
            ctx,
            record,
            session_dir,
            requests,
            _server: server,
            cwd,
            _ts_dir: ts_dir,
        }
    }

    pub(super) fn saved_path(&self) -> std::path::PathBuf {
        self.record
            .resolve_transcript(&self.session_dir)
            .expect("the settled run wrote its state")
    }

    pub(super) fn load(&self) -> crate::Session {
        crate::Session::load_path(&self.saved_path(), self.record.unix_style_paths).unwrap()
    }

    /// Write the state file from the live agent, as the run's next settle does.
    fn save(&self, agent: &crate::Agent) {
        crate::Session::new(agent.run_state().persisted())
            .save_to_path(&self.saved_path(), self.record.unix_style_paths)
            .unwrap();
    }

    /// Move the run to another model with a window of its own, and save it.
    async fn switch_model(&self) {
        let mut agent = self.agent.lock().await;
        agent
            .set_model_ref("mock://other-model".parse().unwrap())
            .unwrap();
        agent.set_context_window(Some(12_345));
        self.save(&agent);
    }

    /// The run's agent again, from its record and `saved`, under a new parent.
    fn reload(&self, saved: &crate::Session, from: Reload) -> crate::Agent {
        let parent = crate::Agent::new(self.cfg.clone()).unwrap();
        let rebuilt = parent
            .rebuild_run(&self.cfg, &self.record, saved, &self.session_dir, from)
            .expect("the run reloads");
        parent.ready_run(rebuilt, saved, self.record.spawn_bg_id)
    }
}

/// Add a turn holding what only some wire formats replay: an attachment, a
/// signed thinking block and a reasoning item.
pub(super) fn add_rich_turn(agent: &mut crate::Agent) {
    let mut asked = ChatMessage::user("see this");
    asked.attachments = vec![
        Attachment::new(
            b"\x89PNG\r\n\x1a\n\0\0\0\0".to_vec(),
            MediaType::Png,
            "shot.png",
        )
        .unwrap(),
    ];
    let mut answered = ChatMessage::assistant("seen");
    answered.anthropic_thinking_blocks =
        vec![json!({"type": "thinking", "thinking": "weighing", "signature": "sig-kept"})];
    answered.responses_reasoning_items = vec![
        json!({"type": "reasoning", "id": "rs_kept", "encrypted_content": "opaque", "summary": []}),
    ];
    let history = std::sync::Arc::make_mut(&mut agent.messages);
    history.push(asked);
    history.push(answered);
}

/// The request a run reloaded in its process sends next is the one the run it
/// was saved from sends, headers and all: on every wire format, for a plain, a
/// profiled and a jailed run and after a `/model`, although the project's
/// instructions changed in between.
#[tokio::test]
async fn a_reloaded_run_sends_the_same_next_request() {
    for backend in [
        hrdr_llm::Backend::OpenAi,
        hrdr_llm::Backend::Anthropic,
        hrdr_llm::Backend::Responses,
    ] {
        // `seeded` adds a turn of what only some formats replay; without it the
        // reload reads the file a real settle wrote.
        for (kind, switched, seeded) in [
            (Kind::Plain, false, false),
            (Kind::Plain, false, true),
            (Kind::Profiled, false, true),
            (Kind::Profiled, true, true),
            (Kind::Jailed, false, true),
        ] {
            let case = format!("{backend:?} {kind:?} switched={switched} seeded={seeded}");
            let run = SettledRun::spawn(
                kind,
                vec![
                    native_summary_response(backend),
                    native_summary_response(backend),
                ],
            )
            .await;
            let file = std::fs::read_to_string(run.saved_path()).unwrap();
            assert!(file.contains("\"run\":"), "{case}: {file}");
            assert!(!file.contains(SECRET_KEY), "{case}: the key was saved");
            assert!(
                !file.contains(SECRET_HEADER),
                "{case}: the header was saved"
            );
            if switched {
                run.switch_model().await;
            }
            let (jail_dirs, window) = {
                let mut agent = run.agent.lock().await;
                if seeded {
                    add_rich_turn(&mut agent);
                    run.save(&agent);
                }
                (JailDirs::of_for_test(&agent), agent.context_window())
            };
            std::fs::write(run.cwd.path().join("AGENTS.md"), RULE_AFTER_SAVE).unwrap();

            let mut reloaded = run.reload(&run.load(), Reload::SameProcess { jail_dirs });
            assert_eq!(reloaded.context_window(), window, "{case}");
            reloaded.client.set_backend_for_test(backend);
            {
                let mut agent = run.agent.lock().await;
                assert_eq!(reloaded.isolated_dirs, agent.isolated_dirs, "{case}");
                assert_eq!(reloaded.ctx.output_dir, agent.ctx.output_dir, "{case}");
                assert_eq!(
                    format!("{:?}", reloaded.ctx.sandbox),
                    format!("{:?}", agent.ctx.sandbox),
                    "{case}"
                );
                agent.client.set_backend_for_test(backend);
                agent.run_input("and again", |_| {}).await.unwrap();
            }
            reloaded.run_input("and again", |_| {}).await.unwrap();

            let requests = run.requests.lock().unwrap();
            assert_eq!(requests.len(), 4, "{case}");
            let (live_headers, live) = &requests[2];
            let (headers, after_reload) = &requests[3];
            assert_eq!(after_reload, live, "{case}");
            // Nothing has to be left out: no header differs from one send of a
            // request to the next.
            assert_eq!(headers, live_headers, "{case}");
            assert!(
                headers.contains(SECRET_KEY) && headers.contains(SECRET_HEADER),
                "{case}: the credentials come from the config again"
            );
            assert_eq!(live.contains(RULE_AT_SPAWN), kind != Kind::Jailed, "{case}");
            assert!(!after_reload.contains(RULE_AFTER_SAVE), "{case}");
            if seeded {
                assert!(after_reload.contains("iVBORw0KGgo"), "{case}: attachment");
                match backend {
                    hrdr_llm::Backend::Anthropic => {
                        assert!(after_reload.contains("sig-kept"), "{case}")
                    }
                    hrdr_llm::Backend::Responses => {
                        assert!(after_reload.contains("rs_kept"), "{case}")
                    }
                    hrdr_llm::Backend::OpenAi => {}
                }
            }
            if switched {
                assert!(after_reload.contains("other-model"), "{case}");
                assert_eq!(window, Some(12_345), "{case}");
            }
        }
    }
}

/// A reload in the same process refuses what would not send the run's next
/// request: a jailed run without its folders, or another sandbox mode.
#[tokio::test]
async fn a_same_process_reload_refuses_a_run_it_cannot_continue() {
    let jailed = SettledRun::spawn(Kind::Jailed, Vec::new()).await;
    let parent = crate::Agent::new(jailed.cfg.clone()).unwrap();
    let refused = parent
        .rebuild_run(
            &jailed.cfg,
            &jailed.record,
            &jailed.load(),
            &jailed.session_dir,
            Reload::SameProcess { jail_dirs: None },
        )
        .err()
        .expect("a jailed run needs its folders");
    assert!(refused.contains("private folders"), "{refused}");

    let mut plain = SettledRun::spawn(Kind::Plain, Vec::new()).await;
    plain.cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    plain.cfg.session_sandbox = hrdr_tools::SandboxMode::Jail;
    plain.cfg.sandbox_flag = Some(hrdr_tools::SandboxMode::Jail);
    let parent = crate::Agent::new(plain.cfg.clone()).unwrap();
    let refused = parent
        .rebuild_run(
            &plain.cfg,
            &plain.record,
            &plain.load(),
            &plain.session_dir,
            Reload::SameProcess { jail_dirs: None },
        )
        .err()
        .expect("the mode changed");
    assert!(refused.contains("spawned in sandbox"), "{refused}");
}

/// A resume under a stricter sandbox builds the prompt for what the run may do
/// now: a jailed one holds none of the project's instructions, and keeps the
/// run's persona and settings.
#[tokio::test]
async fn a_run_resumed_under_a_jail_flag_gets_a_jailed_prompt() {
    let mut run = SettledRun::spawn(Kind::Profiled, Vec::new()).await;
    let saved = run.load();
    let saved_prompt = saved.state.messages[0].content.clone().unwrap();
    assert!(saved_prompt.contains(RULE_AT_SPAWN), "{saved_prompt}");
    run.cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    run.cfg.session_sandbox = hrdr_tools::SandboxMode::Jail;
    run.cfg.sandbox_flag = Some(hrdr_tools::SandboxMode::Jail);

    let resumed = run.reload(&saved, Reload::NewProcess);

    assert_eq!(resumed.sandbox_policy().mode, hrdr_tools::SandboxMode::Jail);
    let prompt = resumed.system_prompt().unwrap();
    assert!(!prompt.contains(RULE_AT_SPAWN), "{prompt}");
    assert!(prompt.contains(PERSONA), "{prompt}");
    assert_eq!(resumed.max_steps, 7);
    assert_eq!(resumed.client.effort(), Some("high"));
    assert_eq!(resumed.messages.len(), saved.state.messages.len());
}

/// A resume in a new process takes the window the model has now, or the saved
/// one where nothing says, and shows the model the run is on.
#[tokio::test]
async fn a_resume_after_a_model_switch_is_on_the_switched_model() {
    let mut run = SettledRun::spawn(Kind::Plain, Vec::new()).await;
    run.switch_model().await;
    let saved = run.load();

    let resumed = run.reload(&saved, Reload::NewProcess);
    assert_eq!(resumed.context_window(), Some(12_345));

    run.cfg.providers.get_mut("mock").unwrap().context_window = Some(50_000);
    let resumed = run.reload(&saved, Reload::NewProcess);
    assert_eq!(resumed.context_window(), Some(50_000));

    let parent = crate::Agent::new(run.cfg.clone()).unwrap();
    parent
        .restore_subagent_run(&run.cfg, &run.record, &saved, None, &run.session_dir)
        .unwrap()
        .expect("the run is registered");
    let header = parent.ctx.background_tasks.lock().unwrap()[0].log.clone();
    assert!(header.contains("other-model"), "{header}");
}

/// A state file written before runs saved their settings still rebuilds, on
/// what the run's record says.
#[tokio::test]
async fn a_state_saved_without_run_settings_still_reloads() {
    let run = SettledRun::spawn(Kind::Plain, Vec::new()).await;
    let path = run.saved_path();
    let mut file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(file.as_object_mut().unwrap().remove("run").is_some());
    std::fs::write(&path, file.to_string()).unwrap();

    let saved = run.load();
    assert!(saved.state.run.is_none());
    let reloaded = run.reload(&saved, Reload::NewProcess);

    assert_eq!(reloaded.model_ref(), &run.record.model);
    assert_eq!(reloaded.messages.len(), saved.state.messages.len());
}

/// A run's settings with one missing do not load as zeroes and empty ids.
#[test]
fn run_settings_with_a_field_missing_do_not_load() {
    assert!(serde_json::from_str::<crate::RunState>("{}").is_err());
}

/// A resume refuses a run that finished longer ago than it is kept; a reload
/// within the process does not.
#[tokio::test]
async fn a_reload_takes_a_run_past_the_retention_window() {
    let mut run = SettledRun::spawn(Kind::Plain, Vec::new()).await;
    let saved = run.load();
    run.record.finished_at = Some(std::time::UNIX_EPOCH);
    let parent = crate::Agent::new(run.cfg.clone()).unwrap();

    let refused = parent
        .restore_subagent_run(&run.cfg, &run.record, &saved, None, &run.session_dir)
        .unwrap_err();

    assert!(refused.contains("retention window"), "{refused}");
    run.reload(&saved, Reload::SameProcess { jail_dirs: None });
}

/// A resume refuses a run whose transcript was compressed; a reload within the
/// process does not.
#[tokio::test]
async fn a_reload_takes_a_run_with_a_compressed_transcript() {
    let run = SettledRun::spawn(Kind::Plain, Vec::new()).await;
    let saved = run.load();
    std::fs::write(run.saved_path().with_extension("jsonl.zst"), b"").unwrap();
    let parent = crate::Agent::new(run.cfg.clone()).unwrap();

    let refused = parent
        .restore_subagent_run(&run.cfg, &run.record, &saved, None, &run.session_dir)
        .unwrap_err();

    assert!(refused.contains("compressed"), "{refused}");
    run.reload(&saved, Reload::SameProcess { jail_dirs: None });
}

/// Everything the state file holds of an agent's settings comes back onto the
/// agent it is restored to.
#[tokio::test]
async fn an_agents_run_state_survives_the_file() {
    let cwd = tempfile::tempdir().unwrap();
    let cfg = parent_cfg("http://127.0.0.1:1/v1", cwd.path());
    let mut agent = crate::Agent::new(cfg.clone()).unwrap();
    agent.max_steps = 9;
    agent.agent_prompt = Some("You check things.".to_string());
    agent.set_effort(Some("low".to_string()));
    agent.unsupported_params = vec![hrdr_llm::UnsupportedParam::PromptCacheKey];
    agent.client.set_prompt_cache_key(None);
    agent.client.set_params(hrdr_llm::RequestParams {
        max_tokens: Some(1_234),
        top_p: Some(0.8),
        seed: Some(5),
        stop: vec!["END".to_string()],
        include_usage: false,
    });
    agent.ctx.todos.lock().unwrap().push(hrdr_tools::TodoItem {
        content: "task".into(),
        id: 0,
        status: "pending".into(),
        evidence: None,
        waits_on: None,
    });
    *agent.ctx.goal.lock().unwrap() = Some(hrdr_tools::Goal {
        content: "a goal".into(),
        status: hrdr_tools::GoalStatus::Paused,
    });
    agent.set_acp_session_binding(Some(crate::PersistedAcpSession {
        provider: "agy".into(),
        session_id: "sess-remote-1".into(),
        reported_cost: Default::default(),
    }));
    agent.set_context_window(Some(7_000));
    let before = agent.run_state();
    let path = cwd.path().join("000-probe.json");
    crate::Session::new(before.clone())
        .save_to_path(&path, true)
        .unwrap();

    let mut restored = crate::Agent::new(cfg).unwrap();
    restored.restore_run(
        &crate::Session::load_path(&path, true).unwrap().state,
        &Reload::SameProcess { jail_dirs: None },
    );
    let after = restored.run_state();

    assert_eq!(after.run, before.run);
    assert_eq!(after.goal, before.goal);
    assert_eq!(restored.context_window(), Some(7_000));
    assert_eq!(after.acp_session, before.acp_session);
    assert_eq!(after.todos.len(), 1);
    assert_eq!(after.todos[0].content, "task");
    assert_eq!(restored.unsupported_params, agent.unsupported_params);
    assert_eq!(restored.client.prompt_cache_key(), None);
}
