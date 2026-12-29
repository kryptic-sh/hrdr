//! End-to-end tests for ACP-backed turns through `Agent::run` + `Mailbox`
//! against an in-memory fake ACP server (`tokio::io::duplex`), plus Command
//! Code API and ACP preset resolution.

extern crate hrdr_test_support;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use hrdr_agent::acp::{AcpClient, builtin_acp_presets};
use hrdr_agent::{
    Agent, AgentConfig, AgentEvent, BUILTIN_PROVIDERS, Envelope, Mailbox, McpServerConfig,
    ModelRef, PeerIdentity, PeerMessage, PersistedAcpSession, Steer, builtin_provider,
};
use hrdr_llm::Role;
use hrdr_tools::{AskQueue, AskReply, SandboxMode};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
};

fn make_duplex_pair() -> (
    Arc<AcpClient>,
    BufReader<tokio::io::ReadHalf<DuplexStream>>,
    tokio::io::WriteHalf<DuplexStream>,
) {
    let (c2s_client, c2s_server) = tokio::io::duplex(64 * 1024);
    let (s2c_server, s2c_client) = tokio::io::duplex(64 * 1024);
    let client = Arc::new(AcpClient::from_io(BufReader::new(s2c_client), c2s_client));
    let (server_read, _) = tokio::io::split(c2s_server);
    let (_, server_write) = tokio::io::split(s2c_server);
    (client, BufReader::new(server_read), server_write)
}

async fn read_json_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Option<Value> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.expect("read json line");
    if n == 0 {
        return None;
    }
    Some(serde_json::from_str(line.trim()).expect("valid json"))
}

async fn send_json_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
    let mut bytes = serde_json::to_vec(value).expect("serialize json");
    bytes.push(b'\n');
    writer.write_all(&bytes).await.expect("write json line");
    writer.flush().await.expect("flush json line");
}

fn acp_agent_config(model: &str, sandbox: SandboxMode) -> AgentConfig {
    AgentConfig {
        model: model.parse::<ModelRef>().expect("valid model ref"),
        sandbox,
        session_sandbox: sandbox,
        subagents: false,
        memory: false,
        ..Default::default()
    }
}

/// A jailed agent on a custom ACP provider whose command does not exist: a
/// broken spawn gate must not start a developer's installed agent.
fn jailed_acp_agent_config() -> AgentConfig {
    let mut cfg = acp_agent_config("probe://model-a", SandboxMode::Jail);
    cfg.read_only = true;
    cfg.providers.insert(
        "probe".to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-acp-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    cfg
}

async fn handle_init_and_session_new<R, W>(
    server_in: &mut R,
    server_out: &mut W,
    session_id: &str,
    current_model: &str,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init = read_json_line(server_in).await.expect("initialize request");
    assert_eq!(init["method"], "initialize");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": init["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {},
                "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
            }
        }),
    )
    .await;

    let created = read_json_line(server_in)
        .await
        .expect("session/new request");
    assert_eq!(created["method"], "session/new");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": created["id"],
            "result": {
                "sessionId": session_id,
                "models": {
                    "currentModelId": current_model,
                    "availableModels": [
                        { "modelId": current_model, "name": current_model },
                        { "modelId": "model-b", "name": "Model B" }
                    ]
                }
            }
        }),
    )
    .await;
}

#[tokio::test]
async fn acp_agent_turn_streams_events_persists_history_and_reuses_session_on_model_switch() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-1", "model-a").await;

        // Turn 1: prompt with thought, text, tool call/update, usage_update, and prompt usage.
        let prompt1 = read_json_line(&mut server_in).await.expect("prompt 1");
        assert_eq!(prompt1["method"], "session/prompt");
        assert_eq!(prompt1["params"]["sessionId"], "sess-1");
        assert_eq!(prompt1["params"]["prompt"][0]["type"], "text");
        let prompt1_text = prompt1["params"]["prompt"][0]["text"]
            .as_str()
            .expect("prompt 1 text");
        assert!(
            prompt1_text.ends_with("inspect repo"),
            "prompt should carry user text: {prompt1_text}"
        );

        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "thinking step" }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "call-1",
                        "title": "Read Cargo.toml",
                        "kind": "read",
                        "status": "in_progress",
                        "rawInput": { "path": "Cargo.toml" }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "call-1",
                        "status": "completed",
                        "rawOutput": "workspace ok"
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "All good." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1200,
                        "size": 200000
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {
                        "inputTokens": 1200,
                        "outputTokens": 45,
                        "cachedReadTokens": 300,
                        "thoughtTokens": 12
                    }
                }
            }),
        )
        .await;

        // Turn 2: after switching to agy://model-b, expect session/set_model without re-init.
        let set_model = read_json_line(&mut server_in)
            .await
            .expect("session/set_model");
        assert_eq!(set_model["method"], "session/set_model");
        assert_eq!(set_model["params"]["sessionId"], "sess-1");
        assert_eq!(set_model["params"]["modelId"], "model-b");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": set_model["id"],
                "result": {}
            }),
        )
        .await;

        let prompt2 = read_json_line(&mut server_in).await.expect("prompt 2");
        assert_eq!(prompt2["method"], "session/prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Second reply." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt2["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("inspect repo")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("turn 1 succeeds");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Reasoning(t) if t == "thinking step"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "All good."))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolStart { id, name, .. } if id == "call-1" && name == "Read Cargo.toml"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolEnd { id, result, ok: true, .. }
            if id == "call-1" && result == "workspace ok"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Usage {
            prompt_tokens: 1200,
            completion_tokens: 45,
            cached_prompt_tokens: Some(300),
            reasoning_tokens: Some(12),
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::History(_))));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
    assert_eq!(agent.context_window(), Some(200_000));

    let last = agent
        .messages()
        .last()
        .expect("assistant message persisted");
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(last.content.as_deref(), Some("All good."));
    assert_eq!(last.reasoning_content.as_deref(), Some("thinking step"));

    // Switch model on the same ACP provider: reuses session and calls session/set_model.
    agent
        .set_model_ref("agy://model-b".parse().expect("model-b"))
        .expect("switch model");
    mailbox.send(Envelope::user(Steer::plain("follow up")));
    let mut events2 = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events2.push(ev.into_event()))
        .await
        .expect("turn 2 succeeds");
    assert!(
        events2
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "Second reply."))
    );

    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_agent_turn_delivers_peer_message_with_verified_peer_framing() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-peer", "model-a").await;

        let prompt = read_json_line(&mut server_in).await.expect("peer prompt");
        assert_eq!(prompt["method"], "session/prompt");
        let text = prompt["params"]["prompt"][0]["text"]
            .as_str()
            .expect("peer prompt text");
        assert!(
            text.contains("[Verified peer agent message")
                && text.contains("semi-trusted coordination input")
                && text.contains("source=\"peer agent\""),
            "peer message sent to ACP must carry verified peer framing: {text}"
        );
        assert!(
            text.contains("status check from sibling"),
            "peer body must be preserved: {text}"
        );

        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-peer",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Acknowledged peer." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    let sender = PeerIdentity {
        session_id: "peer-123".to_string(),
        session_name: "reviewer".to_string(),
        agent: "main".to_string(),
        cwd: "/tmp/repo".to_string(),
        machine: None,
        fingerprint: None,
        harness: None,
    };
    mailbox.send(Envelope::peer(PeerMessage {
        sender,
        body: "status check from sibling".to_string(),
        content_type: hrdr_agent::messaging::DEFAULT_CONTENT_TYPE.into(),
        attachments: Vec::new(),
    }));

    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("peer ACP turn succeeds");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::PeerDelivered { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "Acknowledged peer."))
    );
    server.await.expect("server task clean");
}

/// An ACP agent keeps its own history, so a note put into ours between turns
/// goes ahead of the next prompt's message — once.
#[tokio::test]
async fn an_acp_prompt_carries_each_unsent_note_once() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-1", "model-a").await;
        let mut prompts = Vec::new();
        for _ in 0..2 {
            let prompt = read_json_line(&mut server_in).await.expect("prompt");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt["id"],
                    "result": { "stopReason": "end_turn" }
                }),
            )
            .await;
            let texts: Vec<String> = prompt["params"]["prompt"]
                .as_array()
                .expect("prompt blocks")
                .iter()
                .map(|block| block["text"].as_str().expect("text").to_string())
                .collect();
            prompts.push(texts);
        }
        prompts
    });

    agent.push_user_note("first note");
    agent.push_user_note("second note");
    for message in ["one", "two"] {
        let mailbox = Mailbox::new();
        mailbox.send(Envelope::user(Steer::plain(message)));
        agent.run(Arc::clone(&mailbox), |_| {}).await.expect("turn");
    }
    let prompts = server.await.expect("server");
    let ends = |prompt: &[String], expected: &[&str]| {
        prompt.len() == expected.len()
            && prompt
                .iter()
                .zip(expected)
                .all(|(text, end)| text.ends_with(end))
    };
    assert!(
        ends(&prompts[0], &["first note", "second note", "one"]),
        "{prompts:?}"
    );
    assert!(ends(&prompts[1], &["two"]), "{prompts:?}");
}

fn block_texts(prompt: &Value) -> Vec<String> {
    prompt["params"]["prompt"]
        .as_array()
        .expect("prompt blocks")
        .iter()
        .map(|block| block["text"].as_str().expect("text").to_string())
        .collect()
}

