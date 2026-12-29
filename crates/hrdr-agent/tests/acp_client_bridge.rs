//! Integration tests for the ACP client bridge: `_meta` forwarding on
//! `session/resume` and `session/load`, prompt `stopReason` notices, and
//! image-prompt capability gating.

extern crate hrdr_test_support;

mod common;

use common::{
    acp_agent_config, handle_init_and_session_new, make_duplex_pair, read_json_line, send_json_line,
};
use hrdr_agent::acp::{ACP_AUTH_REQUIRED_CODE, AcpAuthMethod, AcpBilling, AcpError};
use hrdr_agent::{Agent, AgentEvent, Envelope, Mailbox, PersistedAcpSession, Steer};
use hrdr_llm::{Attachment, MediaType};
use hrdr_tools::SandboxMode;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite};

/// Answer `initialize` with `agent_capabilities`.
async fn answer_initialize<R, W>(server_in: &mut R, server_out: &mut W, caps: Value)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init = read_json_line(server_in).await.expect("initialize");
    assert_eq!(init["method"], "initialize");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": init["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": caps,
                "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
            }
        }),
    )
    .await;
}

/// Answer the agent's `initialize` advertising `caps` and `authMethods`.
async fn answer_initialize_with_auth_methods<R, W>(
    server_in: &mut R,
    server_out: &mut W,
    caps: Value,
    auth_methods: Value,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init = read_json_line(server_in).await.expect("initialize");
    assert_eq!(init["method"], "initialize");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": init["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": caps,
                "agentInfo": { "name": "fake-acp", "version": "1.0.0" },
                "authMethods": auth_methods
            }
        }),
    )
    .await;
}

/// Run one turn on `agent` with `steer`, collecting every event even when the
/// turn returns an error.
async fn run_one_turn(
    agent: &mut Agent,
    steer: Steer,
    events: &mut Vec<AgentEvent>,
) -> anyhow::Result<()> {
    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(steer));
    agent.run(mailbox, |ev| events.push(ev.into_event())).await
}

/// Every `AgentEvent::Notice` emitted in `events`.
fn notices(events: &[AgentEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Notice(msg) => Some(msg.as_str()),
            _ => None,
        })
        .collect()
}

/// A PNG whose bytes are decided by `tag`, so two attachments differ.
fn png(tag: u8, name: &str) -> Attachment {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(std::iter::repeat_n(tag, 64));
    Attachment::new(bytes, MediaType::Png, name).expect("a valid png")
}

/// Attach a persisted session on a fresh agent whose server advertises `caps`,
/// asserting `attach_method` forwards the Antigravity `systemPrompt.append`
/// hint and that the turn then completes cleanly.
async fn assert_attach_forwards_prompt_append(caps: Value, attach_method: &'static str) {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent =
        Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write)).expect("construct agent");
    agent.set_acp_session_binding(Some(PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-persisted".to_string(),
        reported_cost: Default::default(),
    }));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize(&mut server_in, &mut server_out, caps).await;

        let attach = read_json_line(&mut server_in)
            .await
            .expect("session attach");
        assert_eq!(attach["method"], attach_method);
        assert_eq!(attach["params"]["sessionId"], "sess-persisted");
        let hint = attach["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
            .as_str()
            .expect("antigravity systemPrompt append forwarded on attach");
        assert!(
            hint.contains("hrdr"),
            "append hint should describe bridged hrdr tools: {hint}"
        );
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": attach["id"],
                "result": {
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [{ "modelId": "model-a", "name": "Model A" }]
                    }
                }
            }),
        )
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

    let mut events = Vec::new();
    run_one_turn(&mut agent, Steer::plain("continue"), &mut events)
        .await
        .expect("resumed turn succeeds");
    assert!(notices(&events).is_empty(), "{events:?}");
    server.await.expect("server task");
}

#[tokio::test]
async fn session_resume_forwards_the_antigravity_prompt_append_meta() {
    let caps = json!({
        "loadSession": true,
        "sessionCapabilities": { "resume": {} },
        "mcpCapabilities": { "http": true },
        "_meta": { "antigravity": { "systemPrompt": { "append": true } } }
    });
    assert_attach_forwards_prompt_append(caps, "session/resume").await;
}

#[tokio::test]
async fn session_load_forwards_the_antigravity_prompt_append_meta() {
    let caps = json!({
        "loadSession": true,
        "mcpCapabilities": { "http": true },
        "_meta": { "antigravity": { "systemPrompt": { "append": true } } }
    });
    assert_attach_forwards_prompt_append(caps, "session/load").await;
}

