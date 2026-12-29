//! End-to-end tests for `max_cost` on ACP providers: the preflight refusal of a
//! metered agent known to report no cost, and the mid-turn cap stop.

extern crate hrdr_test_support;

mod common;

use common::{
    acp_agent_config,
    handle_init_and_session_new,
    make_duplex_pair,
    read_json_line,
    send_json_line,
};
use hrdr_agent::acp::AcpBilling;
use hrdr_agent::{
    Agent,
    AgentConfig,
    AgentEvent,
    AgentHandle,
    BudgetCapReached,
    Envelope,
    Mailbox,
    ProviderConfig,
    ProviderProtocol,
    Steer,
    UnpricedBudgetRefusal,
};
use hrdr_llm::Role;
use hrdr_tools::SandboxMode;
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncBufRead,
    AsyncWrite,
};

fn custom_acp_config(
    provider: &str,
    billing: Option<AcpBilling>,
    max_cost: Option<f64>,
    allow_unpriced: bool,
) -> AgentConfig {
    let mut cfg = acp_agent_config(&format!("{provider}://model-a"), SandboxMode::Write);
    cfg.max_cost = max_cost;
    cfg.allow_unpriced = allow_unpriced;
    cfg.providers.insert(
        provider.to_string(),
        ProviderConfig {
            kind: Some(ProviderProtocol::Acp),
            command: Some("never-spawned".to_string()),
            billing,
            ..Default::default()
        },
    );
    cfg
}

fn preset_agent(provider: &str, max_cost: Option<f64>, allow_unpriced: bool) -> Agent {
    let mut cfg = acp_agent_config(&format!("{provider}://model-a"), SandboxMode::Write);
    cfg.max_cost = max_cost;
    cfg.allow_unpriced = allow_unpriced;
    Agent::new(cfg).expect("construct ACP agent")
}

async fn run_turn(agent: &mut Agent) -> (anyhow::Result<()>, Vec<AgentEvent>) {
    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(Steer::plain("go")));
    let mut events = Vec::new();
    let result = agent.run(mailbox, |ev| events.push(ev.into_event())).await;
    (result, events)
}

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

fn text_update(text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": text }
    })
}

/// Answer one `session/prompt` on `session_id` with a `usage_update` carrying
/// `amount` USD and an `end_turn` result.
async fn answer_prompt_with_cost<R, W>(
    server_in: &mut R,
    server_out: &mut W,
    session_id: &str,
    amount: f64,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let prompt = read_json_line(server_in).await.expect("prompt");
    assert_eq!(prompt["method"], "session/prompt");
    send_update(server_out, session_id, cost_update(amount)).await;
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

/// Answer one `session/prompt` on `session_id` with no cost report.
async fn answer_prompt_without_cost<R, W>(server_in: &mut R, server_out: &mut W)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let prompt = read_json_line(server_in).await.expect("prompt");
    assert_eq!(prompt["method"], "session/prompt");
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

#[tokio::test]
async fn a_metered_preset_that_reports_no_cost_is_refused_under_max_cost() {
    for provider in ["gemini-acp", "codex-acp"] {
        let mut agent = preset_agent(provider, Some(10.0), false);
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        agent.set_acp_client(client);
        let server = tokio::spawn(async move {
            handle_init_and_session_new(&mut server_in, &mut server_out, "sess-p", "model-a").await;
            // A refused turn sends no prompt.
            if let Some(line) = read_json_line(&mut server_in).await {
                panic!("{provider}: unexpected request {line}");
            }
        });
        let (result, _events) = run_turn(&mut agent).await;
        let error = result.expect_err("a metered unpriced preset is refused");
        let refusal = error
            .downcast_ref::<UnpricedBudgetRefusal>()
            .unwrap_or_else(|| panic!("{provider}: expected UnpricedBudgetRefusal, got {error:#}"));
        assert_eq!(refusal.model, format!("{provider}://model-a"));
        drop(agent);
        server.await.expect("server");
    }
}

#[tokio::test]
async fn an_unpriced_metered_preset_runs_once_notified_under_allow_unpriced() {
    let mut agent = preset_agent("gemini-acp", Some(10.0), true);
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-allow", "model-a").await;
        answer_prompt_without_cost(&mut server_in, &mut server_out).await;
        answer_prompt_without_cost(&mut server_in, &mut server_out).await;
        while let Some(_line) = read_json_line(&mut server_in).await {}
    });

    let (first, events) = run_turn(&mut agent).await;
    first.expect("allow_unpriced lets the turn run");
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Notice(text)
                if text.contains("max_cost cannot be applied to this ACP model")
                    && text.contains("the agent does not report USD cost")
                    && text.contains("gemini-acp://model-a")
        )),
        "expected a budget notice for the unpriced agent: {events:?}"
    );

    let (second, events) = run_turn(&mut agent).await;
    second.expect("the second turn still runs");
    assert!(
        events.iter().all(|e| !matches!(e, AgentEvent::Notice(_))),
        "the notice must not repeat: {events:?}"
    );

    drop(agent);
    server.await.expect("server");
}