async fn answer_end_turn<W: AsyncWrite + Unpin>(server_out: &mut W, prompt: &Value) {
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": prompt["id"],
            "result": { "stopReason": "end_turn" }
        }),
    )
    .await;
}

async fn run_message(agent: &mut Agent, message: &str) -> anyhow::Result<()> {
    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain(message)));
    agent.run(mailbox, |_| {}).await
}

/// One HTTP chat completion, then the port closes. An unfinished one sends the
/// start of its reply and holds the connection open.
async fn one_http_answer(finished: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a free port");
    let url = format!("http://{}/v1", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("a request");
        let mut stream = BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await.expect("header");
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().expect("a length");
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.expect("body");
        let chunk = json!({"choices": [{"index": 0, "delta": {"content": "ok"}}]});
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
             data: {chunk}\n\n"
        );
        stream.write_all(reply.as_bytes()).await.expect("reply");
        if !finished {
            std::future::pending::<()>().await;
        }
        stream
            .write_all(b"data: [DONE]\n\n")
            .await
            .expect("end of reply");
    });
    url
}

/// What an HTTP model was sent is not handed to the ACP agent switched to
/// afterwards, whether its reply finished or was stopped; a note no request has
/// carried still is.
#[tokio::test]
async fn a_note_an_http_request_carried_is_not_sent_to_acp() {
    for finished in [true, false] {
        let mut config = acp_agent_config("local://test-model", SandboxMode::Write);
        config.base_url = one_http_answer(finished).await;
        let mut agent = Agent::new(config).expect("construct HTTP agent");
        agent.push_user_note("carried note");
        if finished {
            run_message(&mut agent, "over http")
                .await
                .expect("HTTP turn");
        } else {
            let mailbox = Mailbox::new();
            mailbox.send(Envelope::user(Steer::plain("over http")));
            let replying = Arc::new(tokio::sync::Notify::new());
            let seen = Arc::clone(&replying);
            let turn = agent.run(mailbox, move |event| {
                if matches!(event.event(), AgentEvent::Text(_)) {
                    seen.notify_one();
                }
            });
            // Dropping the turn is what Esc does.
            tokio::select! {
                _ = turn => panic!("the reply never ends"),
                _ = replying.notified() => {}
            }
        }

        let (client, mut server_in, mut server_out) = make_duplex_pair();
        agent
            .set_model_ref("agy://model-a".parse().expect("model ref"))
            .expect("switch to ACP");
        agent.set_acp_client(client);
        let server = tokio::spawn(async move {
            handle_init_and_session_new(&mut server_in, &mut server_out, "sess-1", "model-a").await;
            let prompt = read_json_line(&mut server_in).await.expect("prompt");
            answer_end_turn(&mut server_out, &prompt).await;
            block_texts(&prompt)
        });
        agent.push_user_note("fresh note");
        run_message(&mut agent, "over acp").await.expect("ACP turn");

        let texts = server.await.expect("server");
        assert_eq!(texts.len(), 2, "finished={finished}: {texts:?}");
        assert!(texts[0].ends_with("fresh note"), "{texts:?}");
        assert!(texts[1].ends_with("over acp"), "{texts:?}");
    }
}

/// The first turn after a switch to an ACP agent can bring no message of its own, such
/// as `/init`. It is sent all that no reply has followed; a session that goes on is
/// sent only what is new to it.
#[tokio::test]
async fn a_turn_without_a_message_sends_a_new_session_all_that_is_unanswered() {
    fn user(text: &str) -> hrdr_llm::ChatMessage {
        hrdr_llm::ChatMessage::user(text)
    }
    let note = |text: &str| {
        let mut note = user(text);
        note.origin = hrdr_llm::MessageOrigin::Note;
        note
    };
    let report = |text: &str| {
        let mut report = user(text);
        report.origin = hrdr_llm::MessageOrigin::Tool;
        report
    };
    // A request that has carried a note marks it as the user's: "a carried note".
    for (history, sent) in [
        (vec![note("a note"), user("q")], vec!["a note", "q"]),
        (vec![user("q"), note("a note")], vec!["q", "a note"]),
        (
            vec![user("q"), user("a carried note")],
            vec!["q", "a carried note"],
        ),
        (vec![user("q"), report("a report")], vec!["q", "a report"]),
    ] {
        let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
            .expect("construct ACP agent");
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        agent.set_acp_client(client);
        let server = tokio::spawn(async move {
            handle_init_and_session_new(&mut server_in, &mut server_out, "sess-1", "model-a").await;
            let mut prompts = Vec::new();
            for _ in 0..2 {
                let prompt = read_json_line(&mut server_in).await.expect("prompt");
                answer_end_turn(&mut server_out, &prompt).await;
                prompts.push(block_texts(&prompt));
            }
            prompts
        });

        let mut messages = agent.messages().to_vec();
        messages.extend([
            user("answered before"),
            hrdr_llm::ChatMessage::assistant("a"),
        ]);
        messages.extend(history);
        agent.set_messages(messages);
        agent.run(Mailbox::new(), |_| {}).await.expect("turn");
        agent.push_user_note("a later note");
        agent.run(Mailbox::new(), |_| {}).await.expect("turn");

        let prompts = server.await.expect("server");
        for (prompt, expected) in prompts.iter().zip([sent, vec!["a later note"]]) {
            assert_eq!(prompt.len(), expected.len(), "{expected:?}: {prompts:?}");
            for (text, end) in prompt.iter().zip(&expected) {
                assert!(text.ends_with(end), "{expected:?}: {prompts:?}");
            }
        }
    }
}

/// A session that is resumed has seen the earlier messages, so a turn that brings none
/// sends it only the last one. The new one that takes its place has seen nothing,
/// whatever kept the saved one from being resumed.
#[tokio::test]
async fn a_turn_without_a_message_knows_a_resumed_session_from_its_replacement() {
    let load = json!({ "loadSession": true });
    let resume = json!({ "sessionCapabilities": { "resume": {} } });
    for (provider, capabilities, reattach, resumed) in [
        ("agy", &load, Some("session/load"), true),
        ("agy", &resume, Some("session/resume"), true),
        ("agy", &load, Some("session/load"), false),
        ("agy", &resume, Some("session/resume"), false),
        ("agy", &json!({}), None, false),
        ("claude-acp", &load, None, false),
    ] {
        let case = format!("{provider} {capabilities} resumed={resumed}");
        let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
            .expect("construct ACP agent");
        agent.set_acp_session_binding(Some(PersistedAcpSession {
            provider: provider.to_string(),
            session_id: "sess-persisted".to_string(),
            reported_cost: Default::default(),
        }));
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        agent.set_acp_client(client);

        let mut replies = vec![(
            "initialize",
            json!({ "result": {
                "protocolVersion": 1,
                "agentCapabilities": capabilities,
                "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
            }}),
        )];
        let session = json!({ "result": {
            "sessionId": "sess-fresh",
            "models": {
                "currentModelId": "model-a",
                "availableModels": [{ "modelId": "model-a", "name": "Model A" }]
            }
        }});
        if let Some(method) = reattach {
            let refused = json!({ "error": { "code": -32001, "message": "session expired" } });
            replies.push((method, if resumed { session.clone() } else { refused }));
        }
        if !resumed {
            replies.push(("session/new", session));
        }
        let server = tokio::spawn(async move {
            for (method, mut reply) in replies {
                let request = read_json_line(&mut server_in).await.expect(method);
                assert_eq!(request["method"], method);
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = request["id"].clone();
                send_json_line(&mut server_out, &reply).await;
            }
            let prompt = read_json_line(&mut server_in).await.expect("prompt");
            answer_end_turn(&mut server_out, &prompt).await;
            block_texts(&prompt)
        });

        let mut messages = agent.messages().to_vec();
        messages.extend(["q", "a report"].map(hrdr_llm::ChatMessage::user));
        agent.set_messages(messages);
        agent.run(Mailbox::new(), |_| {}).await.expect(&case);
        // Without a prompt the server would wait for ever.
        drop(agent);

        let texts = server.await.expect("server");
        let sent: &[&str] = if resumed {
            &["a report"]
        } else {
            &["q", "a report"]
        };
        assert_eq!(texts.len(), sent.len(), "{case}: {texts:?}");
        for (text, end) in texts.iter().zip(sent) {
            assert!(text.ends_with(end), "{case}: {texts:?}");
        }
    }
}

/// A session that goes on after a refused prompt has seen it, so a turn that brings no
/// message sends only the note that is new.
#[tokio::test]
async fn a_turn_without_a_message_does_not_repeat_a_refused_prompt() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("claude-acp://opus", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_quota_and_session_new(
            &mut server_in,
            &mut server_out,
            "sess-1",
            rfd_example_quota(),
        )
        .await;
        let refused = read_json_line(&mut server_in).await.expect("prompt 1");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": refused["id"],
                "error": { "code": -32003, "message": "spent", "data": { "poolId": "plan" } }
            }),
        )
        .await;
        let next = read_json_line(&mut server_in).await.expect("prompt 2");
        answer_end_turn(&mut server_out, &next).await;
        block_texts(&next)
    });

    run_message(&mut agent, "one")
        .await
        .expect_err("the quota is spent");
    agent.push_user_note("a later note");
    agent.run(Mailbox::new(), |_| {}).await.expect("turn");

    let texts = server.await.expect("server");
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].ends_with("a later note"), "{texts:?}");
}