#[tokio::test]
async fn non_normal_stop_reasons_emit_a_notice_and_normal_ones_do_not() {
    let cases: [(&str, Option<&str>); 9] = [
        ("end_turn", None),
        ("", None),
        ("\u{200b}", None),
        ("end_turn\u{200b}", None),
        ("max_tokens", Some("ACP turn stopped early: max_tokens")),
        (
            "max_turn_requests",
            Some("ACP turn stopped early: max_turn_requests"),
        ),
        (
            "refusal",
            Some("ACP turn stopped: agent refused the request"),
        ),
        ("cancelled", Some("ACP turn stopped: cancelled by agent")),
        (
            "vendor_future_reason\nignored second line",
            Some("ACP turn stopped: vendor_future_reason"),
        ),
    ];
    for (stop_reason, expected) in cases {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let mut agent = Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write))
            .expect("construct agent");
        agent.set_acp_client(client);

        let server = tokio::spawn(async move {
            handle_init_and_session_new(&mut server_in, &mut server_out, "sess-stop", "model-a")
                .await;

            let prompt = read_json_line(&mut server_in).await.expect("prompt");
            assert_eq!(prompt["method"], "session/prompt");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt["id"],
                    "result": { "stopReason": stop_reason }
                }),
            )
            .await;
        });

        let mut events = Vec::new();
        run_one_turn(&mut agent, Steer::plain("go"), &mut events)
            .await
            .unwrap_or_else(|err| panic!("turn with stopReason {stop_reason:?}: {err:#}"));
        assert_eq!(
            notices(&events),
            expected.into_iter().collect::<Vec<_>>(),
            "stopReason {stop_reason:?}"
        );
        server.await.expect("server task");
    }
}

#[tokio::test]
async fn a_mid_turn_cap_cancel_reports_budget_cap_without_a_cancelled_notice() {
    const PROVIDER: &str = "acp-bridge-metered";
    let mut cfg = acp_agent_config(&format!("{PROVIDER}://model-a"), SandboxMode::Write);
    cfg.max_cost = Some(2.0);
    cfg.providers.insert(
        PROVIDER.to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("never-spawned".to_string()),
            billing: Some(AcpBilling::Metered),
            ..Default::default()
        },
    );
    let mut agent = Agent::new(cfg).expect("construct agent");
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize(&mut server_in, &mut server_out, json!({})).await;
        let created = read_json_line(&mut server_in).await.expect("session/new");
        assert_eq!(created["method"], "session/new");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": created["id"],
                "result": {
                    "sessionId": "sess-cap",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [{ "modelId": "model-a", "name": "Model A" }]
                    }
                }
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-cap",
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1000,
                        "size": 200000,
                        "cost": { "amount": 2.0, "currency": "USD" }
                    }
                }
            }),
        )
        .await;
        let cancel = read_json_line(&mut server_in)
            .await
            .expect("session/cancel");
        assert_eq!(cancel["method"], "session/cancel");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "cancelled" }
            }),
        )
        .await;
    });

    let mut events = Vec::new();
    let error = run_one_turn(&mut agent, Steer::plain("go"), &mut events)
        .await
        .expect_err("crossing the cap stops the turn");
    assert!(
        error
            .downcast_ref::<hrdr_agent::BudgetCapReached>()
            .is_some(),
        "{error:#}"
    );
    assert!(
        notices(&events).is_empty(),
        "a cap cancel must not also emit the agent's cancelled notice: {events:?}"
    );
    server.await.expect("server task");
}

/// Run one turn carrying `attachments` against an agent advertising `caps`,
/// asserting whether an image content block reaches `session/prompt`.
async fn run_image_turn(
    caps: Value,
    attachments: Vec<Attachment>,
    expect_image: bool,
) -> Vec<AgentEvent> {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent =
        Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write)).expect("construct agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize(&mut server_in, &mut server_out, caps).await;
        let created = read_json_line(&mut server_in).await.expect("session/new");
        assert_eq!(created["method"], "session/new");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": created["id"],
                "result": {
                    "sessionId": "sess-img",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [{ "modelId": "model-a", "name": "Model A" }]
                    }
                }
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        let blocks = prompt["params"]["prompt"]
            .as_array()
            .expect("prompt blocks");
        let images = blocks.iter().filter(|b| b["type"] == "image").count();
        assert_eq!(
            images,
            usize::from(expect_image),
            "prompt blocks: {blocks:?}"
        );
        assert!(
            blocks.iter().any(|b| b["type"] == "text"
                && b["text"].as_str().is_some_and(|t| t.contains("look here"))),
            "the text block survives: {blocks:?}"
        );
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

    let mut events = Vec::new();
    run_one_turn(
        &mut agent,
        Steer::plain("look here").with_attachments(attachments),
        &mut events,
    )
    .await
    .expect("turn succeeds");
    server.await.expect("server task");
    events
}