#[tokio::test]
async fn a_retired_metered_agent_reports_the_replacement_not_a_budget_error() {
    const PROVIDER: &str = "ab-retired-metered";
    // Configured metered billing, past the cap: the configured-billing
    // preflight would answer `BudgetCapReached` if it ran before the retired
    // check, since that runs ahead of the session.
    let agent = Agent::new(custom_acp_config(
        PROVIDER,
        Some(AcpBilling::Metered),
        Some(10.0),
        false,
    ))
    .expect("construct ACP agent");
    agent.set_session_cost(20.0);
    let handle = AgentHandle::new(agent);
    handle.retire();

    let mut guard = handle.lock().await;
    let (result, events) = run_turn(&mut guard).await;
    let error = result.expect_err("a retired agent starts no turn");
    assert!(
        error.to_string().contains("the agent was replaced"),
        "{error:#}"
    );
    assert!(
        error.downcast_ref::<BudgetCapReached>().is_none(),
        "the retired check wins over the cap: {error:#}"
    );
    assert!(
        error.downcast_ref::<UnpricedBudgetRefusal>().is_none(),
        "the retired check wins over the unpriced refusal: {error:#}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::Notice(_))),
        "a refused turn emits no notice: {events:?}"
    );
}

#[tokio::test]
async fn a_subscription_preset_that_reports_no_cost_is_not_refused_under_max_cost() {
    let mut cfg = acp_agent_config("gemini-acp://model-a", SandboxMode::Write);
    cfg.max_cost = Some(0.0);
    cfg.providers.insert(
        "gemini-acp".to_string(),
        ProviderConfig {
            billing: Some(AcpBilling::Subscription),
            ..Default::default()
        },
    );
    let mut agent = Agent::new(cfg).expect("construct ACP agent");
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-sub", "model-a").await;
        answer_prompt_with_cost(&mut server_in, &mut server_out, "sess-sub", 1.0).await;
        while let Some(_line) = read_json_line(&mut server_in).await {}
    });

    let (result, _events) = run_turn(&mut agent).await;
    result.expect("a configured subscription preset is not refused");
    assert_eq!(agent.session_cost(), 0.0);
    drop(agent);
    server.await.expect("server");
}

#[tokio::test]
async fn a_gemini_preset_detected_as_subscription_is_not_refused_under_max_cost() {
    let mut agent = preset_agent("gemini-acp", Some(0.0), false);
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
                        "label": "Gemini Pro",
                        "active": true,
                        "_meta": { "claudeCode": { "kind": "account" } }
                    }]
                }
            }),
        )
        .await;
        answer_session_new(&mut server_in, &mut server_out, "sess-detected").await;
        answer_prompt_with_cost(&mut server_in, &mut server_out, "sess-detected", 1.0).await;
        while let Some(_line) = read_json_line(&mut server_in).await {}
    });

    let (result, _events) = run_turn(&mut agent).await;
    result.expect("the detected subscription is not refused");
    assert_eq!(agent.session_cost(), 0.0);
    drop(agent);
    server.await.expect("server");
}

#[tokio::test]
async fn a_second_turn_after_an_uncosted_metered_turn_is_refused() {
    const PROVIDER: &str = "ab-uncosted-metered";
    let mut agent = Agent::new(custom_acp_config(
        PROVIDER,
        Some(AcpBilling::Metered),
        Some(10.0),
        false,
    ))
    .expect("construct ACP agent");
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-1", "model-a").await;
        answer_prompt_without_cost(&mut server_in, &mut server_out).await;
        let mut after = Vec::new();
        while let Some(line) = read_json_line(&mut server_in).await {
            after.push(line);
        }
        assert!(
            after.is_empty(),
            "the refused turn sends no prompt: {after:?}"
        );
    });

    let (first, _events) = run_turn(&mut agent).await;
    first.expect("turn 1 runs before the agent is known to report no cost");
    assert!(agent.session_cost_partial(), "the uncosted turn is a floor");

    let (second, _events) = run_turn(&mut agent).await;
    let error = second.expect_err("turn 2 is refused after a no-cost turn");
    let refusal = error
        .downcast_ref::<UnpricedBudgetRefusal>()
        .unwrap_or_else(|| panic!("expected UnpricedBudgetRefusal, got {error:#}"));
    assert_eq!(refusal.model, format!("{PROVIDER}://model-a"));

    drop(agent);
    server.await.expect("server");
}