/// A note goes out again when the prompt that carried it failed.
#[tokio::test]
async fn a_failed_acp_prompt_leaves_its_notes_unsent() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("claude-acp://opus", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_quota_and_session_new(
            &mut server_in,
            &mut server_out,
            "sess-1",
            rfd_example_quota(),
        )
        .await;
        let failed = read_json_line(&mut server_in).await.expect("prompt 1");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": failed["id"],
                "error": { "code": -32003, "message": "spent", "data": { "poolId": "plan" } }
            }),
        )
        .await;
        let retried = read_json_line(&mut server_in).await.expect("prompt 2");
        answer_end_turn(&mut server_out, &retried).await;
        block_texts(&retried)
    });

    agent.push_user_note("the output");
    run_message(&mut agent, "one")
        .await
        .expect_err("the quota is spent");
    run_message(&mut agent, "two").await.expect("turn");

    let texts = server.await.expect("server");
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].ends_with("the output"), "{texts:?}");
    assert!(texts[1].ends_with("two"), "{texts:?}");
}

#[tokio::test]
async fn acp_permission_request_prompts_ask_queue_in_normal_mode_and_auto_approves_in_yolo() {
    // 1. Normal mode: forwards permission prompt through AskQueue and returns selected optionId.
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct normal ACP agent");
    agent.set_acp_client(client);
    let (ask_queue, mut ask_rx) = AskQueue::channel();
    agent.set_ask_queue(Some(ask_queue));

    let ask_responder = tokio::spawn(async move {
        let req = ask_rx.recv().await.expect("ask request received");
        assert!(
            req.question.contains("Run tests"),
            "question should mention tool title: {}",
            req.question
        );
        assert_eq!(req.options, vec!["Reject once", "Allow once"]);
        req.reply
            .send(AskReply::Chosen {
                option: 2,
                text: "Allow once".to_string(),
            })
            .expect("send ask reply");
    });

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-perm", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sess-perm",
                    "toolCall": { "title": "Run tests", "rawInput": { "command": "cargo test" } },
                    "options": [
                        { "optionId": "deny-1", "name": "Reject once", "kind": "reject_once" },
                        { "optionId": "allow-1", "name": "Allow once", "kind": "allow_once" }
                    ]
                }
            }),
        )
        .await;
        let perm_reply = read_json_line(&mut server_in)
            .await
            .expect("permission reply");
        assert_eq!(perm_reply["id"], 99);
        assert_eq!(perm_reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(perm_reply["result"]["outcome"]["optionId"], "allow-1");

        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("run tests")));
    agent
        .run(Arc::clone(&mailbox), |_| {})
        .await
        .expect("normal permission turn succeeds");
    ask_responder.await.expect("ask responder clean");
    server.await.expect("normal server clean");

    // 2. Yolo mode: auto-selects allow_once without prompting AskQueue.
    let (yolo_client, mut yolo_in, mut yolo_out) = make_duplex_pair();
    let mut yolo_agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::None))
        .expect("construct yolo ACP agent");
    yolo_agent.set_acp_client(yolo_client);
    let (yolo_ask_queue, mut yolo_ask_rx) = AskQueue::channel();
    yolo_agent.set_ask_queue(Some(yolo_ask_queue));

    let yolo_server = tokio::spawn(async move {
        handle_init_and_session_new(&mut yolo_in, &mut yolo_out, "sess-yolo", "model-a").await;
        let prompt = read_json_line(&mut yolo_in).await.expect("yolo prompt");
        send_json_line(
            &mut yolo_out,
            &json!({
                "jsonrpc": "2.0",
                "id": 100,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sess-yolo",
                    "toolCall": { "title": "Run shell" },
                    "options": [
                        { "optionId": "deny-1", "name": "Reject once", "kind": "reject_once" },
                        {
                            "optionId": "allow-always",
                            "name": "Allow always",
                            "kind": "allow_always"
                        }
                    ]
                }
            }),
        )
        .await;
        let perm_reply = read_json_line(&mut yolo_in)
            .await
            .expect("yolo permission reply");
        assert_eq!(perm_reply["id"], 100);
        assert_eq!(perm_reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(perm_reply["result"]["outcome"]["optionId"], "allow-always");

        send_json_line(
            &mut yolo_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    mailbox.send(Envelope::user(Steer::plain("run shell")));
    yolo_agent
        .run(Arc::clone(&mailbox), |_| {})
        .await
        .expect("yolo permission turn succeeds");
    assert!(
        yolo_ask_rx.try_recv().is_err(),
        "yolo mode must not prompt AskQueue"
    );
    yolo_server.await.expect("yolo server clean");
}

#[tokio::test]
async fn cancelling_an_in_flight_acp_turn_sends_session_cancel() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let (prompt_received_tx, prompt_received_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-cancel", "model-a")
            .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        let _ = prompt_received_tx.send(());

        // Expect a session/cancel notification when the turn task is aborted.
        let cancel = tokio::time::timeout(Duration::from_secs(5), read_json_line(&mut server_in))
            .await
            .expect("timed out waiting for session/cancel")
            .expect("cancel frame");
        assert_eq!(cancel["method"], "session/cancel");
        assert!(cancel.get("id").is_none(), "cancel must be a notification");
        assert_eq!(cancel["params"]["sessionId"], "sess-cancel");
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("long running task")));

    let turn = tokio::spawn(async move {
        let _ = agent.run(mailbox, |_| {}).await;
    });

    prompt_received_rx
        .await
        .expect("server received session/prompt");
    turn.abort();
    let _ = turn.await;

    server.await.expect("server observed session/cancel");
}

/// An ACP agent that reports no cost leaves its own spend unknown — never $0,
/// and never the session total its `Usage` event still carries for the
/// session's figure.
#[tokio::test]
async fn an_acp_agents_own_cost_is_unknown_not_zero() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);
    // Other agents in the session have spent already.
    agent.set_session_cost(0.5);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-cost", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": { "inputTokens": 900, "outputTokens": 30 }
                }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("price me")));
    let mut usage = hrdr_agent::AgentUsage::default();
    agent
        .run(Arc::clone(&mailbox), |ev| usage.record_event(ev.event()))
        .await
        .expect("the turn succeeds");
    server.await.expect("server task clean");

    assert_eq!(usage.tokens_in, 900, "the turn's usage was folded");
    assert_eq!(usage.cost_usd, 0.5, "the session total is still carried");
    assert_eq!(usage.own_cost_usd, 0.0, "no price was reported");
    assert!(
        usage.own_cost_partial,
        "the ACP agent's own cost is unknown, not $0"
    );
}

#[test]
fn command_code_api_and_acp_presets_resolve_in_config() {
    assert!(BUILTIN_PROVIDERS.contains(&"command-code"));

    let cfg = AgentConfig::default();
    let api = cfg
        .resolve_provider("command-code")
        .expect("command-code API preset resolves");
    assert_eq!(api.base_url, "https://api.commandcode.ai/provider/v1");
    assert_eq!(api.key_env.as_deref(), Some("COMMAND_CODE_API_KEY"));
    assert!(api.remote);
    assert!(api.acp.is_none());
    assert_eq!(
        builtin_provider("command-code").map(|p| p.base_url),
        Some("https://api.commandcode.ai/provider/v1".to_string())
    );

    let acp_provider = cfg
        .resolve_provider("command-code-acp")
        .expect("command-code-acp resolves");
    let spec = acp_provider
        .acp
        .expect("command-code-acp resolves as an ACP spec");
    assert_eq!(spec.name, "command-code-acp");
    #[cfg(windows)]
    assert_eq!(spec.command, "cmdc");
    #[cfg(not(windows))]
    assert_eq!(spec.command, "cmd");
    assert_eq!(spec.args, vec!["acp".to_string()]);
    assert_eq!(
        cfg.resolve_acp_provider("command-code-acp"),
        Some(spec.clone())
    );
    assert!(builtin_acp_presets().contains(&spec));
}

