//! What a new child is given: path style, prompt and images.

use super::*;

#[tokio::test]
async fn path_style_agent_constructor_and_live_tool_results() {
    let cwd = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg("http://127.0.0.1:1/v1".into(), cwd.path());
    cfg.unix_style_paths = false;
    let mut agent = Agent::new(cfg).unwrap();
    for style in [false, true, false] {
        assert_eq!(agent.unix_style_paths(), style);
        let error = agent
            .tools
            .get("read")
            .unwrap()
            .execute(json!({"path": "nested/missing"}), &agent.ctx)
            .await
            .unwrap_err()
            .to_string();
        let suffix = if cfg!(windows) && !style {
            r"nested\missing"
        } else {
            "nested/missing"
        };
        assert!(
            error.starts_with("can't open ") && error.contains(suffix),
            "{error}"
        );
        agent.set_unix_style_paths(!style);
    }
}

#[tokio::test]
async fn path_style_new_child_inherits_invocation_not_startup() {
    use hrdr_tools::Tool;
    for style in [false, true] {
        let server = MockServer::start(vec![MockResp::Sse(vec![
            text_chunk("c1", "done"),
            stop_chunk("c1"),
            "[DONE]".into(),
        ])])
        .await;
        let cwd = tempfile::tempdir().unwrap();
        let live = super::AgentRegistry::new();
        let mut cfg = test_cfg(server.base_url(), cwd.path());
        cfg.read_only = true;
        cfg.unix_style_paths = !style;
        let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
        let tool = SubagentTool::new(
            cfg,
            runtime,
            Vec::new(),
            Default::default(),
            Default::default(),
            Default::default(),
            None,
            None,
            live.clone(),
        );
        let mut ctx = hrdr_tools::ToolContext::new(cwd.path());
        ctx.unix_style_paths = style;
        tool.execute(json!({"prompt": "p", "description": "path style"}), &ctx)
            .await
            .unwrap();
        await_background(&tool, &ctx).await;
        let child = live.with(|entries| {
            assert_eq!(entries.len(), 1);
            entries[0].agent.clone().expect("a spawned run is live")
        });
        // Later parent changes do not rewrite a retained child's settings.
        ctx.unix_style_paths = !style;
        let child = child.lock().await;
        assert_eq!(child.unix_style_paths(), style);
        let error = child
            .tools
            .get("read")
            .unwrap()
            .execute(json!({"path": "nested/missing"}), &child.ctx)
            .await
            .unwrap_err()
            .to_string();
        let suffix = if cfg!(windows) && !style {
            r"nested\missing"
        } else {
            "nested/missing"
        };
        assert!(
            error.starts_with("can't open ") && error.contains(suffix),
            "{error}"
        );
    }
}