#[tokio::test]
async fn an_agent_without_image_prompt_support_strips_images_and_emits_a_notice() {
    let caps = json!({ "promptCapabilities": { "image": false } });

    let events = run_image_turn(caps.clone(), vec![png(1, "shot.png")], false).await;
    assert_eq!(
        notices(&events),
        vec!["ACP agent does not advertise image prompt support; omitted 1 image attachment"]
    );

    let events = run_image_turn(caps, vec![png(1, "one.png"), png(2, "two.png")], false).await;
    assert_eq!(
        notices(&events),
        vec!["ACP agent does not advertise image prompt support; omitted 2 image attachments"]
    );
}

#[tokio::test]
async fn an_image_only_turn_strips_images_and_sends_the_omission_on_the_wire() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent =
        Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write)).expect("construct agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize(
            &mut server_in,
            &mut server_out,
            json!({ "promptCapabilities": { "image": false } }),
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
                    "sessionId": "sess-img-only",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [{ "modelId": "model-a", "name": "Model A" }]
                    }
                }
            }),
        )
        .await;

        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        let blocks = prompt["params"]["prompt"]
            .as_array()
            .expect("prompt blocks");
        assert!(
            blocks.iter().all(|b| b["type"] != "image"),
            "no image block reaches the agent: {blocks:?}"
        );
        assert!(
            blocks.iter().any(|b| b["type"] == "text"
                && b["text"].as_str().is_some_and(|t| {
                    t == "[1 image attachment omitted: this ACP agent does not advertise image prompt support]"
                })),
            "the omission text block reaches the agent: {blocks:?}"
        );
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

    let mut events = Vec::new();
    run_one_turn(
        &mut agent,
        Steer::plain("").with_attachments(vec![png(1, "shot.png")]),
        &mut events,
    )
    .await
    .expect("turn succeeds");
    server.await.expect("server task");
    assert_eq!(
        notices(&events),
        vec!["ACP agent does not advertise image prompt support; omitted 1 image attachment"]
    );
}

#[tokio::test]
async fn images_are_sent_when_the_agent_omits_or_allows_image_prompts() {
    for caps in [
        json!({}),
        json!({ "promptCapabilities": { "image": true } }),
    ] {
        let events = run_image_turn(caps, vec![png(1, "shot.png")], true).await;
        assert!(notices(&events).is_empty(), "{events:?}");
    }
}

/// The auth methods the fake server advertises for the auth-required tests.
fn advertised_auth_methods() -> Value {
    json!([
        { "id": "oauth", "name": "Google login", "description": "Sign in with Google" },
        { "id": "api-key", "name": "api-key" }
    ])
}

/// Downcast a turn's error to the typed ACP auth-required error.
fn expect_auth_required(err: &anyhow::Error) -> (&str, &str, &[AcpAuthMethod]) {
    match err.downcast_ref::<AcpError>() {
        Some(AcpError::AuthRequired {
            provider,
            message,
            methods,
        }) => (provider.as_str(), message.as_str(), methods.as_slice()),
        _ => panic!("expected AcpError::AuthRequired, got: {err:#}"),
    }
}

#[tokio::test]
async fn session_new_auth_required_surfaces_the_provider_and_advertised_methods() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent =
        Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write)).expect("construct agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize_with_auth_methods(
            &mut server_in,
            &mut server_out,
            json!({}),
            advertised_auth_methods(),
        )
        .await;
        let created = read_json_line(&mut server_in).await.expect("session/new");
        assert_eq!(created["method"], "session/new");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": created["id"],
                "error": { "code": ACP_AUTH_REQUIRED_CODE, "message": "Authentication required" }
            }),
        )
        .await;
    });

    let mut events = Vec::new();
    let err = run_one_turn(&mut agent, Steer::plain("go"), &mut events)
        .await
        .expect_err("authRequired fails the turn");
    let rendered = err.to_string();
    let (provider, message, methods) = expect_auth_required(&err);
    assert_eq!(provider, "agy");
    assert_eq!(message, "Authentication required");
    assert_eq!(
        methods,
        &[
            AcpAuthMethod {
                id: "oauth".to_string(),
                name: "Google login".to_string(),
                description: Some("Sign in with Google".to_string()),
                meta: None,
            },
            AcpAuthMethod {
                id: "api-key".to_string(),
                name: "api-key".to_string(),
                description: None,
                meta: None,
            },
        ]
    );
    assert!(rendered.contains("'agy'"), "{rendered}");
    assert!(rendered.contains("Google login (oauth)"), "{rendered}");
    assert!(rendered.contains("api-key"), "{rendered}");
    server.await.expect("server task");
}