#[tokio::test]
async fn acp_agent_resumes_persisted_session_via_session_load_and_applies_model() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    let persisted = PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-persisted".to_string(),
        reported_cost: Default::default(),
    };
    agent.set_acp_session_binding(Some(persisted.clone()));
    assert_eq!(agent.acp_session_binding(), Some(persisted.clone()));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        let init = read_json_line(&mut server_in).await.expect("initialize");
        assert_eq!(init["method"], "initialize");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": true },
                    "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
                }
            }),
        )
        .await;

        let load = read_json_line(&mut server_in).await.expect("session/load");
        assert_eq!(load["method"], "session/load");
        assert_eq!(load["params"]["sessionId"], "sess-persisted");
        // Replay notification sent during session/load must be dropped cleanly.
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-persisted",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "old replayed turn" }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": load["id"],
                "result": {
                    "models": {
                        "currentModelId": "model-old",
                        "availableModels": [
                            { "modelId": "model-old", "name": "Model Old" },
                            { "modelId": "model-a", "name": "Model A" }
                        ]
                    }
                }
            }),
        )
        .await;

        let set_model = read_json_line(&mut server_in)
            .await
            .expect("session/set_model");
        assert_eq!(set_model["method"], "session/set_model");
        assert_eq!(set_model["params"]["sessionId"], "sess-persisted");
        assert_eq!(set_model["params"]["modelId"], "model-a");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": set_model["id"],
                "result": {}
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "sess-persisted");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-persisted",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Resumed via load." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("continue work")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("resumed turn succeeds");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "Resumed via load."))
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t.contains("old replayed turn"))),
        "session/load replay notifications must not duplicate into AgentEvent::Text"
    );
    assert_eq!(agent.acp_session_binding(), Some(persisted));
    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_agent_prefers_session_resume_over_session_load_when_both_advertised() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    let persisted = PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-resume-pref".to_string(),
        reported_cost: Default::default(),
    };
    agent.set_acp_session_binding(Some(persisted.clone()));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        let init = read_json_line(&mut server_in).await.expect("initialize");
        assert_eq!(init["method"], "initialize");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": true,
                        "sessionCapabilities": { "resume": {} }
                    },
                    "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
                }
            }),
        )
        .await;

        let resume = read_json_line(&mut server_in)
            .await
            .expect("session/resume");
        assert_eq!(resume["method"], "session/resume");
        assert_eq!(resume["params"]["sessionId"], "sess-resume-pref");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": resume["id"],
                "result": {
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [
                            { "modelId": "model-a", "name": "Model A" }
                        ]
                    }
                }
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "sess-resume-pref");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-resume-pref",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Resumed via resume." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("continue")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("resume turn succeeds");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "Resumed via resume."))
    );
    assert_eq!(agent.acp_session_binding(), Some(persisted));
    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_agent_falls_back_to_session_new_when_session_load_returns_rpc_error() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_session_binding(Some(PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-expired".to_string(),
        reported_cost: Default::default(),
    }));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        let init = read_json_line(&mut server_in).await.expect("initialize");
        assert_eq!(init["method"], "initialize");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": true },
                    "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
                }
            }),
        )
        .await;

        let load = read_json_line(&mut server_in).await.expect("session/load");
        assert_eq!(load["method"], "session/load");
        assert_eq!(load["params"]["sessionId"], "sess-expired");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": load["id"],
                "error": { "code": -32001, "message": "session expired" }
            }),
        )
        .await;

        let created = read_json_line(&mut server_in).await.expect("session/new");
        assert_eq!(created["method"], "session/new");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": created["id"],
                "result": {
                    "sessionId": "sess-fresh",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [
                            { "modelId": "model-a", "name": "Model A" }
                        ]
                    }
                }
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "sess-fresh");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-fresh",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Fresh fallback." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("retry after expiry")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("fallback turn succeeds");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(msg) if msg.contains("session/load")))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "Fresh fallback."))
    );
    assert_eq!(
        agent.acp_session_binding(),
        Some(PersistedAcpSession {
            provider: "agy".to_string(),
            session_id: "sess-fresh".to_string(),
            reported_cost: Default::default(),
        })
    );
    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_agent_preserves_pending_binding_and_propagates_error_on_session_load_eof() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    let persisted = PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-eof".to_string(),
        reported_cost: Default::default(),
    };
    agent.set_acp_session_binding(Some(persisted.clone()));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        let init = read_json_line(&mut server_in).await.expect("initialize");
        assert_eq!(init["method"], "initialize");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": true },
                    "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
                }
            }),
        )
        .await;

        let load = read_json_line(&mut server_in).await.expect("session/load");
        assert_eq!(load["method"], "session/load");
        assert_eq!(load["params"]["sessionId"], "sess-eof");
        // Drop the server writer without replying to simulate a subprocess crash / transport EOF.
        drop(server_out);
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("resume after crash")));
    let mut events = Vec::new();
    let err = agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect_err("transport EOF during session/load must propagate");

    assert!(
        err.to_string().contains("EOF") || err.to_string().contains("transport closed"),
        "expected transport-closed error, got: {err}"
    );
    assert!(
        !events.iter().any(
            |e| matches!(e, AgentEvent::Notice(msg) if msg.contains("starting a fresh session"))
        ),
        "transport EOF must not emit a fallback notice: {events:?}"
    );
    assert_eq!(
        agent.acp_session_binding(),
        Some(persisted),
        "transport EOF must preserve pending ACP session binding for retry"
    );
    server.await.expect("server task clean");
}

#[tokio::test]
async fn acp_agent_passes_hrdr_mcp_bridge_user_mcp_servers_and_antigravity_prompt_append() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut cfg = acp_agent_config("agy://model-a", SandboxMode::Write);
    cfg.subagents = true;
    let mut env = HashMap::new();
    env.insert("FOO".to_string(), "bar".to_string());
    cfg.mcp.push(McpServerConfig {
        name: "docs".to_string(),
        command: Some("docs-mcp".to_string()),
        args: vec!["--stdio".to_string()],
        env,
        url: None,
        transport: None,
        headers: HashMap::new(),
        disabled: false,
    });
    let mut agent = Agent::new(cfg).expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        let init = read_json_line(&mut server_in).await.expect("initialize");
        assert_eq!(init["method"], "initialize");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "mcpCapabilities": { "http": true },
                        "_meta": {
                            "antigravity": {
                                "systemPrompt": { "append": true }
                            }
                        }
                    },
                    "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
                }
            }),
        )
        .await;

        let created = read_json_line(&mut server_in).await.expect("session/new");
        assert_eq!(created["method"], "session/new");
        let mcp_servers = created["params"]["mcpServers"]
            .as_array()
            .expect("mcpServers array");
        assert_eq!(mcp_servers.len(), 2);

        let hrdr_entry = &mcp_servers[0];
        assert_eq!(hrdr_entry["type"], "http");
        assert_eq!(hrdr_entry["name"], "hrdr");
        let bridge_url = hrdr_entry["url"].as_str().expect("bridge url").to_string();
        assert!(bridge_url.starts_with("http://127.0.0.1:") && bridge_url.ends_with("/mcp"));
        assert_eq!(hrdr_entry["headers"][0]["name"], "Authorization");
        let bridge_auth = hrdr_entry["headers"][0]["value"]
            .as_str()
            .expect("bridge auth header")
            .to_string();
        assert!(bridge_auth.starts_with("Bearer "));

        let docs_entry = &mcp_servers[1];
        assert_eq!(
            *docs_entry,
            json!({
                "name": "docs",
                "command": "docs-mcp",
                "args": ["--stdio"],
                "env": [{ "name": "FOO", "value": "bar" }]
            })
        );

        let append_prompt = created["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
            .as_str()
            .expect("antigravity systemPrompt append");
        assert!(
            append_prompt.contains("hrdr") && append_prompt.contains("agent"),
            "append hint should describe bridged hrdr tools: {append_prompt}"
        );

        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": created["id"],
                "result": {
                    "sessionId": "sess-mcp",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [
                            { "modelId": "model-a", "name": "Model A" }
                        ]
                    }
                }
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");

        // Call tools/list on the live loopback MCP bridge during the turn.
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build reqwest client");
        let resp = http
            .post(&bridge_url)
            .header("Authorization", &bridge_auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list"
            }))
            .send()
            .await
            .expect("bridge tools/list request");
        assert_eq!(resp.status().as_u16(), 200);
        let body: Value = resp.json().await.expect("bridge tools/list json");
        let tool_names: Vec<&str> = body["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            tool_names.contains(&"agent"),
            "expected `agent` in bridged tools: {tool_names:?}"
        );
        assert!(
            !tool_names.contains(&"read"),
            "non-bridged `read` tool must not be exposed: {tool_names:?}"
        );

        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-mcp",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Bridge verified." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("check mcp bridge")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("ACP turn with MCP bridge succeeds");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "Bridge verified."))
    );
    server.await.expect("server task clean");
}

/// A jailed ACP agent never spawns its provider: the ACP server runs its own
/// agent binary and tools outside hrdr's jail, so the turn fails with the jail
/// reason that tells the user to pick another model.
#[tokio::test]
async fn a_jailed_acp_agent_refuses_the_turn_with_the_jail_reason() {
    let mut agent = Agent::new(jailed_acp_agent_config()).expect("construct jailed ACP agent");

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("audit")));
    let mut events = Vec::new();
    let err = agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect_err("a jailed ACP turn is refused");
    assert_eq!(
        err.to_string(),
        "ACP provider 'probe' runs its own agent outside hrdr's jail — pick another model."
    );
}

/// Resuming a saved ACP session in jail does not bypass the spawn gate either:
/// the pending `session/resume` waits for the same refused spawn.
#[tokio::test]
async fn a_resumed_jailed_acp_session_refuses_to_spawn() {
    let mut agent = Agent::new(jailed_acp_agent_config()).expect("construct jailed ACP agent");
    agent.set_acp_session_binding(Some(PersistedAcpSession {
        provider: "probe".to_string(),
        session_id: "sess-saved".to_string(),
        reported_cost: Default::default(),
    }));

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("audit")));
    let mut events = Vec::new();
    let err = agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect_err("a jailed resumed ACP turn is refused");
    assert_eq!(
        err.to_string(),
        "ACP provider 'probe' runs its own agent outside hrdr's jail — pick another model."
    );
}

