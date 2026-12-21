use super::*;

#[test]
fn ask_tool_registered_for_main_agent_and_omitted_for_subagent_and_when_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    };

    let main_agent = Agent::new(cfg.clone()).unwrap();
    assert!(
        main_agent.tools().iter().any(|(name, _)| name == "ask"),
        "default main agent must register `ask`"
    );

    let sub_cfg = subagent_base_config(&cfg);
    let sub_agent = Agent::new(sub_cfg).unwrap();
    assert!(
        !sub_agent.tools().iter().any(|(name, _)| name == "ask"),
        "subagent_base_config agent must not register `ask`"
    );

    cfg.ask_user = false;
    let disabled = Agent::new(cfg).unwrap();
    assert!(
        !disabled.tools().iter().any(|(name, _)| name == "ask"),
        "`ask_user = false` must omit `ask`"
    );
}

#[test]
fn registered_ask_tool_definition_advertises_no_timeout_secs() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    };
    let agent = Agent::new(cfg).unwrap();
    let defs = agent.tools.defs();
    let ask_def = defs
        .iter()
        .find(|d| d.function.name == "ask")
        .expect("main agent registers `ask`");
    let props = ask_def.function.parameters["properties"]
        .as_object()
        .expect("ask schema has properties");
    assert!(
        !props.contains_key("timeout_secs"),
        "`ask` must not advertise `timeout_secs`: {:?}",
        ask_def.function.parameters
    );
}

#[test]
fn ask_config_file_and_env_setters_and_set_ask_queue_apply() {
    let fc: crate::config::FileConfig =
        toml::from_str("ask_user = false\nmax_ask_options = 7\n").unwrap();
    let mut cfg = AgentConfig::default();
    assert!(cfg.ask_user);
    assert_eq!(cfg.max_ask_options, DEFAULT_MAX_ASK_OPTIONS);
    cfg.apply_file(fc);
    assert!(!cfg.ask_user);
    assert_eq!(cfg.max_ask_options, 7);

    let set_ask_user = crate::config::ENV_SETTERS
        .iter()
        .find(|(k, _)| *k == "HRDR_ASK_USER")
        .map(|(_, f)| *f)
        .expect("HRDR_ASK_USER setter");
    set_ask_user(&mut cfg, "true").unwrap();
    assert!(cfg.ask_user);

    let set_max_opts = crate::config::ENV_SETTERS
        .iter()
        .find(|(k, _)| *k == "HRDR_MAX_ASK_OPTIONS")
        .map(|(_, f)| *f)
        .expect("HRDR_MAX_ASK_OPTIONS setter");
    set_max_opts(&mut cfg, "9").unwrap();
    assert_eq!(cfg.max_ask_options, 9);

    let dir = tempfile::tempdir().unwrap();
    cfg.cwd = dir.path().to_path_buf();
    let mut agent = Agent::new(cfg).unwrap();
    assert!(agent.ctx.ask.is_none());
    let (queue, _rx) = AskQueue::channel();
    agent.set_ask_queue(Some(queue));
    assert!(agent.ctx.ask.is_some());
    agent.set_ask_queue(None);
    assert!(agent.ctx.ask.is_none());
}

#[test]
fn restoring_mid_turn_snapshot_with_unanswered_ask_settles_it_with_restart_reason() {
    let mut assistant = hrdr_llm::ChatMessage::assistant("");
    assistant.content = None;
    assistant.tool_calls = Some(vec![hrdr_llm::ToolCall {
        id: "call-ask-1".to_string(),
        kind: "function".to_string(),
        function: hrdr_llm::FunctionCall {
            name: "ask".to_string(),
            arguments: r#"{"question":"Pick one?","options":["A","B"]}"#.to_string(),
            parsed_arguments: None,
        },
    }]);

    let state = SessionState {
        messages: vec![hrdr_llm::ChatMessage::user("help me choose"), assistant],
        transcript: vec![
            Entry::user("help me choose"),
            Entry::tool_running(
                "call-ask-1",
                "ask",
                r#"{"question":"Pick one?","options":["A","B"]}"#,
            ),
        ],
        turn_in_progress: true,
        ..Default::default()
    };

    let restored = state.restored();
    assert!(!restored.turn_in_progress, "flag cleared after restore");

    let tool_msg = restored
        .messages
        .iter()
        .find(|m| m.role == hrdr_llm::Role::Tool)
        .expect("dangling ask tool call repaired");
    assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call-ask-1"));
    assert_eq!(tool_msg.content.as_deref(), Some(RESTART_TOOL_RESULT));

    let tool_entry = restored
        .transcript
        .iter()
        .find(|e| matches!(e.kind, EntryKind::Tool { .. }))
        .expect("ask tool entry present");
    match &tool_entry.kind {
        EntryKind::Tool {
            result, ok, done, ..
        } => {
            assert!(*done);
            assert!(!*ok);
            assert_eq!(result, RESTART_TOOL_RESULT);
        }
        other => panic!("expected Tool entry, got {other:?}"),
    }
}
