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
    AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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
        .run(Arc::clone(&mailbox), |ev| events2.push(ev))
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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

/// An ACP agent reports no per-call cost, so its own spend folds to unknown —
/// never to $0, and never to the session total its `Usage` event still carries
/// for the session's figure.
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
        .run(Arc::clone(&mailbox), |ev| usage.record_event(&ev))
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
        .await
        .expect("ACP turn with MCP bridge succeeds");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text(t) if t == "Bridge verified."))
    );
    server.await.expect("server task clean");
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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
        .run(Arc::clone(&mailbox), |ev| events.push(ev))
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