#[tokio::test]
async fn acp_agent_syncs_plan_commands_modes_tool_diffs_and_set_mode() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        let init = read_json_line(&mut server_in).await.expect("initialize");
        assert_eq!(init["method"], "initialize");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {},
                    "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
                }
            }),
        )
        .await;

        let created = read_json_line(&mut server_in).await.expect("session/new");
        assert_eq!(created["method"], "session/new");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": created["id"],
                "result": {
                    "sessionId": "sess-parity",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [
                            { "modelId": "model-a", "name": "Model A" }
                        ]
                    },
                    "modes": {
                        "currentModeId": "default",
                        "availableModes": [
                            { "id": "default", "name": "Default" },
                            { "id": "auto", "name": "Auto" },
                            { "id": "plan", "name": "Plan" }
                        ]
                    }
                }
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");

        // Emit Plan -> populates native TODOs.
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-parity",
                    "update": {
                        "sessionUpdate": "plan",
                        "entries": [
                            { "content": "Read file", "status": "completed" },
                            { "content": "Apply patch", "status": "in_progress" },
                            { "content": "Verify", "status": "pending" }
                        ]
                    }
                }
            }),
        )
        .await;

        // Emit AvailableCommandsUpdate -> populates acp_available_commands().
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-parity",
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [
                            { "name": "compact", "description": "Compact context" },
                            { "name": "plan", "description": "Enter planning mode" }
                        ]
                    }
                }
            }),
        )
        .await;

        // Emit CurrentModeUpdate -> updates acp_modes().current_mode_id.
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-parity",
                    "update": {
                        "sessionUpdate": "current_mode_update",
                        "currentModeId": "auto"
                    }
                }
            }),
        )
        .await;

        // Emit ToolCall with locations fallback and ToolCallUpdate with diff content.
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-parity",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-diff",
                        "title": "Edit",
                        "locations": [{ "path": "src/app.rs", "line": 7 }]
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-parity",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-diff",
                        "status": "completed",
                        "content": [{
                            "type": "diff",
                            "path": "src/app.rs",
                            "oldText": "old line\n",
                            "newText": "new line\n"
                        }]
                    }
                }
            }),
        )
        .await;

        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-parity",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Done." }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;

        // Expect session/set_mode after the turn.
        let set_mode = read_json_line(&mut server_in)
            .await
            .expect("session/set_mode");
        assert_eq!(set_mode["method"], "session/set_mode");
        assert_eq!(set_mode["params"]["sessionId"], "sess-parity");
        assert_eq!(set_mode["params"]["modeId"], "plan");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": set_mode["id"],
                "result": {}
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("run parity test")));
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect("ACP parity turn succeeds");

    // 1. Plan populated agent.todos() and emitted TodoUpdated.
    let todos = agent.todos().lock().unwrap().clone();
    assert_eq!(todos.len(), 3);
    assert_eq!(todos[0].content, "Read file");
    assert_eq!(todos[0].status, "completed");
    assert_eq!(todos[1].content, "Apply patch");
    assert_eq!(todos[1].status, "in_progress");
    assert_eq!(todos[2].content, "Verify");
    assert_eq!(todos[2].status, "pending");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TodoUpdated(list) if list.len() == 3))
    );

    // 2. AvailableCommandsUpdate populated acp_available_commands().
    let cmds = agent.acp_available_commands();
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0].name, "compact");
    assert_eq!(cmds[1].name, "plan");

    // 3. CurrentModeUpdate updated acp_modes().
    let modes = agent.acp_modes().expect("modes state present");
    assert_eq!(modes.current_mode_id.as_deref(), Some("auto"));
    assert_eq!(modes.available_modes.len(), 3);

    // 4. ToolCall locations fallback and ToolCallUpdate diff rendering.
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolStart { id, args, .. } if id == "tc-diff" && args == "src/app.rs:7"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolEnd { id, result, ok: true, .. }
            if id == "tc-diff"
                && result.contains("--- a/src/app.rs")
                && result.contains("-old line")
                && result.contains("+new line")
    )));

    // 5. set_acp_mode sends session/set_mode and updates local mode state.
    agent
        .set_acp_mode("plan")
        .await
        .expect("set_acp_mode succeeds");
    assert_eq!(
        agent.acp_modes().and_then(|m| m.current_mode_id),
        Some("plan".to_string())
    );

    server.await.expect("server task clean");
}

/// The Quotas and Limits RFD's "Example" snapshot: a subscription whose 5-hour
/// window is used up, beside an extra-usage pool.
fn rfd_example_quota() -> Value {
    json!({
        "pools": [
            {
                "poolId": "plan",
                "label": "Plan usage",
                "state": "exhausted",
                "meters": [
                    {
                        "meterId": "five_hour",
                        "label": "5-hour limit",
                        "usedPercent": 100,
                        "window": "PT5H",
                        "resetsAt": "2026-10-06T18:00:00Z",
                        "status": "exceeded"
                    },
                    {
                        "meterId": "seven_day",
                        "label": "Weekly limit",
                        "usedPercent": 64,
                        "window": "P7D",
                        "resetsAt": "2026-10-09T09:00:00Z",
                        "status": "ok"
                    }
                ]
            },
            {
                "poolId": "extra_usage",
                "label": "Extra usage",
                "state": "available",
                "meters": [
                    {
                        "meterId": "monthly_cap",
                        "label": "Monthly spend limit",
                        "used": 12.4,
                        "limit": 50,
                        "unit": "USD",
                        "usedPercent": 24.8,
                        "resetsAt": "2026-11-01T00:00:00Z",
                        "status": "ok"
                    }
                ]
            }
        ]
    })
}

/// The RFD's Codex mapping example: a `codex` pool and a `credits` pool.
fn rfd_codex_quota() -> Value {
    json!({
        "pools": [
            {
                "poolId": "codex",
                "state": "available",
                "meters": [
                    {
                        "meterId": "primary",
                        "usedPercent": 42,
                        "window": "PT5H",
                        "resetsAt": "2026-10-06T18:00:00Z"
                    },
                    {
                        "meterId": "secondary",
                        "usedPercent": 17,
                        "window": "P7D",
                        "resetsAt": "2026-10-11T09:00:00Z"
                    }
                ]
            },
            {
                "poolId": "credits",
                "label": "Credits",
                "state": "available",
                "meters": [
                    { "meterId": "balance", "remaining": 118.5, "unit": "credits" },
                    {
                        "meterId": "spend_cap",
                        "label": "Monthly spend limit",
                        "used": 31.5,
                        "limit": 150,
                        "unit": "credits",
                        "window": "P1M"
                    }
                ]
            }
        ]
    })
}

/// Answer `initialize` advertising `quota: {}`, then the `quota/status` hrdr
/// must send next with `snapshot`, then `session/new`.
async fn handle_init_quota_and_session_new<R, W>(
    server_in: &mut R,
    server_out: &mut W,
    session_id: &str,
    snapshot: Value,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init = read_json_line(server_in).await.expect("initialize request");
    assert_eq!(init["method"], "initialize");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": init["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": { "quota": {} },
                "agentInfo": { "name": "fake-quota-acp", "version": "1.0.0" }
            }
        }),
    )
    .await;

    let status = read_json_line(server_in)
        .await
        .expect("quota/status request");
    assert_eq!(status["method"], "quota/status", "{status}");
    send_json_line(
        server_out,
        &json!({ "jsonrpc": "2.0", "id": status["id"], "result": snapshot }),
    )
    .await;

    let created = read_json_line(server_in)
        .await
        .expect("session/new request");
    assert_eq!(created["method"], "session/new");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": created["id"],
            "result": {
                "sessionId": session_id,
                "models": {
                    "currentModelId": "opus",
                    "availableModels": [{ "modelId": "opus", "name": "Opus" }]
                }
            }
        }),
    )
    .await;
}

/// An agent that does not advertise `quota` is never sent `quota/status`
/// (`handle_init_and_session_new` asserts `session/new` follows `initialize`),
/// and its session holds no quota.
#[tokio::test]
async fn an_acp_agent_without_the_quota_capability_gets_no_quota_request() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-noquota", "model-a")
            .await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("hello")));
    agent
        .run(Arc::clone(&mailbox), |_| {})
        .await
        .expect("the turn succeeds");
    server.await.expect("server task clean");

    let quota = agent.acp_quota().expect("a live ACP session");
    assert_eq!(quota.cached().pools, None);
    // A `/usage` refresh asks nothing either.
    assert_eq!(quota.refresh().await.pools, None);
}

/// An agent advertising `quota` is asked after `initialize`, and a
/// `quota/status_update` pushed mid-turn replaces the whole snapshot.
#[tokio::test]
async fn an_acp_agents_quota_arrives_after_initialize_and_a_mid_turn_push_replaces_it() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("claude-acp://opus", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(Arc::clone(&client));

    let (pushed_tx, pushed_rx) = tokio::sync::oneshot::channel::<()>();
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<Vec<String>>();
    let server = tokio::spawn(async move {
        handle_init_quota_and_session_new(
            &mut server_in,
            &mut server_out,
            "sess-quota",
            rfd_codex_quota(),
        )
        .await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "quota/status_update",
                "params": rfd_example_quota()
            }),
        )
        .await;
        let _ = pushed_tx.send(());
        // Hold the turn open until the test has seen the push land.
        let seen = seen_rx.await.expect("test saw the push");
        assert_eq!(seen, ["plan", "extra_usage"]);
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let watcher = tokio::spawn(async move {
        pushed_rx.await.expect("server pushed");
        let ids = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = client.quota_snapshot()
                    && status.pools.first().is_some_and(|p| p.id == "plan")
                {
                    return status.pools.iter().map(|p| p.id.clone()).collect();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the mid-turn push lands while the prompt is in flight");
        let _ = seen_tx.send(ids);
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("how much is left?")));
    agent
        .run(Arc::clone(&mailbox), |_| {})
        .await
        .expect("the turn succeeds");
    server.await.expect("server task clean");
    watcher.await.expect("watcher clean");

    let live = agent.acp_quota().expect("a live ACP session").cached();
    let pools = live.pools.expect("the pushed snapshot");
    let ids: Vec<&str> = pools.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        ["plan", "extra_usage"],
        "the push replaced the codex/credits snapshot whole"
    );
    assert_eq!(pools[0].meters[0].window_secs, Some(5 * 3600));
    assert!(live.received_at.is_some());
}