#[tokio::test]
async fn session_resume_auth_required_keeps_the_binding_instead_of_starting_a_session() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent =
        Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write)).expect("construct agent");
    let persisted = PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-saved".to_string(),
        reported_cost: Default::default(),
    };
    agent.set_acp_session_binding(Some(persisted.clone()));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize_with_auth_methods(
            &mut server_in,
            &mut server_out,
            json!({ "sessionCapabilities": { "resume": {} } }),
            advertised_auth_methods(),
        )
        .await;
        let resume = read_json_line(&mut server_in)
            .await
            .expect("session/resume");
        assert_eq!(resume["method"], "session/resume");
        assert_eq!(resume["params"]["sessionId"], "sess-saved");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": resume["id"],
                "error": { "code": ACP_AUTH_REQUIRED_CODE, "message": "Login first" }
            }),
        )
        .await;
        // No fallback `session/new` follows the authRequired reply.
        assert!(
            read_json_line(&mut server_in).await.is_none(),
            "an unauthenticated resume must not start a fresh session"
        );
    });

    let mut events = Vec::new();
    let err = run_one_turn(&mut agent, Steer::plain("continue"), &mut events)
        .await
        .expect_err("authRequired fails the resumed turn");
    let (provider, message, methods) = expect_auth_required(&err);
    assert_eq!(provider, "agy");
    assert_eq!(message, "Login first");
    assert_eq!(methods.len(), 2);
    assert_eq!(
        agent.acp_session_binding(),
        Some(persisted),
        "the pending binding survives an unauthenticated resume"
    );
    assert!(
        !notices(&events)
            .iter()
            .any(|notice| notice.contains("starting a fresh session")),
        "{events:?}"
    );
    drop(agent);
    server.await.expect("server task");
}

#[tokio::test]
async fn session_prompt_auth_required_uses_the_sessions_advertised_methods() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("claude-acp://model-a", SandboxMode::Write))
        .expect("construct agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize_with_auth_methods(
            &mut server_in,
            &mut server_out,
            json!({}),
            advertised_auth_methods(),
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
                    "sessionId": "sess-auth-prompt",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [{ "modelId": "model-a", "name": "Model A" }]
                    }
                }
            }),
        )
        .await;
        let prompt = read_json_line(&mut server_in)
            .await
            .expect("session/prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "error": { "code": ACP_AUTH_REQUIRED_CODE, "message": "Token expired" }
            }),
        )
        .await;
    });

    let mut events = Vec::new();
    let err = run_one_turn(&mut agent, Steer::plain("go"), &mut events)
        .await
        .expect_err("authRequired fails the prompt turn");
    let rendered = err.to_string();
    let (provider, message, methods) = expect_auth_required(&err);
    assert_eq!(provider, "claude-acp");
    assert_eq!(message, "Token expired");
    assert_eq!(methods.len(), 2);
    assert_eq!(methods[0].id, "oauth");
    assert_eq!(methods[1].id, "api-key");
    assert!(rendered.contains("Google login (oauth)"), "{rendered}");
    assert!(rendered.contains("api-key"), "{rendered}");
    assert_eq!(
        agent.acp_session_binding(),
        Some(PersistedAcpSession {
            provider: "claude-acp".to_string(),
            session_id: "sess-auth-prompt".to_string(),
            reported_cost: Default::default(),
        }),
        "the live session and its binding survive an unauthenticated prompt"
    );
    server.await.expect("server task");
}

#[tokio::test]
async fn session_load_auth_required_keeps_the_binding_instead_of_starting_a_session() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent =
        Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write)).expect("construct agent");
    let persisted = PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-saved".to_string(),
        reported_cost: Default::default(),
    };
    agent.set_acp_session_binding(Some(persisted.clone()));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize_with_auth_methods(
            &mut server_in,
            &mut server_out,
            json!({ "loadSession": true }),
            advertised_auth_methods(),
        )
        .await;
        let load = read_json_line(&mut server_in).await.expect("session/load");
        assert_eq!(load["method"], "session/load");
        assert_eq!(load["params"]["sessionId"], "sess-saved");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": load["id"],
                "error": { "code": ACP_AUTH_REQUIRED_CODE, "message": "Login first" }
            }),
        )
        .await;
        // No fallback `session/new` follows the authRequired reply.
        assert!(
            read_json_line(&mut server_in).await.is_none(),
            "an unauthenticated load must not start a fresh session"
        );
    });

    let mut events = Vec::new();
    let err = run_one_turn(&mut agent, Steer::plain("continue"), &mut events)
        .await
        .expect_err("authRequired fails the loaded turn");
    let (provider, message, methods) = expect_auth_required(&err);
    assert_eq!(provider, "agy");
    assert_eq!(message, "Login first");
    assert_eq!(methods.len(), 2);
    assert_eq!(
        agent.acp_session_binding(),
        Some(persisted),
        "the pending binding survives an unauthenticated load"
    );
    assert!(
        !notices(&events)
            .iter()
            .any(|notice| notice.contains("starting a fresh session")),
        "{events:?}"
    );
    drop(agent);
    server.await.expect("server task");
}

