//! Turns on the ChatGPT plan login: what goes on the wire, and what happens
//! when the token or the plan refuses.

use std::path::Path;

use super::xai::{
    text_round,
    todo_update_round,
};
use super::*;
use crate::chatgpt_sign_in::tests::{
    Mock,
    register,
};

/// The headers, lowercased, and body of each request.
type Sent = Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

struct Plan {
    agent: Agent,
    /// OpenAI's token endpoint.
    auth: Mock,
    sent: Sent,
    _server: MockServer,
    _dir: tempfile::TempDir,
}

/// An agent signed in with `scope` (all of them when `None`), whose requests go
/// to a server answering `replies` in turn.
async fn plan(scope: Option<&str>, replies: Vec<MockResp>) -> Plan {
    plan_with_hook(scope, replies, |_, _| {}).await
}

/// [`plan`], calling `on_request` with the credential directory and the index
/// of each request.
async fn plan_with_hook<H>(scope: Option<&str>, replies: Vec<MockResp>, on_request: H) -> Plan
where
    H: Fn(&Path, usize) + Send + Sync + 'static,
{
    let dir = tempfile::tempdir().unwrap();
    let auth = Mock::start().await;
    if let Some(scope) = scope {
        auth.state().scope = Some(scope.to_string());
    }
    let sign_in = auth.sign_in(dir.path());
    register(&auth, &sign_in).await;

    let sent = Sent::default();
    let captured = Arc::clone(&sent);
    let credentials = dir.path().to_path_buf();
    let server = MockServer::start_with_request_hook(replies, move |index, headers, body| {
        on_request(&credentials, index);
        captured.lock().unwrap().push((
            headers.to_ascii_lowercase(),
            serde_json::from_str(body).unwrap(),
        ));
    })
    .await;
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.api_key = None;
    cfg.model = "openai://gpt-6.2-sol".parse().unwrap();
    let mut agent = Agent::new(cfg).unwrap();
    agent.use_chatgpt_plan_for_test(sign_in, server.base_url());
    Plan {
        agent,
        auth,
        sent,
        _server: server,
        _dir: dir,
    }
}