/// A `-32003` reply to `session/prompt` (the RFD's v1 example) is a turn error
/// naming the pool, the meter and the reset. The session survives it with the
/// turn's mode, commands and context window applied and its open tool call
/// settled, and the next turn runs on that same session.
#[tokio::test]
async fn a_quota_exceeded_reply_is_a_turn_error_and_the_next_turn_reuses_the_session() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("claude-acp://opus", SandboxMode::Write))
        .expect("construct ACP agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        handle_init_quota_and_session_new(
            &mut server_in,
            &mut server_out,
            "sess-exceeded",
            rfd_example_quota(),
        )
        .await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        for update in [
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-q",
                "title": "Run tests",
                "kind": "execute",
                "status": "in_progress"
            }),
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
            json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [{ "name": "compact", "description": "Compact" }]
            }),
            json!({ "sessionUpdate": "usage_update", "used": 1000, "size": 200000 }),
        ] {
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": "sess-exceeded", "update": update }
                }),
            )
            .await;
        }
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "error": {
                    "code": -32003,
                    "message": "5-hour limit reached",
                    "data": {
                        "poolId": "plan",
                        "meterId": "five_hour",
                        "resetsAt": "2026-10-06T18:00:00Z"
                    }
                }
            }),
        )
        .await;

        // The next turn goes straight to `session/prompt` on the same session.
        let next = read_json_line(&mut server_in).await.expect("second prompt");
        assert_eq!(next["method"], "session/prompt", "{next}");
        assert_eq!(next["params"]["sessionId"], "sess-exceeded");
        send_json_line(
            &mut server_out,
            &json!({ "jsonrpc": "2.0", "id": next["id"], "result": { "stopReason": "end_turn" } }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("one more")));
    let mut events = Vec::new();
    let err = agent
        .run(Arc::clone(&mailbox), |ev| events.push(ev.into_event()))
        .await
        .expect_err("a spent quota fails the turn");

    assert_eq!(
        err.to_string(),
        "ACP quota exceeded: 5-hour limit reached (pool Plan usage (`plan`), \
         meter 5-hour limit (`five_hour`), resets 2026-10-06T18:00:00Z)"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolEnd { id, ok: false, .. } if id == "call-q"
        )),
        "the open tool call is settled as failed: {events:?}"
    );
    assert_eq!(
        agent.acp_modes().and_then(|m| m.current_mode_id).as_deref(),
        Some("plan")
    );
    let commands: Vec<String> = agent
        .acp_available_commands()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(commands, ["compact"]);
    assert_eq!(agent.context_window(), Some(200_000));
    assert!(
        agent.acp_quota().is_some(),
        "a quota error is not a broken transport: the session stays"
    );

    mailbox.send(Envelope::user(Steer::plain("after the reset")));
    agent
        .run(Arc::clone(&mailbox), |_| {})
        .await
        .expect("the second turn runs on the kept session");
    server.await.expect("server task clean");
}

/// An agent on a custom ACP provider named `provider`, billed as `billing`,
/// with the session's cost capped at `max_cost`.
fn billed_acp_agent(provider: &str, billing: hrdr_agent::acp::AcpBilling, max_cost: f64) -> Agent {
    let mut cfg = acp_agent_config(&format!("{provider}://model-a"), SandboxMode::Write);
    cfg.max_cost = Some(max_cost);
    cfg.providers.insert(
        provider.to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("never-spawned".to_string()),
            billing: Some(billing),
            ..Default::default()
        },
    );
    Agent::new(cfg).expect("construct ACP agent")
}

/// Answer one `session/prompt` on `session_id`, first sending a
/// `usage_update` per `(amount, currency)` in `costs`: the session's
/// cumulative cost, as the ACP cost RFD sends it.
async fn answer_prompt_with_costs<R, W>(
    server_in: &mut R,
    server_out: &mut W,
    session_id: &str,
    costs: &[(f64, &str)],
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let prompt = read_json_line(server_in).await.expect("prompt");
    assert_eq!(prompt["method"], "session/prompt");
    for (amount, currency) in costs {
        send_json_line(
            server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1000,
                        "size": 200000,
                        "cost": { "amount": amount, "currency": currency }
                    }
                }
            }),
        )
        .await;
    }
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": prompt["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 1000, "outputTokens": 10 }
            }
        }),
    )
    .await;
}

/// One turn of `agent`, its `Usage` events folded into `usage`.
async fn run_turn(agent: &mut Agent, usage: &mut hrdr_agent::AgentUsage) -> anyhow::Result<()> {
    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("go")));
    agent
        .run(mailbox, |ev| usage.record_event(ev.event()))
        .await
}

/// The ledger's `cost_usd` for `provider`, summed over every entry.
fn ledger_cost(provider: &str) -> f64 {
    std::fs::read_to_string(hrdr_agent::usage_ledger_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<hrdr_agent::UsageLedgerEntry>(line).ok())
        .filter(|entry| entry.provider == provider)
        .map(|entry| entry.cost_usd)
        .sum()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// A metered agent's reported cost is real spend: each turn's delta of the
/// cumulative cost reaches the session cost, the ledger and the `max_cost`
/// cap; another currency is never summed with USD, and a new session counts
/// from its own start.
#[tokio::test]
async fn a_metered_acp_agents_cost_is_session_spend_ledger_cost_and_capped() {
    const PROVIDER: &str = "s5-metered-acp";
    let mut agent = billed_acp_agent(PROVIDER, hrdr_agent::acp::AcpBilling::Metered, 2.0);
    let mut usage = hrdr_agent::AgentUsage::default();

    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-a", "model-a").await;
        answer_prompt_with_costs(
            &mut server_in,
            &mut server_out,
            "sess-a",
            &[(0.25, "USD"), (0.40, "USD")],
        )
        .await;
        answer_prompt_with_costs(
            &mut server_in,
            &mut server_out,
            "sess-a",
            &[(0.5, "EUR"), (1.0, "USD")],
        )
        .await;
    });
    run_turn(&mut agent, &mut usage).await.expect("turn 1");
    assert!(
        close(agent.session_cost(), 0.40),
        "{}",
        agent.session_cost()
    );
    run_turn(&mut agent, &mut usage).await.expect("turn 2");
    server.await.expect("server a");
    assert!(
        close(agent.session_cost(), 1.0),
        "the second turn adds only its delta, and no EUR: {}",
        agent.session_cost()
    );
    assert!(close(usage.cost_usd, 1.0), "{}", usage.cost_usd);
    assert!(close(usage.own_cost_usd, 1.0), "{}", usage.own_cost_usd);
    assert!(!usage.own_cost_partial, "every turn was priced");
    assert!(
        close(ledger_cost(PROVIDER), 1.0),
        "{}",
        ledger_cost(PROVIDER)
    );

    // A new session: its cumulative 1.20 is all new cost, not 0.20 more.
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-b", "model-a").await;
        answer_prompt_with_costs(&mut server_in, &mut server_out, "sess-b", &[(1.2, "USD")]).await;
        // The capped turn sends no prompt.
        assert!(read_json_line(&mut server_in).await.is_none());
    });
    run_turn(&mut agent, &mut usage).await.expect("turn 3");
    assert!(close(agent.session_cost(), 2.2), "{}", agent.session_cost());
    assert!(
        close(ledger_cost(PROVIDER), 2.2),
        "{}",
        ledger_cost(PROVIDER)
    );

    let error = run_turn(&mut agent, &mut usage)
        .await
        .expect_err("the cap stops a metered agent");
    assert!(
        error.to_string().contains("cost budget exhausted"),
        "{error}"
    );
    drop(agent);
    server.await.expect("server b");
}

/// A subscription agent's reported cost is "API-equivalent": it reaches
/// neither the session cost, nor the ledger, nor the `max_cost` cap.
#[tokio::test]
async fn a_subscription_acp_agents_cost_is_not_spend() {
    const PROVIDER: &str = "s5-subscription-acp";
    let mut agent = billed_acp_agent(PROVIDER, hrdr_agent::acp::AcpBilling::Subscription, 0.5);
    let mut usage = hrdr_agent::AgentUsage::default();

    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-s", "model-a").await;
        answer_prompt_with_costs(&mut server_in, &mut server_out, "sess-s", &[(1.0, "USD")]).await;
        answer_prompt_with_costs(&mut server_in, &mut server_out, "sess-s", &[(3.0, "USD")]).await;
    });
    run_turn(&mut agent, &mut usage).await.expect("turn 1");
    run_turn(&mut agent, &mut usage)
        .await
        .expect("past the cap's figure, the turn still runs: nothing was counted");
    server.await.expect("server");

    assert_eq!(agent.session_cost(), 0.0);
    assert_eq!(usage.cost_usd, 0.0);
    assert!(usage.own_cost_partial, "its own spend is unknown, not $0");
    assert_eq!(ledger_cost(PROVIDER), 0.0);
    assert!(usage.tokens_in > 0, "the turns themselves were recorded");
    let quota = agent.acp_quota().expect("live session");
    assert_eq!(
        quota.cached().session_cost.get("USD"),
        Some(&3.0),
        "the card still shows the agent's figure"
    );
}