#[tokio::test]
async fn session_set_model_after_resume_auth_required_keeps_the_binding() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent =
        Agent::new(acp_agent_config("agy://model-a", SandboxMode::Write)).expect("construct agent");
    let persisted = PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "sess-saved".to_string(),
        reported_cost: [("agy".to_string(), 1.25)].into_iter().collect(),
    };
    agent.set_acp_session_binding(Some(persisted.clone()));
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize_with_auth_methods(
            &mut server_in,
            &mut server_out,
            json!({ "sessionCapabilities": { "resume": {} } }),
            advertised_auth_methods(),
        )
        .await;
        let resume = read_json_line(&mut server_in)
            .await
            .expect("session/resume");
        assert_eq!(resume["method"], "session/resume");
        assert_eq!(resume["params"]["sessionId"], "sess-saved");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": resume["id"],
                "result": {
                    "models": {
                        "currentModelId": "model-b",
                        "availableModels": [
                            { "modelId": "model-a", "name": "Model A" },
                            { "modelId": "model-b", "name": "Model B" }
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
        assert_eq!(set_model["params"]["modelId"], "model-a");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": set_model["id"],
                "error": { "code": ACP_AUTH_REQUIRED_CODE, "message": "Login first" }
            }),
        )
        .await;
    });

    let mut events = Vec::new();
    let err = run_one_turn(&mut agent, Steer::plain("continue"), &mut events)
        .await
        .expect_err("authRequired fails the post-resume model switch");
    let (provider, message, methods) = expect_auth_required(&err);
    assert_eq!(provider, "agy");
    assert_eq!(message, "Login first");
    assert_eq!(methods.len(), 2);
    assert_eq!(
        agent.acp_session_binding(),
        Some(persisted),
        "the resumed binding survives an unauthenticated post-resume model switch"
    );
    drop(agent);
    server.await.expect("server task");
}

#[tokio::test]
async fn session_set_model_auth_required_keeps_the_live_session_binding() {
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    let mut agent = Agent::new(acp_agent_config("claude-acp://model-a", SandboxMode::Write))
        .expect("construct agent");
    agent.set_acp_client(client);

    let server = tokio::spawn(async move {
        answer_initialize_with_auth_methods(
            &mut server_in,
            &mut server_out,
            json!({}),
            advertised_auth_methods(),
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
                    "sessionId": "sess-auth-model",
                    "models": {
                        "currentModelId": "model-a",
                        "availableModels": [{ "modelId": "model-a", "name": "Model A" }]
                    }
                }
            }),
        )
        .await;
        let prompt = read_json_line(&mut server_in)
            .await
            .expect("session/prompt");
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
        let set_model = read_json_line(&mut server_in)
            .await
            .expect("session/set_model");
        assert_eq!(set_model["method"], "session/set_model");
        assert_eq!(set_model["params"]["modelId"], "model-b");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": set_model["id"],
                "error": { "code": ACP_AUTH_REQUIRED_CODE, "message": "Token expired" }
            }),
        )
        .await;
    });

    let mut events = Vec::new();
    run_one_turn(&mut agent, Steer::plain("go"), &mut events)
        .await
        .expect("first turn succeeds");
    agent
        .set_model_ref("claude-acp://model-b".parse().expect("model ref"))
        .expect("switch model");
    let err = run_one_turn(&mut agent, Steer::plain("go again"), &mut events)
        .await
        .expect_err("authRequired fails the model switch");
    let (provider, message, methods) = expect_auth_required(&err);
    assert_eq!(provider, "claude-acp");
    assert_eq!(message, "Token expired");
    assert_eq!(methods.len(), 2);
    assert_eq!(
        agent.acp_session_binding(),
        Some(PersistedAcpSession {
            provider: "claude-acp".to_string(),
            session_id: "sess-auth-model".to_string(),
            reported_cost: Default::default(),
        }),
        "the live session binding survives an unauthenticated model switch"
    );
    drop(agent);
    server.await.expect("server task");
}