#[tokio::test]
async fn an_uncosted_metered_turn_allowed_by_allow_unpriced_notifies_once() {
    const PROVIDER: &str = "ab-uncosted-allowed";
    let mut agent = Agent::new(custom_acp_config(
        PROVIDER,
        Some(AcpBilling::Metered),
        Some(10.0),
        true,
    ))
    .expect("construct ACP agent");
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-2", "model-a").await;
        for _ in 0..3 {
            answer_prompt_without_cost(&mut server_in, &mut server_out).await;
        }
        while let Some(_line) = read_json_line(&mut server_in).await {}
    });

    let (first, events) = run_turn(&mut agent).await;
    first.expect("turn 1 runs unannounced");
    assert!(
        events.iter().all(|e| !matches!(e, AgentEvent::Notice(_))),
        "turn 1 has no prior no-cost evidence: {events:?}"
    );

    let (second, events) = run_turn(&mut agent).await;
    second.expect("allow_unpriced lets turn 2 run");
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Notice(text)
                if text.contains("max_cost cannot be applied to this ACP model")
                    && text.contains("the agent does not report USD cost")
                    && text.contains(&format!("{PROVIDER}://model-a"))
        )),
        "expected a budget notice on turn 2: {events:?}"
    );

    let (third, events) = run_turn(&mut agent).await;
    third.expect("turn 3 still runs");
    assert!(
        events.iter().all(|e| !matches!(e, AgentEvent::Notice(_))),
        "the notice must not repeat: {events:?}"
    );

    drop(agent);
    server.await.expect("server");
}

#[tokio::test]
async fn a_metered_acp_turn_is_cancelled_at_the_cap_and_keeps_partial_output() {
    const PROVIDER: &str = "ab-midturn-cap";
    let mut agent = Agent::new(custom_acp_config(
        PROVIDER,
        Some(AcpBilling::Metered),
        Some(1.0),
        false,
    ))
    .expect("construct ACP agent");
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-cap", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_update(&mut server_out, "sess-cap", text_update("partial answer")).await;
        send_update(&mut server_out, "sess-cap", cost_update(1.5)).await;
        let cancel = read_json_line(&mut server_in)
            .await
            .expect("session/cancel");
        assert_eq!(cancel["method"], "session/cancel");
        assert!(cancel.get("id").is_none(), "cancel is a notification");
        assert_eq!(cancel["params"]["sessionId"], "sess-cap");
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "cancelled" }
            }),
        )
        .await;
        while let Some(_line) = read_json_line(&mut server_in).await {}
    });

    let (result, events) = run_turn(&mut agent).await;
    let error = result.expect_err("crossing the cap stops the turn");
    let cap = error
        .downcast_ref::<BudgetCapReached>()
        .unwrap_or_else(|| panic!("expected BudgetCapReached, got {error:#}"));
    assert_eq!(cap.cap_usd, 1.0);
    assert!(close(cap.spent_usd, 1.5), "spent {:.4}", cap.spent_usd);

    assert!(close(agent.session_cost(), 1.5), "{}", agent.session_cost());
    assert!(
        close(ledger_cost(PROVIDER), 1.5),
        "{}",
        ledger_cost(PROVIDER)
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Usage {
                cost_usd: Some(cost),
                ..
            } if close(*cost, 1.5)
        )),
        "the spend is still reported: {events:?}"
    );

    let last = agent
        .messages()
        .last()
        .expect("the partial assistant message is kept");
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(last.content.as_deref(), Some("partial answer"));

    drop(agent);
    server.await.expect("server");
}

#[tokio::test]
async fn a_subscription_acp_turn_above_the_cap_is_not_cancelled() {
    const PROVIDER: &str = "ab-subscription-cap";
    let mut agent = Agent::new(custom_acp_config(
        PROVIDER,
        Some(AcpBilling::Subscription),
        Some(0.5),
        false,
    ))
    .expect("construct ACP agent");
    let (client, mut server_in, mut server_out) = make_duplex_pair();
    agent.set_acp_client(client);
    let server = tokio::spawn(async move {
        handle_init_and_session_new(&mut server_in, &mut server_out, "sess-s", "model-a").await;
        let prompt = read_json_line(&mut server_in).await.expect("prompt");
        assert_eq!(prompt["method"], "session/prompt");
        send_update(&mut server_out, "sess-s", text_update("done")).await;
        send_update(&mut server_out, "sess-s", cost_update(5.0)).await;
        send_json_line(
            &mut server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
        let mut after = Vec::new();
        while let Some(line) = read_json_line(&mut server_in).await {
            after.push(line);
        }
        assert!(
            after.iter().all(|line| line["method"] != "session/cancel"),
            "a subscription turn must not be cancelled: {after:?}"
        );
    });

    let (result, _events) = run_turn(&mut agent).await;
    result.expect("a subscription turn above the cap still succeeds");
    assert_eq!(agent.session_cost(), 0.0);
    let last = agent.messages().last().expect("assistant reply kept");
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(last.content.as_deref(), Some("done"));

    drop(agent);
    server.await.expect("server");
}