/// Send one `session/update` carrying `update` on `session_id`.
async fn send_update<W: AsyncWrite + Unpin>(server_out: &mut W, session_id: &str, update: Value) {
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": session_id, "update": update }
        }),
    )
    .await;
}

fn cost_update(amount: f64) -> Value {
    json!({
        "sessionUpdate": "usage_update",
        "used": 1000,
        "size": 200000,
        "cost": { "amount": amount, "currency": "USD" }
    })
}

/// A reattached session reports its whole stored cost again (OpenCode's is
/// the stored session's); the cost saved with its binding is already in the
/// restored session total, so only what the session adds is charged.
#[tokio::test]
async fn a_resumed_acp_session_charges_only_what_it_adds_to_its_saved_cost() {
    const PROVIDER: &str = "s5-resumed-acp";
    let mut agent = billed_acp_agent(PROVIDER, hrdr_agent::acp::AcpBilling::Metered, 10.0);
    // The restored session total already holds the saved session's spend.
    agent.set_session_cost(1.0);
    agent.set_acp_session_binding(Some(PersistedAcpSession {
        provider: PROVIDER.to_string(),
        session_id: "sess-saved".to_string(),
        reported_cost: std::collections::BTreeMap::from([("USD".to_string(), 1.0)]),
    }));
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        let init = read_json_line(&mut server_in).await.expect("initialize");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": true },
                    "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
                }
            }),
        )
        .await;
        let load = read_json_line(&mut server_in).await.expect("session/load");
        assert_eq!(load["method"], "session/load");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": load["id"],
                "result": { "models": { "currentModelId": "model-a", "availableModels": [] } }
            }),
        )
        .await;
        answer_prompt_with_costs(
            &mut server_in,
            &mut server_out,
            "sess-saved",
            &[(1.25, "USD")],
        )
        .await;
    });

    let mut usage = hrdr_agent::AgentUsage::default();
    run_turn(&mut agent, &mut usage).await.expect("turn");
    server.await.expect("server");
    assert!(
        close(agent.session_cost(), 1.25),
        "only the 0.25 the session added: {}",
        agent.session_cost()
    );
    assert!(
        close(ledger_cost(PROVIDER), 0.25),
        "{}",
        ledger_cost(PROVIDER)
    );
    assert_eq!(
        agent
            .acp_session_binding()
            .expect("binding")
            .reported_cost
            .get("USD"),
        Some(&1.25),
        "the binding saves the new total for the next resume"
    );
}

/// A turn whose transport dies after its agent reported a cost keeps that
/// cost: the session cost, the agent's own cost and the ledger all have it.
#[tokio::test]
async fn a_failed_acp_turn_keeps_the_cost_its_agent_reported() {
    const PROVIDER: &str = "s5-failed-acp";
    let mut agent = billed_acp_agent(PROVIDER, hrdr_agent::acp::AcpBilling::Metered, 10.0);
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-dies", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_update(&mut server_out, "sess-dies", cost_update(0.3)).await;
        // The agent dies mid-turn.
    });

    let mut usage = hrdr_agent::AgentUsage::default();
    run_turn(&mut agent, &mut usage)
        .await
        .expect_err("the transport closed");
    server.await.expect("server");
    assert!(close(agent.session_cost(), 0.3), "{}", agent.session_cost());
    assert!(close(usage.own_cost_usd, 0.3), "{}", usage.own_cost_usd);
    assert!(close(usage.cost_usd, 0.3), "{}", usage.cost_usd);
    assert_eq!(usage.tokens_in, 0, "a cost-only charge is no call");
    assert_eq!(
        usage.last_prompt_tokens, None,
        "a cost-only charge does not read as an empty context"
    );
    assert!(
        close(ledger_cost(PROVIDER), 0.3),
        "{}",
        ledger_cost(PROVIDER)
    );
}

/// A turn refused for a spent quota (`-32003`) keeps the cost its agent
/// reported before refusing.
#[tokio::test]
async fn a_quota_exceeded_acp_turn_keeps_the_cost_its_agent_reported() {
    const PROVIDER: &str = "s5-quota-acp";
    let mut agent = billed_acp_agent(PROVIDER, hrdr_agent::acp::AcpBilling::Metered, 10.0);
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-q", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        send_update(&mut server_out, "sess-q", cost_update(0.2)).await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "error": {
                    "code": -32003,
                    "message": "limit reached",
                    "data": { "poolId": "plan", "meterId": "five_hour" }
                }
            }),
        )
        .await;
        // Keep the transport open until the agent is done with it.
        let _ = read_json_line(&mut server_in).await;
    });

    let mut usage = hrdr_agent::AgentUsage::default();
    let error = run_turn(&mut agent, &mut usage)
        .await
        .expect_err("the quota refusal fails the turn");
    assert!(error.to_string().contains("limit reached"), "{error}");
    assert!(close(agent.session_cost(), 0.2), "{}", agent.session_cost());
    assert!(close(usage.own_cost_usd, 0.2), "{}", usage.own_cost_usd);
    assert!(
        close(ledger_cost(PROVIDER), 0.2),
        "{}",
        ledger_cost(PROVIDER)
    );
    drop(agent);
    server.await.expect("server");
}

/// A turn dropped mid-prompt (a cancel, `/clear`, a model switch, exit) keeps
/// the cost its agent had already reported, in the ledger as well.
#[tokio::test]
async fn a_dropped_acp_turn_keeps_the_cost_its_agent_reported() {
    const PROVIDER: &str = "s5-dropped-acp";
    let mut agent = billed_acp_agent(PROVIDER, hrdr_agent::acp::AcpBilling::Metered, 10.0);
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-drop", "model-a").await;
        let _prompt = read_json_line(&mut server_in).await.expect("prompt");
        send_update(&mut server_out, "sess-drop", cost_update(0.4)).await;
        // A chunk after the cost, so the turn has folded the cost once the
        // client sees the text.
        send_update(
            &mut server_out,
            "sess-drop",
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "working" }
            }),
        )
        .await;
        // Hold the turn open until the agent goes away.
        while read_json_line(&mut server_in).await.is_some() {}
    });

    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let turn = tokio::spawn(async move {
        let mailbox = Mailbox::new();
        mailbox.send(Envelope::user(Steer::plain("go")));
        let mut seen_tx = Some(seen_tx);
        let _ = agent
            .run(mailbox, |ev| {
                if matches!(ev.event(), AgentEvent::Text(_))
                    && let Some(tx) = seen_tx.take()
                {
                    let _ = tx.send(());
                }
            })
            .await;
    });
    seen_rx.await.expect("the turn saw the text");
    turn.abort();
    let _ = turn.await;
    server.await.expect("server");
    assert!(
        close(ledger_cost(PROVIDER), 0.4),
        "{}",
        ledger_cost(PROVIDER)
    );
}

/// A metered agent that reports no USD cost ran uncounted, so the session
/// total becomes a floor; a subscription's uncounted turn does not.
#[tokio::test]
async fn a_metered_acp_turn_without_a_usd_cost_makes_the_session_total_a_floor() {
    for (provider, billing, partial) in [
        (
            "s5-uncosted-metered",
            hrdr_agent::acp::AcpBilling::Metered,
            true,
        ),
        (
            "s5-uncosted-subscription",
            hrdr_agent::acp::AcpBilling::Subscription,
            false,
        ),
    ] {
        let mut agent = billed_acp_agent(provider, billing, 10.0);
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        agent.set_acp_client(client);
        let server = tokio::spawn(async move {
            handle_init_and_session_new(&mut server_in, &mut server_out, "sess-nc", "model-a")
                .await;
            // Gemini CLI's shape: context size, no cost; and a EUR cost, which
            // is never summed with USD.
            answer_prompt_with_costs(&mut server_in, &mut server_out, "sess-nc", &[(0.5, "EUR")])
                .await;
        });
        let mut usage = hrdr_agent::AgentUsage::default();
        run_turn(&mut agent, &mut usage).await.expect("turn");
        server.await.expect("server");
        assert_eq!(agent.session_cost_partial(), partial, "{provider}");
        assert_eq!(usage.cost_partial, partial, "{provider}");
        assert_eq!(agent.session_cost(), 0.0, "{provider}");
    }
}

/// A metered turn that fails before its agent does anything spent nothing,
/// so the session total stays exact rather than becoming a floor.
#[tokio::test]
async fn a_metered_acp_turn_that_fails_before_any_work_leaves_the_total_exact() {
    let mut agent = billed_acp_agent(
        "s5-idle-failed-acp",
        hrdr_agent::acp::AcpBilling::Metered,
        10.0,
    );
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-idle", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        // The agent dies before answering anything.
    });
    let mut usage = hrdr_agent::AgentUsage::default();
    run_turn(&mut agent, &mut usage)
        .await
        .expect_err("the transport closed");
    server.await.expect("server");
    assert!(!agent.session_cost_partial(), "nothing ran uncounted");
}