fn bearers(sent: &Sent) -> Vec<String> {
    sent.lock()
        .unwrap()
        .iter()
        .map(|(headers, _)| {
            headers
                .lines()
                .find_map(|line| line.strip_prefix("authorization: bearer "))
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

fn refreshes(auth: &Mock) -> usize {
    auth.requests_to("/token")
        .iter()
        .filter(|form| form.get("grant_type").is_some_and(|g| g == "refresh_token"))
        .count()
}

async fn turn(agent: &mut Agent) -> anyhow::Result<()> {
    agent.run_input("hi", |_| {}).await
}

#[tokio::test]
async fn a_plan_turn_posts_to_responses_with_the_token_and_session_id() {
    let mut plan = plan(None, vec![todo_update_round(), text_round("Started.")]).await;
    let mut item = super::nudges::todo_item("write the fix", "pending", None);
    item.id = 1;
    *plan.agent.todos().lock().unwrap() = vec![item];
    let key = plan.agent.client.prompt_cache_key().unwrap().to_string();

    turn(&mut plan.agent).await.expect("the turn completes");

    let sent = plan.sent.lock().unwrap();
    assert_eq!(sent.len(), 2, "one tool round, then the answer");
    for (headers, body) in sent.iter() {
        assert!(headers.starts_with("post /v1/responses "), "{headers}");
        assert!(
            headers.contains("authorization: bearer access-secret-1\r\n"),
            "{headers}"
        );
        assert!(
            headers.contains(&format!("session-id: {}\r\n", key.to_ascii_lowercase())),
            "{headers}"
        );
        for private in ["originator:", "chatgpt-account-id:", "x-openai-internal"] {
            assert!(!headers.contains(private), "{private}: {headers}");
        }
        assert_eq!(body["prompt_cache_key"], key);
        assert_eq!(body["store"], false);
        assert!(body.get("instructions").is_none(), "{body}");
        assert!(body.get("max_output_tokens").is_none(), "{body}");
        assert_eq!(body["input"][0]["type"], "additional_tools");
        assert_eq!(body["input"][1]["role"], "developer");
    }
    assert!(sent[1].1.to_string().contains("call_1"));
    assert!(!plan.agent.client.has_api_key(), "the token does not stay");
}

#[tokio::test]
async fn a_401_refreshes_the_token_once_and_resends() {
    let mut plan = plan(None, vec![MockResp::HttpError(401), text_round("ok")]).await;

    turn(&mut plan.agent).await.expect("the resend succeeds");

    assert_eq!(bearers(&plan.sent), ["access-secret-1", "access-secret-2"]);
    assert_eq!(refreshes(&plan.auth), 1);
}

#[tokio::test]
async fn a_second_401_asks_for_a_new_sign_in() {
    let mut plan = plan(
        None,
        vec![MockResp::HttpError(401), MockResp::HttpError(401)],
    )
    .await;

    let error = turn(&mut plan.agent).await.expect_err("refused twice");

    assert!(
        format!("{error:#}").contains("sign in with ChatGPT again"),
        "{error:#}"
    );
    assert_eq!(plan.sent.lock().unwrap().len(), 2);
    assert_eq!(refreshes(&plan.auth), 1);
}

#[tokio::test]
async fn without_the_plan_permission_nothing_is_sent() {
    let mut plan = plan(
        Some("openid profile email offline_access resource.invoke"),
        vec![text_round("never")],
    )
    .await;

    let error = turn(&mut plan.agent).await.expect_err("no plan use");

    assert!(
        format!("{error:#}").contains("plan use is off"),
        "{error:#}"
    );
    assert!(plan.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_spent_plan_quota_ends_the_turn_after_one_request() {
    let body = json!({"error": {
        "code": "subscription_sharing_usage_limit_exceeded", "message": "limit"}});
    let mut plan = plan(
        None,
        vec![
            MockResp::HttpErrorBody(429, body.to_string()),
            text_round("never"),
        ],
    )
    .await;

    let error = turn(&mut plan.agent).await.expect_err("the quota is spent");

    assert!(
        format!("{error:#}").contains(hrdr_llm::CHATGPT_USAGE_URL),
        "{error:#}"
    );
    assert_eq!(plan.sent.lock().unwrap().len(), 1);
}

/// Change the saved credentials under `dir`.
fn edit_credentials(dir: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let path = dir.join("chatgpt-auth.json");
    let mut file = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    edit(&mut file);
    std::fs::write(&path, file.to_string()).unwrap();
}

/// Add a second signed-in account and make it the active one.
fn activate_other(file: &mut serde_json::Value) {
    let mut other = file["accounts"]["oaiapp_test"].clone();
    other["tokens"]["access"] = json!("access-other");
    file["accounts"]["other"] = other;
    file["active"] = json!("other");
}

/// An earlier exchange whose reasoning another account made.
fn seed_reasoning(agent: &mut Agent) {
    let mut reply = ChatMessage::assistant("earlier answer");
    reply.responses_reasoning_items =
        vec![json!({"type": "reasoning", "encrypted_content": "sealed-by-another"})];
    let messages = Arc::make_mut(&mut agent.messages);
    messages.push(ChatMessage::user("earlier"));
    messages.push(reply);
}

fn unreadable_reasoning() -> MockResp {
    let body = json!({"error": {"code": "invalid_encrypted_content", "message": "no"}});
    MockResp::HttpErrorBody(400, body.to_string())
}

/// Whether each request replayed the seeded reasoning.
fn replayed(sent: &Sent) -> Vec<bool> {
    sent.lock()
        .unwrap()
        .iter()
        .map(|(_, body)| body.to_string().contains("sealed-by-another"))
        .collect()
}

#[tokio::test]
async fn unreadable_reasoning_is_dropped_once_and_for_good() {
    let mut plan = plan(
        None,
        vec![
            unreadable_reasoning(),
            text_round("ok"),
            text_round("again"),
        ],
    )
    .await;
    seed_reasoning(&mut plan.agent);

    turn(&mut plan.agent).await.expect("the resend succeeds");
    turn(&mut plan.agent).await.expect("so does the next turn");

    assert_eq!(replayed(&plan.sent), [true, false, false]);
}

#[tokio::test]
async fn unreadable_reasoning_mid_stream_is_dropped_too() {
    let failed = json!({"type": "response.failed", "response": {"error": {
        "code": "invalid_encrypted_content", "message": "no"}}});
    let mut plan = plan(
        None,
        vec![MockResp::Sse(vec![failed.to_string()]), text_round("ok")],
    )
    .await;
    seed_reasoning(&mut plan.agent);

    turn(&mut plan.agent).await.expect("the resend succeeds");

    assert_eq!(replayed(&plan.sent), [true, false]);
}

#[tokio::test]
async fn a_refusal_without_reasoning_left_is_not_resent() {
    let mut plan = plan(
        None,
        vec![
            unreadable_reasoning(),
            unreadable_reasoning(),
            text_round("never"),
        ],
    )
    .await;
    seed_reasoning(&mut plan.agent);

    turn(&mut plan.agent).await.expect_err("still refused");

    assert_eq!(replayed(&plan.sent), [true, false]);
}

#[tokio::test]
async fn a_turn_keeps_the_account_it_started_with() {
    // Another account becomes the active one during the first request.
    let switch = |dir: &Path, index: usize| {
        if index != 0 {
            return;
        }
        edit_credentials(dir, activate_other);
    };
    let mut plan = plan_with_hook(
        None,
        vec![todo_update_round(), text_round("one"), text_round("two")],
        switch,
    )
    .await;
    let mut item = super::nudges::todo_item("write the fix", "pending", None);
    item.id = 1;
    *plan.agent.todos().lock().unwrap() = vec![item];

    turn(&mut plan.agent).await.expect("the first turn");
    turn(&mut plan.agent).await.expect("the second turn");

    assert_eq!(
        bearers(&plan.sent),
        ["access-secret-1", "access-secret-1", "access-other"]
    );
}

#[tokio::test]
async fn a_busy_token_endpoint_is_retried() {
    let mut plan = plan(None, vec![text_round("ok")]).await;
    edit_credentials(plan._dir.path(), |file| {
        file["accounts"]["oaiapp_test"]["tokens"]["expires_at_ms"] = json!(0);
    });
    plan.auth.state().token_replies.push_back((503, json!({})));
    let mut causes = Vec::new();

    plan.agent
        .run_input("hi", |event| {
            if let AgentEvent::Retry(notice) = event.into_event() {
                causes.push(notice.cause);
            }
        })
        .await
        .expect("the second refresh succeeds");

    assert_eq!(causes, ["ChatGPT token refresh failed (HTTP 503)"]);
    assert_eq!(refreshes(&plan.auth), 2);
    assert_eq!(bearers(&plan.sent), ["access-secret-2"]);
}

#[tokio::test]
async fn an_unreadable_credential_file_fails_with_its_reason() {
    let mut plan = plan(None, vec![text_round("never")]).await;
    std::fs::write(plan._dir.path().join("chatgpt-auth.json"), "{ not json").unwrap();

    let error = turn(&mut plan.agent)
        .await
        .expect_err("nothing to send with");

    assert!(
        format!("{error:#}").contains("not a valid credential file"),
        "{error:#}"
    );
    assert!(plan.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_second_401_says_to_sign_in_again_once() {
    let body = json!({"error": {"code": "subscription_sharing_invalid_user", "message": "who"}});
    let mut plan = plan(
        None,
        vec![
            MockResp::HttpErrorBody(401, body.to_string()),
            MockResp::HttpErrorBody(401, body.to_string()),
        ],
    )
    .await;

    let error = turn(&mut plan.agent).await.expect_err("refused twice");

    let text = format!("{error:#}");
    assert_eq!(
        text.matches("sign in with ChatGPT again").count(),
        1,
        "{text}"
    );
}

#[tokio::test]
async fn compaction_on_the_plan_sends_with_the_token() {
    let mut plan = plan(None, vec![text_round("Summary of the work so far.")]).await;
    seed_history(&mut plan.agent);

    let report = plan
        .agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compacts");

    assert!(report.shrank());
    assert_eq!(bearers(&plan.sent), ["access-secret-1"]);
    let sent = plan.sent.lock().unwrap();
    assert!(
        sent[0].0.starts_with("post /v1/responses "),
        "{}",
        sent[0].0
    );
}

/// Enough history for a compaction to summarize, whatever the tail keeps.
fn seed_history(agent: &mut Agent) {
    let messages = Arc::make_mut(&mut agent.messages);
    for i in 0..8 {
        messages.push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
        messages.push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "x".repeat(400)
        )));
    }
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
}

#[tokio::test]
async fn a_compaction_retry_does_not_bring_refused_reasoning_back() {
    let mut plan = plan(
        None,
        vec![
            unreadable_reasoning(),
            MockResp::HttpError(503),
            text_round("Summary of the work so far."),
        ],
    )
    .await;
    seed_reasoning(&mut plan.agent);
    seed_history(&mut plan.agent);

    plan.agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compacts");

    assert_eq!(replayed(&plan.sent), [true, false, false]);
}

#[tokio::test]
async fn a_compaction_after_a_turn_takes_the_account_active_now() {
    let mut plan = plan(
        None,
        vec![text_round("ok"), text_round("Summary of the work so far.")],
    )
    .await;
    seed_history(&mut plan.agent);
    turn(&mut plan.agent).await.expect("the turn completes");
    edit_credentials(plan._dir.path(), activate_other);

    plan.agent
        .compact(crate::CompactionReason::ModelSwitch, None, &mut |_| {})
        .await
        .expect("compacts");

    assert_eq!(bearers(&plan.sent), ["access-secret-1", "access-other"]);
}
