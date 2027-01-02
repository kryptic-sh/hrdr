//! The state a settled run saves, and the agent rebuilt from it.

use super::*;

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

/// A run that has settled: its parent's config, the live sub-agent and what was
/// recorded and saved of it.
struct SettledRun {
    cfg: AgentConfig,
    agent: crate::AgentHandle,
    record: crate::PersistedSubagentRun,
    session_dir: std::path::PathBuf,
    /// The headers and body of every request so far.
    requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    _server: MockServer,
    _cwd: tempfile::TempDir,
    _ts_dir: tempfile::TempDir,
}

impl SettledRun {
    /// Spawn one read-only sub-agent that reads a file and reports, leaving
    /// `later` queued for the requests after it.
    async fn spawn(profiled: bool, later: Vec<MockResp>) -> Self {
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
        let ts_dir = tempfile::tempdir().unwrap();
        let cfg = parent_cfg(&server.base_url(), cwd.path());

        let mut base = crate::subagent_base_config(&cfg);
        base.read_only = true;
        let runtime =
            super::new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
        let live = crate::AgentRegistry::new();
        let profile = crate::SubagentProfile {
            name: "checker".to_string(),
            prompt: Some("You check things.".to_string()),
            read_only: Some(true),
            temperature: Some(0.3),
            effort: Some("high".to_string()),
            max_steps: Some(7),
            ..Default::default()
        };
        let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
            test_child_dir(ts_dir.path()),
        ))));
        let tool = SubagentTool::new(
            base,
            runtime,
            vec![profile],
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            cell,
            live.clone(),
        );
        let ctx = hrdr_tools::ToolContext::new(cwd.path());
        let mut args = json!({"prompt": "read the note", "description": "probe"});
        if profiled {
            args["agent"] = json!("checker");
        }
        tool.execute(args, &ctx).await.unwrap();
        let result = await_background(&tool, &ctx).await;
        assert!(result.contains("sub work done"), "{result}");

        let agent = live
            .with(|v| v.iter().find_map(|e| e.agent.clone()))
            .expect("the run's agent is held");
        let record = live.subagent_runs().remove(0);
        let session_dir = ts_dir.path().parent().unwrap().to_path_buf();
        SettledRun {
            cfg,
            agent,
            record,
            session_dir,
            requests,
            _server: server,
            _cwd: cwd,
            _ts_dir: ts_dir,
        }
    }

    fn saved_path(&self) -> std::path::PathBuf {
        self.record
            .resolve_transcript(&self.session_dir)
            .expect("the settled run wrote its state")
    }

    fn load(&self) -> crate::Session {
        crate::Session::load_path(&self.saved_path(), self.record.unix_style_paths).unwrap()
    }

    /// The run's agent again, from its record and `saved`, under a new parent.
    fn reload(&self, saved: &crate::Session) -> crate::Agent {
        let parent = crate::Agent::new(self.cfg.clone()).unwrap();
        let mut agent = parent
            .rebuild_run(&self.cfg, &self.record, saved, &self.session_dir)
            .expect("the run reloads");
        parent.ready_run(&mut agent, saved, self.record.spawn_bg_id);
        agent
    }
}

/// The request a reloaded run sends next is the one the run it was saved from
/// sends: on every wire format, for a profiled run, and after a `/model`.
#[tokio::test]
async fn a_reloaded_run_sends_the_same_next_request() {
    for backend in [
        hrdr_llm::Backend::OpenAi,
        hrdr_llm::Backend::Anthropic,
        hrdr_llm::Backend::Responses,
    ] {
        for (profiled, switched) in [(false, false), (true, false), (true, true)] {
            let case = format!("{backend:?} profiled={profiled} switched={switched}");
            let run = SettledRun::spawn(
                profiled,
                vec![
                    native_summary_response(backend),
                    native_summary_response(backend),
                ],
            )
            .await;
            if switched {
                let mut agent = run.agent.lock().await;
                agent
                    .set_model_ref("mock://other-model".parse().unwrap())
                    .unwrap();
                // What the run writes when it next settles.
                crate::Session::new(agent.run_state().persisted())
                    .save_to_path(&run.saved_path(), run.record.unix_style_paths)
                    .unwrap();
            }
            let file = std::fs::read_to_string(run.saved_path()).unwrap();
            assert!(file.contains("\"run\":"), "{case}: {file}");
            assert!(!file.contains(SECRET_KEY), "{case}: the key was saved");
            assert!(
                !file.contains(SECRET_HEADER),
                "{case}: the header was saved"
            );

            let mut reloaded = run.reload(&run.load());
            reloaded.client.set_backend_for_test(backend);
            {
                let mut agent = run.agent.lock().await;
                agent.client.set_backend_for_test(backend);
                agent.run_input("and again", |_| {}).await.unwrap();
            }
            reloaded.run_input("and again", |_| {}).await.unwrap();

            let requests = run.requests.lock().unwrap();
            assert_eq!(requests.len(), 4, "{case}");
            let (_, live) = &requests[2];
            let (headers, after_reload) = &requests[3];
            assert_eq!(after_reload, live, "{case}");
            assert!(
                headers.contains(SECRET_KEY) && headers.contains(SECRET_HEADER),
                "{case}: the credentials come from the config again"
            );
            if switched {
                assert!(after_reload.contains("other-model"), "{case}");
            }
        }
    }
}

/// A state file written before runs saved their settings still rebuilds, on
/// what the run's record says.
#[tokio::test]
async fn a_state_saved_without_run_settings_still_reloads() {
    let run = SettledRun::spawn(false, Vec::new()).await;
    let path = run.saved_path();
    let mut file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(file.as_object_mut().unwrap().remove("run").is_some());
    std::fs::write(&path, file.to_string()).unwrap();

    let saved = run.load();
    assert!(saved.state.run.is_none());
    let reloaded = run.reload(&saved);

    assert_eq!(reloaded.model_ref(), &run.record.model);
    assert_eq!(reloaded.messages.len(), saved.state.messages.len());
}

/// A resume refuses a run that finished long ago or whose transcript was
/// compressed; a reload within the process does not.
#[tokio::test]
async fn a_reload_takes_a_run_that_a_resume_would_refuse() {
    let mut run = SettledRun::spawn(false, Vec::new()).await;
    let saved = run.load();
    run.record.finished_at = Some(std::time::UNIX_EPOCH);
    std::fs::write(run.saved_path().with_extension("jsonl.zst"), b"").unwrap();
    let parent = crate::Agent::new(run.cfg.clone()).unwrap();

    let refused =
        parent.restore_subagent_run(&run.cfg, &run.record, &saved, None, &run.session_dir);

    assert!(refused.is_err(), "{refused:?}");
    run.reload(&saved);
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
    let before = agent.run_state();
    let path = cwd.path().join("000-probe.json");
    crate::Session::new(before.clone())
        .save_to_path(&path, true)
        .unwrap();

    let mut restored = crate::Agent::new(cfg).unwrap();
    restored.restore_run(&crate::Session::load_path(&path, true).unwrap().state);
    let after = restored.run_state();

    assert_eq!(after.run, before.run);
    assert_eq!(after.goal, before.goal);
    assert_eq!(after.acp_session, before.acp_session);
    assert_eq!(after.todos.len(), 1);
    assert_eq!(after.todos[0].content, "task");
    assert_eq!(restored.unsupported_params, agent.unsupported_params);
    assert_eq!(restored.client.prompt_cache_key(), None);
}