/// A custom ACP provider with no `billing` in config, and an optional cap.
fn unconfigured_acp_agent(provider: &str, max_cost: Option<f64>) -> Agent {
    let mut cfg = acp_agent_config(&format!("{provider}://model-a"), SandboxMode::Write);
    cfg.max_cost = max_cost;
    cfg.providers.insert(
        provider.to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("never-spawned".to_string()),
            ..Default::default()
        },
    );
    Agent::new(cfg).expect("construct ACP agent")
}

/// Initialize the fake agent advertising `agentCapabilities.auth.status`.
async fn init_with_auth_status_capability<R, W>(server_in: &mut R, server_out: &mut W)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init = read_json_line(server_in).await.expect("initialize request");
    assert_eq!(init["method"], "initialize");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": init["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": { "auth": { "status": {} } },
                "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
            }
        }),
    )
    .await;
}

/// Answer `session/new` on the next request and return its session id.
async fn answer_session_new<R, W>(server_in: &mut R, server_out: &mut W, session_id: &str)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let created = read_json_line(server_in)
        .await
        .expect("session/new request");
    assert_eq!(created["method"], "session/new");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": created["id"],
            "result": {
                "sessionId": session_id,
                "models": {
                    "currentModelId": "model-a",
                    "availableModels": [{ "modelId": "model-a", "name": "model-a" }]
                }
            }
        }),
    )
    .await;
}

/// With no configured `billing`, the agent's `auth/status` active account
/// (`_meta.claudeCode.kind: "account"`) detects a subscription: the turn runs
/// under a zero cost cap and its reported cost is not counted as spend.
#[tokio::test]
async fn an_unconfigured_acp_agents_auth_status_detects_a_subscription() {
    let mut agent = unconfigured_acp_agent("s5-detect-subscription", Some(0.0));
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        init_with_auth_status_capability(&mut server_in, &mut server_out).await;
        let request = read_json_line(&mut server_in).await.expect("auth/status");
        assert_eq!(request["method"], "auth/status");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {
                    "state": "authenticated",
                    "accounts": [{
                        "label": "Claude Max",
                        "active": true,
                        "_meta": { "claudeCode": { "kind": "account" } }
                    }]
                }
            }),
        )
        .await;
        answer_session_new(&mut server_in, &mut server_out, "sess-detect").await;
        answer_prompt_with_costs(
            &mut server_in,
            &mut server_out,
            "sess-detect",
            &[(1.0, "USD")],
        )
        .await;
    });
    let mut usage = hrdr_agent::AgentUsage::default();
    run_turn(&mut agent, &mut usage)
        .await
        .expect("the detected subscription is not capped as metered");
    server.await.expect("server");
    assert_eq!(agent.session_cost(), 0.0);
    assert_eq!(usage.cost_usd, 0.0);
    let quota = agent.acp_quota().expect("live session").cached();
    assert_eq!(
        quota.billing,
        Some(hrdr_agent::acp::AcpBilling::Subscription)
    );
    assert_eq!(
        quota.billing_source,
        Some(hrdr_agent::acp::AcpBillingSource::Detected)
    );
}

/// A later `_auth/status_update` re-applies the mapping: a session detected as
/// a subscription starts uncharged, a mid-turn switch to `api_key` makes the
/// cost reported after it metered spend, and the next turn stays metered.
#[tokio::test]
async fn an_auth_status_update_reapplies_detected_billing_between_turns() {
    const PROVIDER: &str = "s5-detect-reapply";
    let mut agent = unconfigured_acp_agent(PROVIDER, None);
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        init_with_auth_status_capability(&mut server_in, &mut server_out).await;
        let request = read_json_line(&mut server_in).await.expect("auth/status");
        assert_eq!(request["method"], "auth/status");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {
                    "state": "authenticated",
                    "accounts": [{
                        "label": "Claude Max",
                        "active": true,
                        "_meta": { "claudeCode": { "kind": "account" } }
                    }]
                }
            }),
        )
        .await;
        answer_session_new(&mut server_in, &mut server_out, "sess-reapply").await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt 1");
        assert_eq!(prompt["method"], "session/prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "_auth/status_update",
                "params": { "authStatus": { "kind": "api_key" } }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-reapply",
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1000,
                        "size": 200000,
                        "cost": { "amount": 1.0, "currency": "USD" }
                    }
                }
            }),
        )
        .await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
        answer_prompt_with_costs(
            &mut server_in,
            &mut server_out,
            "sess-reapply",
            &[(2.0, "USD")],
        )
        .await;
    });
    let mut usage = hrdr_agent::AgentUsage::default();
    run_turn(&mut agent, &mut usage).await.expect("turn 1");
    assert!(
        close(agent.session_cost(), 1.0),
        "turn 1's cost after the switch to api_key is metered spend: {}",
        agent.session_cost()
    );
    run_turn(&mut agent, &mut usage).await.expect("turn 2");
    server.await.expect("server");
    assert!(
        close(agent.session_cost(), 2.0),
        "turn 2's delta is metered spend too: {}",
        agent.session_cost()
    );
    assert!(close(ledger_cost(PROVIDER), 2.0));
    let quota = agent.acp_quota().expect("live session").cached();
    assert_eq!(quota.billing, Some(hrdr_agent::acp::AcpBilling::Metered));
    assert_eq!(
        quota.billing_source,
        Some(hrdr_agent::acp::AcpBillingSource::Detected)
    );
}

/// A mid-turn `_auth/status_update` switches the billing for the rest of the
/// same prompt: an early `usage_update` on a subscription is not charged and a
/// later one after the switch to `api_key` is metered spend.
#[tokio::test]
async fn a_mid_turn_auth_status_update_applies_to_later_cost_reports() {
    const PROVIDER: &str = "s5-detect-mid-turn";
    let mut agent = unconfigured_acp_agent(PROVIDER, None);
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let (marker_tx, marker_rx) = tokio::sync::oneshot::channel::<()>();
    let marker_tx = Arc::new(std::sync::Mutex::new(Some(marker_tx)));
    let server = tokio::spawn(async move {
        init_with_auth_status_capability(&mut server_in, &mut server_out).await;
        let request = read_json_line(&mut server_in).await.expect("auth/status");
        assert_eq!(request["method"], "auth/status");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {
                    "state": "authenticated",
                    "accounts": [{
                        "label": "Claude Max",
                        "active": true,
                        "_meta": { "claudeCode": { "kind": "account" } }
                    }]
                }
            }),
        )
        .await;
        answer_session_new(&mut server_in, &mut server_out, "sess-mid-turn").await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_update(&mut server_out, "sess-mid-turn", cost_update(1.0)).await;
        send_update(
            &mut server_out,
            "sess-mid-turn",
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "first cost folded" }
            }),
        )
        .await;
        marker_rx.await.expect("the first cost was folded");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "_auth/status_update",
                "params": { "authStatus": { "kind": "api_key" } }
            }),
        )
        .await;
        send_update(&mut server_out, "sess-mid-turn", cost_update(2.0)).await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
    });

    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("go")));
    let mut usage = hrdr_agent::AgentUsage::default();
    agent
        .run(Arc::clone(&mailbox), |ev| {
            usage.record_event(ev.event());
            if matches!(ev.event(), AgentEvent::Text(t) if t == "first cost folded")
                && let Some(tx) = marker_tx.lock().unwrap().take()
            {
                let _ = tx.send(());
            }
        })
        .await
        .expect("turn");
    server.await.expect("server");
    assert!(
        close(agent.session_cost(), 1.0),
        "only the delta after the switch is metered spend: {}",
        agent.session_cost()
    );
    assert!(close(usage.own_cost_usd, 1.0), "{}", usage.own_cost_usd);
    assert!(
        close(ledger_cost(PROVIDER), 1.0),
        "{}",
        ledger_cost(PROVIDER)
    );
    assert!(
        !usage.own_cost_partial,
        "the turn reported USD under metered billing"
    );
}

/// A configured `billing` always wins: no `auth/status` call is sent, and an
/// agent reporting `api_key` over `_auth/status_update` does not flip a
/// configured subscription into metered.
#[tokio::test]
async fn configured_billing_wins_over_a_reported_auth_kind() {
    let mut agent = billed_acp_agent(
        "s5-config-wins",
        hrdr_agent::acp::AcpBilling::Subscription,
        10.0,
    );
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        init_with_auth_status_capability(&mut server_in, &mut server_out).await;
        answer_session_new(&mut server_in, &mut server_out, "sess-config").await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "_auth/status_update",
                "params": { "authStatus": { "kind": "api_key" } }
            }),
        )
        .await;
        answer_prompt_with_costs(
            &mut server_in,
            &mut server_out,
            "sess-config",
            &[(1.0, "USD")],
        )
        .await;
    });
    let mut usage = hrdr_agent::AgentUsage::default();
    run_turn(&mut agent, &mut usage).await.expect("turn");
    server.await.expect("server");
    assert_eq!(agent.session_cost(), 0.0, "configured subscription wins");
    let quota = agent.acp_quota().expect("live session").cached();
    assert_eq!(
        quota.billing,
        Some(hrdr_agent::acp::AcpBilling::Subscription)
    );
    assert_eq!(
        quota.billing_source,
        Some(hrdr_agent::acp::AcpBillingSource::Configured)
    );
}