/// A spawned sub-agent's opening context carries the verified workspace
/// map appended to the brief — it starts cold, so this is the only thing
/// standing between it and invented crate paths. The transcript's `Start`
/// record IS that opening context (the prompt enqueued as the run's first
/// turn), so asserting on it asserts on what the model was handed.
#[tokio::test]
async fn subagent_prompt_carries_the_workspace_map() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "ok"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    // A cargo workspace with one oddly-named crate — exactly the shape a
    // sub-agent gets wrong when it guesses.
    std::fs::create_dir_all(cwd.path().join("crates/hjkl-keymap/src")).unwrap();
    std::fs::write(
        cwd.path().join("crates/hjkl-keymap/Cargo.toml"),
        "[package]\nname = \"hjkl-keymap\"\n",
    )
    .unwrap();
    std::fs::write(
        cwd.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\n",
    )
    .unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(
        json!({"prompt": "fix the keymap", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    await_background(&tool, &ctx).await;

    let (_, events) = read_events(ts_dir.path());
    let transcript_log::Record::Start { prompt, .. } = &events[0] else {
        panic!("first event is a Start: {:?}", events[0]);
    };
    assert!(
        prompt.starts_with("fix the keymap"),
        "the brief comes first: {prompt}"
    );
    assert!(
        prompt.contains("Workspace layout (verified"),
        "the layout section is appended: {prompt}"
    );
    assert!(
        prompt.contains("crates/hjkl-keymap"),
        "with the verified crate path: {prompt}"
    );
    assert!(
        prompt.len() - "fix the keymap".len() <= crate::delegation::WORKSPACE_MAP_MAX + 2,
        "and it stays within the cap: {prompt}"
    );
}

/// **A jailed sub-agent's workspace map is built from its own `cwd`** —
/// the resolved scope, not the parent's tree. `prisoner cwd=vendor/sketchy`
/// is told about `vendor/sketchy`'s layout; the parent's crates and any
/// sibling directories are context it cannot read and must not trust, so
/// they must not ride in the brief.
#[tokio::test]
async fn a_jailed_subagents_prompt_maps_only_its_own_cwd() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "ok"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let root = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    // The parent's tree: a crate and a sibling directory the jailed agent
    // may not read.
    std::fs::create_dir_all(root.path().join("crates/hjkl-keymap/src")).unwrap();
    std::fs::create_dir_all(root.path().join("secret")).unwrap();
    // The scoped agent's own world.
    std::fs::create_dir_all(root.path().join("vendor/sketchy/src")).unwrap();
    std::fs::create_dir_all(root.path().join("vendor/sketchy/docs")).unwrap();

    let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        super::test_child_dir(ts_dir.path()),
    ))));
    let mut cfg = test_cfg(server.base_url(), root.path());
    cfg.read_only = true;
    cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        super::AgentRegistry::new(),
    );
    let ctx = hrdr_tools::ToolContext::new(root.path());

    tool.execute(
        json!({"prompt": "audit this", "cwd": "vendor/sketchy", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    await_background(&tool, &ctx).await;

    let (_, events) = read_events(ts_dir.path());
    let transcript_log::Record::Start { prompt, .. } = &events[0] else {
        panic!("first event is a Start: {:?}", events[0]);
    };
    assert!(
        prompt.contains("Workspace layout (verified"),
        "the layout section is appended: {prompt}"
    );
    assert!(
        prompt.contains("src") && prompt.contains("docs"),
        "the scoped cwd's own layout is mapped: {prompt}"
    );
    assert!(
        !prompt.contains("hjkl-keymap"),
        "the parent's crate tree must not leak into a jailed brief: {prompt}"
    );
    assert!(
        !prompt.contains("secret"),
        "sibling directories of the scope must not leak: {prompt}"
    );
}

/// **A delegated sub-agent SEES the image it was handed.** The whole
/// point of the model-facing `attachments` argument: the file the parent
/// named is read, put on the sub-agent's opening user message as bytes
/// (not as a description of bytes), labelled so the sub-agent can tell
/// which file it is looking at — and persisted with that message, so the
/// snapshot beside its transcript loads back carrying the same image.
///
/// Asserted on the sibling `<stem>.json` because that is the sub-agent's
/// own model-facing history round-tripped through the real save/load
/// path: it proves both that the message carried the attachment and that
/// a resume gets it back.
#[tokio::test]
async fn a_delegated_subagent_is_handed_the_image_it_was_given() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "I see it"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(bytes.len() + 64, 7);
    std::fs::write(cwd.path().join("shot.png"), &bytes).unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(
        json!({
            "prompt": "what is wrong in this screenshot?",
            "description": "probe",
            "attachments": ["shot.png"],
        }),
        &ctx,
    )
    .await
    .unwrap();
    let result = await_background(&tool, &ctx).await;
    assert!(result.contains("I see it"), "delivered: {result}");

    let json_path = std::fs::read_dir(ts_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .expect("a sibling <stem>.json state file was written");
    let session = crate::Session::load_path(&json_path, true).expect("the snapshot loads back");
    assert!(
        session.state.attachment_losses.is_empty(),
        "nothing was lost on the way back: {:?}",
        session.state.attachment_losses
    );
    let opening = session
        .state
        .messages
        .iter()
        .find(|m| m.role == hrdr_llm::Role::User)
        .expect("the sub-agent's opening user message");
    assert_eq!(
        opening.attachments.len(),
        1,
        "the image is ON the message, not described in it: {opening:?}"
    );
    assert_eq!(opening.attachments[0].filename(), "shot.png");
    assert_eq!(
        opening.attachments[0].media_type(),
        hrdr_llm::media::MediaType::Png
    );
    assert_eq!(
        opening.attachments[0].bytes(),
        bytes.as_slice(),
        "the same bytes that were on disk"
    );
    let text = opening.content.as_deref().unwrap_or_default();
    // The brief comes first (behind the timestamp every user message
    // carries), the label block after it.
    let brief = text
        .find("what is wrong in this screenshot?")
        .expect("the brief is in the message");
    assert!(
        brief < text.find("--- Attached files ---").unwrap_or(usize::MAX),
        "the brief comes before the label block: {text}"
    );
    assert!(
        text.contains("Image 1: `shot.png`"),
        "and the image is named (as opaque data in backticks), since every dialect \
                 renders it before the text: {text}"
    );
}
