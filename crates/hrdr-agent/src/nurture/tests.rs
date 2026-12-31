use std::collections::{
    HashMap,
    VecDeque,
};
use std::ffi::OsStr;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    Mutex,
};

use serde_json::{
    Value,
    json,
};

use hrdr_tools::{
    NurtureConfig,
    Tool,
    ToolContext,
    ToolRegistry,
};

use super::events::{
    EventKind,
    NurtureEvent,
    SUMMARY_MAX_CHARS,
    is_self_authored,
    mentions_login,
    short_summary,
};
use super::gh::{
    GhOutput,
    GhRequest,
    GhRunner,
    GhVerdict,
    SandboxedGhRunner,
    classify,
    parse_http_response,
    shell_command_line,
};
use super::poll::{
    endpoint_with_query,
    poll_watch,
    timestamp_after,
    widened_since,
};
use super::state::{
    RateLimitState,
    WatchState,
    default_state_dir,
    load_watch,
    save_watch,
    transient_backoff_secs,
    watch_path,
};
use super::targets::NurtureTarget;
use super::tools::{
    NurtureAckTool,
    NurtureArmTool,
    NurturePollTool,
    NurtureStatusTool,
};
use crate::store_lock::{
    StoreKind,
    StoreLock,
};

mod armed;
mod robustness;

const NOW: u64 = 1_800_000_000;

#[derive(Default)]
struct FakeGh {
    calls: Mutex<Vec<GhRequest>>,
    responses: Mutex<HashMap<String, VecDeque<GhOutput>>>,
}

impl FakeGh {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn script(&self, endpoint: &str, output: GhOutput) {
        self.responses
            .lock()
            .unwrap()
            .entry(endpoint.to_string())
            .or_default()
            .push_back(output);
    }

    fn script_list(&self, endpoint: &str, body: Value) {
        self.script(endpoint, http(200, &[], &body.to_string()));
    }

    fn calls(&self) -> Vec<GhRequest> {
        self.calls.lock().unwrap().clone()
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl GhRunner for FakeGh {
    async fn run(&self, request: &GhRequest, _ctx: &ToolContext) -> anyhow::Result<GhOutput> {
        self.calls.lock().unwrap().push(request.clone());
        let mut responses = self.responses.lock().unwrap();
        let queue = responses
            .get_mut(&request.endpoint)
            .unwrap_or_else(|| panic!("unscripted fake gh endpoint: {}", request.endpoint));
        Ok(queue
            .pop_front()
            .unwrap_or_else(|| panic!("no scripted response left for {}", request.endpoint)))
    }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(future)
}

fn with_root<R>(f: impl FnOnce(&Path) -> R) -> R {
    hrdr_test_support::with_test_env(|tmp| f(tmp.path()))
}

fn test_ctx(root: &Path) -> ToolContext {
    let mut ctx = ToolContext::new(root.to_path_buf());
    ctx.nurture_state_dir = Some(root.join("state"));
    ctx
}

fn http(status: u16, headers: &[(&str, &str)], body: &str) -> GhOutput {
    let reason = match status {
        200 => "OK",
        304 => "Not Modified",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let mut stdout = format!("HTTP/2 {status} {reason}\r\n");
    for (name, value) in headers {
        stdout.push_str(&format!("{name}: {value}\r\n"));
    }
    stdout.push_str("\r\n");
    stdout.push_str(body);
    GhOutput {
        exit_code: Some(if (200..300).contains(&status) { 0 } else { 1 }),
        stdout,
        stderr: String::new(),
    }
}

fn json_http(body: Value, etag: &str) -> GhOutput {
    http(200, &[("etag", etag)], &body.to_string())
}

fn not_modified(etag: &str) -> GhOutput {
    http(304, &[("etag", etag)], "")
}

fn linked_list(body: Value) -> GhOutput {
    http(
        200,
        &[("link", "<https://api.github.com/next>; rel=\"next\"")],
        &body.to_string(),
    )
}

fn dated_list(date: &str, body: Value) -> GhOutput {
    http(200, &[("date", date)], &body.to_string())
}

fn dated_linked_list(date: &str, body: Value) -> GhOutput {
    http(
        200,
        &[
            ("date", date),
            ("link", "<https://api.github.com/next>; rel=\"next\""),
        ],
        &body.to_string(),
    )
}

fn page(path: &str, query: &[(&str, &str)], page_no: u32) -> String {
    let page_text = page_no.to_string();
    let mut params: Vec<(&str, &str)> = query.to_vec();
    params.push(("per_page", "100"));
    params.push(("page", page_text.as_str()));
    endpoint_with_query(path, &params)
}

fn comments_page(repo: &str, number: u64, since: Option<&str>, page_no: u32) -> String {
    let path = format!("repos/{repo}/issues/{number}/comments");
    let widened = since.map(widened_since);
    let mut query = Vec::new();
    if let Some(since) = &widened {
        query.push(("since", since.as_str()));
    }
    page(&path, &query, page_no)
}

fn review_comments_page(repo: &str, number: u64, since: Option<&str>, page_no: u32) -> String {
    let path = format!("repos/{repo}/pulls/{number}/comments");
    let widened = since.map(widened_since);
    let mut query = Vec::new();
    if let Some(since) = &widened {
        query.push(("since", since.as_str()));
    }
    page(&path, &query, page_no)
}

fn reviews_page(repo: &str, number: u64) -> String {
    page(&format!("repos/{repo}/pulls/{number}/reviews"), &[], 1)
}

fn events_page(repo: &str, number: u64) -> String {
    page(&format!("repos/{repo}/issues/{number}/events"), &[], 1)
}

fn state_event_json(id: u64, event: &str, actor: &str, at: &str) -> Value {
    json!({
        "id": id,
        "event": event,
        "actor": {"login": actor},
        "created_at": at,
    })
}

fn label_event_json(id: u64, event: &str, actor: &str, label: &str, at: &str) -> Value {
    json!({
        "id": id,
        "event": event,
        "actor": {"login": actor},
        "label": {"name": label},
        "created_at": at,
    })
}

fn assignee_event_json(id: u64, event: &str, actor: &str, assignee: &str, at: &str) -> Value {
    json!({
        "id": id,
        "event": event,
        "actor": {"login": actor},
        "assignee": {"login": assignee},
        "created_at": at,
    })
}

fn review_requested_event_json(id: u64, actor: &str, requested: &str, at: &str) -> Value {
    json!({
        "id": id,
        "event": "review_requested",
        "actor": {"login": actor},
        "requested_reviewer": {"login": requested},
        "created_at": at,
    })
}

fn script_events(fake: &FakeGh, repo: &str, number: u64, events: Value) {
    fake.script_list(&events_page(repo, number), events);
}

fn script_commit(fake: &FakeGh, repo: &str, sha: &str, author: &str) {
    fake.script(
        &format!("repos/{repo}/commits/{sha}"),
        json_http(
            json!({"author": {"login": author}, "commit": {"author": {"name": author}}}),
            "\"commit-etag\"",
        ),
    );
}

fn issue_json(state: &str, labels: &[&str], assignees: &[&str], updated: &str) -> Value {
    json!({
        "number": 7,
        "state": state,
        "html_url": "https://github.com/o/r/issues/7",
        "updated_at": updated,
        "labels": labels.iter().map(|label| json!({"name": label})).collect::<Vec<_>>(),
        "assignees": assignees.iter().map(|login| json!({"login": login})).collect::<Vec<_>>(),
    })
}

fn comment_json(id: u64, actor: &str, body: &str, at: &str) -> Value {
    json!({
        "id": id,
        "user": {"login": actor},
        "body": body,
        "html_url": format!("https://github.com/o/r/issues/7#issuecomment-{id}"),
        "created_at": at,
        "updated_at": at,
    })
}

fn pr_json(
    state: &str,
    merged: bool,
    draft: bool,
    mergeable: Value,
    head: &str,
    reviewers: &[&str],
    updated: &str,
) -> Value {
    json!({
        "number": 9,
        "state": state,
        "merged": merged,
        "draft": draft,
        "mergeable": mergeable,
        "head": {"sha": head},
        "requested_reviewers": reviewers
            .iter()
            .map(|login| json!({"login": login}))
            .collect::<Vec<_>>(),
        "html_url": "https://ghe.example/o/r/pull/9",
        "updated_at": updated,
        "title": "Fix it",
    })
}

fn review_json(id: u64, actor: &str, state: &str, body: &str, at: &str) -> Value {
    json!({
        "id": id,
        "user": {"login": actor},
        "state": state,
        "body": body,
        "submitted_at": at,
        "html_url": format!("https://github.com/o/r/pull/9#pullrequestreview-{id}"),
    })
}

fn script_viewer(fake: &FakeGh) {
    fake.script("user", json_http(json!({"login": "me"}), "\"u1\""));
}

fn issue_target(repo: &str, number: u64) -> NurtureTarget {
    NurtureTarget::parse(&json!({"kind": "issue", "repo": repo, "number": number})).unwrap()
}

fn fake_runner(fake: &Arc<FakeGh>) -> Arc<dyn GhRunner> {
    Arc::clone(fake) as Arc<dyn GhRunner>
}

fn pr_target(repo: &str, number: u64) -> NurtureTarget {
    NurtureTarget::parse(&json!({"kind": "pr", "repo": repo, "number": number})).unwrap()
}

fn ci_outputs(conclusion: &str) -> (GhOutput, GhOutput) {
    ci_outputs_at(conclusion, "2026-01-02T00:00:05Z", 7)
}

fn ci_outputs_at(conclusion: &str, at: &str, run_id: u64) -> (GhOutput, GhOutput) {
    let checks = json!({
        "check_runs": [{
            "id": run_id,
            "status": "completed",
            "conclusion": conclusion,
            "completed_at": at,
            "updated_at": at,
        }]
    });
    let status = json!({"state": "success", "total_count": 0, "statuses": []});
    (json_http(checks, "\"c1\""), json_http(status, "\"s1\""))
}

fn script_pr_quiet_extras(
    fake: &FakeGh,
    repo: &str,
    number: u64,
    sha: &str,
    comments_since: Option<&str>,
    review_comments_since: Option<&str>,
) {
    script_events(fake, repo, number, json!([]));
    fake.script_list(&comments_page(repo, number, comments_since, 1), json!([]));
    fake.script_list(
        &review_comments_page(repo, number, review_comments_since, 1),
        json!([]),
    );
    fake.script_list(&reviews_page(repo, number), json!([]));
    let (checks, status) = ci_outputs("success");
    fake.script(&format!("repos/{repo}/commits/{sha}/check-runs"), checks);
    fake.script(&format!("repos/{repo}/commits/{sha}/status"), status);
}

// ── event model and taxonomy ──────────────────────────────────────────────

#[test]
fn every_event_kind_maps_through_its_taxonomy_name_and_json() {
    let all = [
        (EventKind::IssueComment, "issue.comment"),
        (EventKind::IssueState, "issue.state"),
        (EventKind::PrComment, "pr.comment"),
        (EventKind::PrReview, "pr.review"),
        (EventKind::PrReviewComment, "pr.review_comment"),
        (EventKind::PrCi, "pr.ci"),
        (EventKind::PrMergeable, "pr.mergeable"),
        (EventKind::PrReadyForReview, "pr.ready_for_review"),
        (EventKind::PrState, "pr.state"),
        (EventKind::ItemOpened, "item.opened"),
        (EventKind::Mention, "mention"),
        (EventKind::ReviewRequested, "review_requested"),
    ];
    for (kind, name) in all {
        assert_eq!(kind.as_str(), name);
        let encoded = serde_json::to_string(&kind).unwrap();
        assert_eq!(encoded, format!("\"{name}\""));
        let decoded: EventKind = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, kind);
    }

    let event = NurtureEvent {
        id: "issue.comment:o/r#7:comment:1".to_string(),
        kind: EventKind::IssueComment,
        repo: "o/r".to_string(),
        number: 7,
        actor: Some("bob".to_string()),
        url: Some("https://github.com/o/r/issues/7#issuecomment-1".to_string()),
        timestamp: Some("2026-01-01T00:00:00Z".to_string()),
        summary: "bob commented: hi".to_string(),
    };
    let value = serde_json::to_value(&event).unwrap();
    for field in [
        "id",
        "kind",
        "repo",
        "number",
        "actor",
        "url",
        "timestamp",
        "summary",
    ] {
        assert!(value.get(field).is_some(), "missing {field}: {value}");
    }
    let round_trip: NurtureEvent = serde_json::from_value(value).unwrap();
    assert_eq!(round_trip, event);
}

#[test]
fn mention_detection_self_filter_and_summary_bounds() {
    assert!(mentions_login("hello @me", "me"));
    assert!(mentions_login("hello @ME!", "me"));
    assert!(mentions_login("@me", "me"));
    assert!(!mentions_login("hello @me-too", "me"));
    assert!(!mentions_login("mail@me.example", "me"));
    assert!(!mentions_login("@me_x", "me"));
    assert!(!mentions_login("@someone", "me"));
    assert!(!mentions_login("anything", ""));

    assert!(is_self_authored(Some("Me"), Some("me")));
    assert!(!is_self_authored(Some("bob"), Some("me")));
    assert!(!is_self_authored(None, Some("me")));

    let long = format!("  {}  ", "word ".repeat(100));
    let summary = short_summary(&long);
    assert_eq!(summary.chars().count(), SUMMARY_MAX_CHARS);
    assert!(summary.ends_with('…'));
}

#[test]
fn query_encoding_percent_encodes_timestamps_and_separators() {
    let encoded = endpoint_with_query(
        "repos/o/r/issues/1/comments",
        &[
            ("since", "2026-01-02T00:00:00Z"),
            ("per_page", "100"),
            ("page", "1"),
        ],
    );
    assert_eq!(
        encoded,
        "repos/o/r/issues/1/comments?since=2026-01-02T00%3A00%3A00Z&per_page=100&page=1"
    );
    assert_eq!(endpoint_with_query("user", &[]), "user");
}

#[test]
fn targets_parse_defaults_round_trip_ids_and_refuse_bad_shapes() {
    let repo = NurtureTarget::parse(&json!({"kind": "repo", "repo": "o/r"})).unwrap();
    assert_eq!(
        repo.to_value(),
        json!({
            "kind": "repo",
            "repo": "o/r",
            "include_issues": true,
            "include_prs": true,
            "authors": [],
            "labels": [],
            "state": "open",
        })
    );
    let org = NurtureTarget::parse(&json!({"kind": "org", "org": "acme"})).unwrap();
    assert_eq!(
        org.to_value()["max_repos"],
        json!(super::targets::DEFAULT_ORG_MAX_REPOS)
    );
    let targets = vec![
        (issue_target("o/r", 1), "issue:o/r#1".to_string()),
        (pr_target("o/r", 2), "pr:o/r#2".to_string()),
        (
            NurtureTarget::parse(&json!({"kind": "mine_prs", "repo": "o/r"})).unwrap(),
            "mine_prs:o/r".to_string(),
        ),
        (
            repo.clone(),
            "repo:o/r?include_issues=true&include_prs=true&authors=[]&labels=[]&state=open"
                .to_string(),
        ),
        (
            org,
            "org:acme?include_repos=[]&exclude_repos=[]&include_archived=false\
             &include_forks=false&max_repos=25"
                .to_string(),
        ),
    ];
    for (target, expected_id) in &targets {
        let encoded = serde_json::to_string(target).unwrap();
        let decoded: NurtureTarget = serde_json::from_str(&encoded).unwrap();
        assert_eq!(&decoded, target);
        assert_eq!(target.id(), *expected_id);
    }
    assert!(targets[0].0.is_pollable());
    assert!(targets[1].0.is_pollable());
    assert!(!targets[2].0.is_pollable());
    assert!(targets[2].0.unsupported_note().is_some());
    assert!(targets[3].0.is_pollable());
    assert!(!targets[4].0.is_pollable());
    assert!(targets[4].0.unsupported_note().is_some());
    let other_filters = NurtureTarget::parse(&json!({
        "kind": "repo",
        "repo": "o/r",
        "authors": ["alice"],
        "state": "all",
    }))
    .unwrap();
    assert_ne!(
        repo.id(),
        other_filters.id(),
        "a filter change gets fresh state"
    );
    let comma_label = NurtureTarget::parse(&json!({
        "kind": "repo",
        "repo": "o/r",
        "labels": ["a,b"],
    }))
    .unwrap();
    let two_labels = NurtureTarget::parse(&json!({
        "kind": "repo",
        "repo": "o/r",
        "labels": ["a", "b"],
    }))
    .unwrap();
    assert_ne!(
        comma_label.id(),
        two_labels.id(),
        "labels containing commas must not collide with two labels"
    );
    assert_eq!(
        comma_label.id(),
        r#"repo:o/r?include_issues=true&include_prs=true&authors=[]&labels=["a,b"]&state=open"#
    );
    let eq_label = NurtureTarget::parse(&json!({
        "kind": "repo",
        "repo": "o/r",
        "labels": ["a", "b=c"],
    }))
    .unwrap();
    let other_eq = NurtureTarget::parse(&json!({
        "kind": "repo",
        "repo": "o/r",
        "labels": ["a=b", "c"],
    }))
    .unwrap();
    assert_ne!(eq_label.id(), other_eq.id());

    for bad in [
        json!({"kind": "wat", "repo": "o/r"}),
        json!({"kind": "issue", "repo": "nope", "number": 1}),
        json!({"kind": "issue", "repo": "o/r", "number": 0}),
        json!({"kind": "issue", "repo": "o/r", "number": 1, "extra": true}),
        json!({"kind": "repo", "repo": "o/r", "state": "reopened"}),
        json!({"kind": "repo", "repo": "o/r", "authors": "alice"}),
        json!({"kind": "org", "org": "acme", "max_repos": 0}),
        json!({"kind": "pr", "repo": "o/r"}),
        json!("issue"),
    ] {
        assert!(NurtureTarget::parse(&bad).is_err(), "must refuse {bad}");
    }
}

// ── gh runner parsing and classification ──────────────────────────────────

#[test]
fn gh_api_response_parsing_handles_status_headers_body_and_304() {
    let response = parse_http_response(
        "HTTP/2 200 OK\r\nETag: \"abc\"\r\nX-RateLimit-Remaining: 41\r\n\r\n{\"ok\":true}",
    )
    .expect("HTTP response");
    assert_eq!(response.status, 200);
    assert_eq!(response.header_str("etag"), Some("\"abc\""));
    assert_eq!(response.header_u64("x-ratelimit-remaining"), Some(41));
    assert_eq!(response.body, "{\"ok\":true}");

    let not_modified = parse_http_response("HTTP/1.1 304 Not Modified\r\nETag: \"abc\"\r\n\r\n")
        .expect("304 parses too");
    assert_eq!(not_modified.status, 304);
    assert!(not_modified.body.is_empty());

    assert!(parse_http_response("gh: not logged in\n").is_none());
    assert!(parse_http_response("").is_none());
}

#[test]
fn gh_classification_uses_http_status_not_exit_code() {
    let ok = GhOutput {
        exit_code: Some(1),
        stdout: "HTTP/2 200 OK\r\n\r\n{}".to_string(),
        stderr: String::new(),
    };
    let response = parse_http_response(&ok.stdout);
    assert_eq!(classify(&ok, response.as_ref()), GhVerdict::Ok);

    let cases = [
        (401, "", "Fatal"),
        (403, r#"{"message":"Resource not accessible"}"#, "Fatal"),
        (404, r#"{"message":"Not Found"}"#, "Fatal"),
        (500, "boom", "Transient"),
    ];
    for (status, body, want) in cases {
        let output = http(status, &[], body);
        let response = parse_http_response(&output.stdout);
        let verdict = classify(&output, response.as_ref());
        match (want, &verdict) {
            ("Fatal", GhVerdict::Fatal(_)) => {}
            ("Transient", GhVerdict::Transient(_)) => {}
            _ => panic!("status {status} classified as {verdict:?}"),
        }
    }

    let rate = http(
        403,
        &[("x-ratelimit-remaining", "0")],
        r#"{"message":"API rate limit exceeded"}"#,
    );
    assert!(matches!(
        classify(&rate, parse_http_response(&rate.stdout).as_ref()),
        GhVerdict::RateLimited(_)
    ));
    let limited = http(429, &[("retry-after", "30")], "slow down");
    assert!(matches!(
        classify(&limited, parse_http_response(&limited.stdout).as_ref()),
        GhVerdict::RateLimited(_)
    ));

    let no_http_auth = GhOutput {
        exit_code: Some(1),
        stdout: String::new(),
        stderr: "To get started with GitHub CLI, please run:  gh auth login".to_string(),
    };
    assert!(matches!(
        classify(&no_http_auth, None),
        GhVerdict::Fatal(ref message) if message.contains("not authenticated")
    ));
    let network = GhOutput {
        exit_code: Some(1),
        stdout: String::new(),
        stderr: "dial tcp: connection refused".to_string(),
    };
    assert!(matches!(classify(&network, None), GhVerdict::Transient(_)));
}

#[test]
fn gh_request_arguments_and_shell_quoting() {
    let request = GhRequest::get("repos/o/r/issues/7").if_none_match(Some("\"e1\""));
    assert_eq!(
        request.args(),
        vec![
            "api".to_string(),
            "-i".to_string(),
            "-H".to_string(),
            "If-None-Match: \"e1\"".to_string(),
            "repos/o/r/issues/7".to_string(),
        ]
    );
    assert_eq!(
        GhRequest::get("user").args(),
        vec!["api".to_string(), "-i".to_string(), "user".to_string()]
    );

    let line = shell_command_line(
        hrdr_tools::Shell::Posix,
        OsStr::new("/tmp/my gh"),
        &["api".to_string(), "a b".to_string(), "it's".to_string()],
    );
    assert_eq!(line, r"'/tmp/my gh' 'api' 'a b' 'it'\''s'");
    let powershell = shell_command_line(
        hrdr_tools::Shell::PowerShell,
        OsStr::new("gh"),
        &["it's".to_string()],
    );
    assert_eq!(powershell, "'gh' 'it''s'");
}

#[cfg(unix)]
#[test]
fn sandboxed_runner_spawns_an_explicit_program_path() {
    use std::os::unix::fs::PermissionsExt;

    with_root(|root| {
        let bin_dir = root.join("fake gh bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let script = bin_dir.join("gh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'HTTP/2 200 OK\\r\\nETag: \"e9\"\\r\\n\\r\\n{\"login\":\"me\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runner = SandboxedGhRunner::with_program(script.to_string_lossy().into_owned());
        let ctx = test_ctx(root);
        let output = block_on(runner.run(&GhRequest::get("user"), &ctx)).unwrap();
        assert_eq!(output.exit_code, Some(0), "{output:?}");
        let response = parse_http_response(&output.stdout).expect("script printed HTTP");
        assert_eq!(response.status, 200);
        assert_eq!(response.header_str("etag"), Some("\"e9\""));
        assert!(response.body.contains("me"));
    });
}

// ── issue polling, cursors, ETag and journal ──────────────────────────────

#[test]
fn issue_poll_baselines_then_emits_events_and_ignores_self() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![issue_target("o/r", 7)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        script_events(&fake, "o/r", 7, json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "w1",
            Some(targets),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty(), "baseline emits nothing: {events:?}");
        let state = load_watch(&state_dir, "w1").unwrap().unwrap();
        assert_eq!(state.viewer_login.as_deref(), Some("me"));
        let ts = &state.targets_state["issue:o/r#7"];
        assert_eq!(ts.object_etag.as_deref(), Some("\"i1\""));
        assert!(ts.comments_initialized);
        assert!(ts.events_initialized);
        assert_eq!(
            ts.html_url.as_deref(),
            Some("https://github.com/o/r/issues/7")
        );

        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("closed", &["bug"], &["alice"], "2026-01-02T00:00:00Z"),
                "\"i2\"",
            ),
        );
        let timeline = json!([
            state_event_json(1, "closed", "bob", "2026-01-02T00:00:00Z"),
            label_event_json(2, "labeled", "bob", "bug", "2026-01-02T00:00:00Z"),
            assignee_event_json(3, "assigned", "bob", "alice", "2026-01-02T00:00:00Z"),
            // Self-authored transitions are ignored.
            state_event_json(4, "closed", "me", "2026-01-02T00:00:01Z"),
            label_event_json(5, "labeled", "me", "wontfix", "2026-01-02T00:00:02Z"),
        ]);
        script_events(&fake, "o/r", 7, timeline.clone());
        fake.script_list(
            &comments_page("o/r", 7, None, 1),
            json!([
                comment_json(100, "bob", "hello @me please", "2026-01-02T00:00:01Z"),
                comment_json(101, "me", "my own @me", "2026-01-02T00:00:02Z"),
                comment_json(102, "bob", "hi @me-too", "2026-01-02T00:00:03Z"),
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "w1",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(
            !events
                .iter()
                .any(|event| event.actor.as_deref() == Some("me")),
            "self-authored events are ignored: {events:?}"
        );
        let mentions: Vec<&NurtureEvent> = events
            .iter()
            .filter(|event| event.kind == EventKind::Mention)
            .collect();
        assert_eq!(mentions.len(), 1, "{events:?}");
        assert!(mentions[0].summary.contains("hello @me"));
        let comments: Vec<&NurtureEvent> = events
            .iter()
            .filter(|event| event.kind == EventKind::IssueComment)
            .collect();
        assert_eq!(comments.len(), 2, "the self comment is skipped: {events:?}");
        let state_events: Vec<&NurtureEvent> = events
            .iter()
            .filter(|event| event.kind == EventKind::IssueState)
            .collect();
        assert_eq!(
            state_events.len(),
            3,
            "bob's three transitions; self ones filtered: {events:?}"
        );
        assert!(
            state_events
                .iter()
                .all(|event| event.actor.as_deref() == Some("bob"))
        );
        assert!(state_events.iter().any(|e| e.summary.contains("closed")));
        assert!(
            state_events
                .iter()
                .any(|e| e.summary.contains("label added: bug"))
        );
        assert!(
            state_events
                .iter()
                .any(|e| e.summary.contains("assigned to alice"))
        );
        let mut ids: Vec<&str> = events.iter().map(|event| event.id.as_str()).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total, "event ids are stable and unique");

        // A quiet poll after the state advanced emits nothing, and the primary
        // object is requested with If-None-Match.
        let mut state = load_watch(&state_dir, "w1").unwrap().unwrap();
        assert_eq!(state.pending.len(), 6, "events were journaled");
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();
        fake.script("repos/o/r/issues/7", not_modified("\"i2\""));
        script_events(&fake, "o/r", 7, timeline);
        fake.script_list(
            &comments_page("o/r", 7, Some("2026-01-02T00:00:03Z"), 1),
            json!([]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "w1",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "no replay after cursor advance: {events:?}"
        );
        let calls = fake.calls();
        let conditional = calls
            .iter()
            .find(|call| {
                call.endpoint == "repos/o/r/issues/7"
                    && call.headers.iter().any(|(_, value)| value == "\"i2\"")
            })
            .expect("If-None-Match sent from stored ETag");
        assert_eq!(
            conditional
                .headers
                .iter()
                .find(|(name, _)| name == "If-None-Match")
                .map(|(_, value)| value.as_str()),
            Some("\"i2\"")
        );
        let state = load_watch(&state_dir, "w1").unwrap().unwrap();
        assert_eq!(
            state.targets_state["issue:o/r#7"].comments_max_id,
            Some(102)
        );
        assert_eq!(
            state.targets_state["issue:o/r#7"].comments_since.as_deref(),
            Some("2026-01-02T00:00:03Z")
        );
    });
}

#[test]
fn poll_tool_emits_jsonl_reemits_pending_until_ack_and_status_reports_it() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let fake = FakeGh::new();

        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"e1\"",
            ),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        script_events(&fake, "o/r", 7, json!([]));
        let poll_tool = NurturePollTool::with_runner(fake_runner(&fake));
        let out = block_on(poll_tool.execute(
            json!({
                "watch_id": "issue-watch",
                "targets": [{"kind": "issue", "repo": "o/r", "number": 7}]
            }),
            &ctx,
        ))
        .unwrap();
        assert_eq!(out, "", "a quiet tick emits no report row");

        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-02-01T00:00:00Z"),
                "\"e1\"",
            ),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(
            &comments_page("o/r", 7, None, 1),
            json!([comment_json(5, "bob", "ping @me", "2026-02-01T00:00:00Z")]),
        );
        let first = block_on(poll_tool.execute(json!({"watch_id": "issue-watch"}), &ctx)).unwrap();
        let lines: Vec<NurtureEvent> = first
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{first}");
        let kinds: Vec<EventKind> = lines.iter().map(|event| event.kind).collect();
        assert!(kinds.contains(&EventKind::IssueComment));
        assert!(kinds.contains(&EventKind::Mention));
        let id_comment = lines
            .iter()
            .find(|event| event.kind == EventKind::IssueComment)
            .unwrap()
            .id
            .clone();
        let id_mention = lines
            .iter()
            .find(|event| event.kind == EventKind::Mention)
            .unwrap()
            .id
            .clone();
        let conditional = fake
            .calls()
            .into_iter()
            .find(|call| {
                call.endpoint == "repos/o/r/issues/7"
                    && call.headers.iter().any(|(_, value)| value == "\"e1\"")
            })
            .expect("issue request with If-None-Match");
        assert_eq!(
            conditional
                .headers
                .iter()
                .find(|(name, _)| name == "If-None-Match")
                .map(|(_, value)| value.as_str()),
            Some("\"e1\"")
        );

        // Unacknowledged events are re-emitted by the next poll, unchanged.
        fake.script("repos/o/r/issues/7", not_modified("\"e1\""));
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(
            &comments_page("o/r", 7, Some("2026-02-01T00:00:00Z"), 1),
            json!([]),
        );
        let again = block_on(poll_tool.execute(json!({"watch_id": "issue-watch"}), &ctx)).unwrap();
        assert_eq!(again, first, "pending events are re-emitted once, deduped");

        let ack = block_on(NurtureAckTool.execute(
            json!({"watch_id": "issue-watch", "event_ids": [id_comment]}),
            &ctx,
        ))
        .unwrap();
        let ack: Value = serde_json::from_str(&ack).unwrap();
        assert_eq!(ack["acknowledged"], json!([id_comment]));
        assert_eq!(ack["not_pending"], json!([]));
        assert_eq!(ack["pending_count"], json!(1));
        assert_eq!(ack["pending_ids"], json!([id_mention]));

        // After acking the first id the second remains pending; after both, a
        // quiet poll emits nothing and does not replay.
        fake.script("repos/o/r/issues/7", not_modified("\"e1\""));
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(
            &comments_page("o/r", 7, Some("2026-02-01T00:00:00Z"), 1),
            json!([]),
        );
        let one_left =
            block_on(poll_tool.execute(json!({"watch_id": "issue-watch"}), &ctx)).unwrap();
        assert_eq!(one_left.lines().count(), 1, "{one_left}");
        assert!(one_left.contains(&id_mention));
        let ack2 = block_on(NurtureAckTool.execute(
            json!({"watch_id": "issue-watch", "event_ids": [id_mention, id_mention]}),
            &ctx,
        ))
        .unwrap();
        let ack2: Value = serde_json::from_str(&ack2).unwrap();
        assert_eq!(ack2["acknowledged"], json!([id_mention]));
        assert_eq!(ack2["pending_count"], json!(0));
        let ack_again = block_on(NurtureAckTool.execute(
            json!({"watch_id": "issue-watch", "event_ids": [id_comment]}),
            &ctx,
        ))
        .unwrap();
        let ack_again: Value = serde_json::from_str(&ack_again).unwrap();
        assert_eq!(ack_again["acknowledged"], json!([]));
        assert_eq!(ack_again["not_pending"], json!([id_comment]));

        fake.script("repos/o/r/issues/7", not_modified("\"e1\""));
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(
            &comments_page("o/r", 7, Some("2026-02-01T00:00:00Z"), 1),
            json!([]),
        );
        let quiet = block_on(poll_tool.execute(json!({"watch_id": "issue-watch"}), &ctx)).unwrap();
        assert_eq!(quiet, "", "no replay after ack");

        let status =
            block_on(NurtureStatusTool.execute(json!({"watch_id": "issue-watch"}), &ctx)).unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        let watch = &status["watches"][0];
        assert_eq!(watch["watch_id"], "issue-watch");
        assert_eq!(watch["targets"].as_array().unwrap().len(), 1);
        assert_eq!(watch["pending_count"], 0);
        assert_eq!(watch["pending_ids"], json!([]));
        assert!(watch["last_error"].is_null());
        assert!(watch["lock_holder"].is_null());
        assert!(watch["cursors"]["issue:o/r#7"]["object_etag"] == json!("\"e1\""));
        assert!(watch["rate_limit"].is_object());
        assert!(root.join("state/watches/issue-watch.json").exists());
    });
}

#[test]
fn comment_pagination_reads_every_page() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![issue_target("o/r", 7)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        fake.script(
            &comments_page("o/r", 7, None, 1),
            linked_list(json!([comment_json(
                10,
                "bob",
                "one",
                "2026-01-01T00:00:01Z"
            )])),
        );
        fake.script_list(
            &comments_page("o/r", 7, None, 2),
            json!([comment_json(11, "bob", "two", "2026-01-01T00:00:02Z")]),
        );
        script_events(&fake, "o/r", 7, json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pages",
            Some(targets),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty(), "both baseline pages are silent");
        let state = load_watch(&state_dir, "pages").unwrap().unwrap();
        let ts = &state.targets_state["issue:o/r#7"];
        assert_eq!(ts.comments_max_id, Some(11));
        assert_eq!(ts.comments_since.as_deref(), Some("2026-01-01T00:00:02Z"));

        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-02T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script(
            &comments_page("o/r", 7, Some("2026-01-01T00:00:02Z"), 1),
            linked_list(json!([
                comment_json(12, "bob", "three", "2026-01-02T00:00:01Z"),
                comment_json(13, "bob", "four", "2026-01-02T00:00:02Z"),
            ])),
        );
        fake.script_list(
            &comments_page("o/r", 7, Some("2026-01-01T00:00:02Z"), 2),
            json!([comment_json(14, "bob", "five", "2026-01-02T00:00:03Z")]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pages",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 3, "{events:?}");
        let ids: Vec<&str> = events.iter().map(|event| event.id.as_str()).collect();
        assert!(ids.iter().all(|id| id.contains(":comment:")));
        assert!(
            fake.calls().iter().any(|call| call
                .endpoint
                .contains("comments?since=2026-01-01T00%3A00%3A01Z&per_page=100&page=2")),
            "page 2 requested: {:?}",
            fake.calls()
                .iter()
                .map(|call| &call.endpoint)
                .collect::<Vec<_>>()
        );
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.endpoint.ends_with("page=3")),
            "pagination stops at the last linked page"
        );
    });
}

// ── repo filters and list targets ─────────────────────────────────────────

#[test]
fn repo_target_filters_by_kind_author_label_and_state() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = NurtureTarget::parse(&json!({
            "kind": "repo",
            "repo": "o/r",
            "include_issues": true,
            "include_prs": false,
            "authors": ["alice"],
            "labels": ["bug"],
            "state": "open",
        }))
        .unwrap();

        script_viewer(&fake);
        let list_endpoint = page("repos/o/r/issues", &[("state", "all")], 1);
        fake.script_list(
            &list_endpoint,
            json!([
                {"number": 1, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "kept baseline", "html_url": "https://github.com/o/r/issues/1", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"},
                {"number": 2, "state": "open", "user": {"login": "bob"}, "labels": [{"name": "bug"}], "title": "wrong author"},
                {"number": 3, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "a PR", "pull_request": {}},
                {"number": 4, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "feature"}], "title": "wrong label"},
                {"number": 5, "state": "closed", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "closed item"},
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "repo-watch",
            Some(vec![target]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "repo-watch").unwrap().unwrap();
        let id = state.targets.first().unwrap().id();
        assert_eq!(
            state.targets_state[&id].known_items,
            Some([1, 2, 3, 4, 5].into_iter().collect()),
            "every seen item is remembered before filters apply"
        );

        let since_endpoint = page(
            "repos/o/r/issues",
            &[("state", "all"), ("since", "2025-12-31T23:59:59Z")],
            1,
        );
        fake.script_list(
            &since_endpoint,
            json!([
                {"number": 4, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "now matches on label", "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 5, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "reopened to match", "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 6, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "New matching", "html_url": "https://github.com/o/r/issues/6", "created_at": "2026-01-02T00:00:00Z"},
                {"number": 7, "state": "open", "user": {"login": "me"}, "labels": [{"name": "bug"}], "title": "own item"},
                {"number": 8, "state": "closed", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "closed"},
                {"number": 9, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "PR", "pull_request": {}},
                {"number": 10, "state": "open", "user": {"login": "bob"}, "labels": [{"name": "bug"}], "title": "wrong author"},
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "repo-watch",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(
            events.len(),
            1,
            "previously seen items that now match are not new: {events:?}"
        );
        assert_eq!(events[0].kind, EventKind::ItemOpened);
        assert_eq!(events[0].id, "item.opened:o/r#6:opened:issue");
        assert_eq!(events[0].actor.as_deref(), Some("alice"));
        assert!(events[0].summary.contains("new issue opened: New matching"));
        assert!(
            fake.calls()
                .iter()
                .any(|call| call.endpoint == since_endpoint),
            "subsequent repo poll asks only for items updated since the cursor: {:?}",
            fake.calls()
                .iter()
                .map(|call| &call.endpoint)
                .collect::<Vec<_>>()
        );
        let state = load_watch(&state_dir, "repo-watch").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&id].known_items,
            Some((1..=10).collect())
        );
    });
}

#[test]
fn repo_target_reports_pr_items_when_issues_are_excluded() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = NurtureTarget::parse(&json!({
            "kind": "repo",
            "repo": "o/r",
            "include_issues": false,
            "include_prs": true,
            "state": "all",
        }))
        .unwrap();
        let list_endpoint = page("repos/o/r/issues", &[("state", "all")], 1);
        script_viewer(&fake);
        fake.script_list(
            &list_endpoint,
            json!([
                {"number": 20, "state": "open", "user": {"login": "alice"}, "labels": [], "title": "issue skipped"},
                {"number": 21, "state": "open", "user": {"login": "alice"}, "labels": [], "title": "existing PR", "pull_request": {}},
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pr-repo",
            Some(vec![target]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        fake.script_list(
            &list_endpoint,
            json!([
                {"number": 21, "state": "open", "user": {"login": "alice"}, "labels": [], "title": "existing PR", "pull_request": {}},
                {"number": 22, "state": "open", "user": {"login": "bob"}, "labels": [], "title": "New PR", "pull_request": {}, "html_url": "https://github.com/o/r/pull/22", "created_at": "2026-01-02T00:00:00Z"},
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pr-repo",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].id, "item.opened:o/r#22:opened:PR");
        assert!(events[0].summary.contains("new PR opened: New PR"));
    });
}

// ── pull requests and the event taxonomy ──────────────────────────────────

#[test]
fn pr_poll_covers_review_comment_ci_state_ready_and_review_requested() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![pr_target("o/r", 9)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json(
                    "open",
                    false,
                    true,
                    json!(null),
                    "sha1",
                    &[],
                    "2026-01-01T00:00:00Z",
                ),
                "\"p1\"",
            ),
        );
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        script_commit(&fake, "o/r", "sha1", "bob");
        script_events(&fake, "o/r", 9, json!([]));
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pr-watch",
            Some(targets),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty(), "baseline silent: {events:?}");
        let state = load_watch(&state_dir, "pr-watch").unwrap().unwrap();
        let ts = &state.targets_state["pr:o/r#9"];
        assert_eq!(ts.head_author.as_deref(), Some("bob"));
        assert_eq!(ts.mergeable, None);
        assert_eq!(ts.ci_conclusion.as_deref(), Some("success"));
        assert_eq!(ts.ci_sha.as_deref(), Some("sha1"));

        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json(
                    "closed",
                    true,
                    false,
                    json!(true),
                    "sha1",
                    &["me"],
                    "2026-01-02T00:00:00Z",
                ),
                "\"p2\"",
            ),
        );
        fake.script_list(
            &comments_page("o/r", 9, None, 1),
            json!([comment_json(
                20,
                "bob",
                "please look @me",
                "2026-01-02T00:00:01Z"
            )]),
        );
        fake.script_list(
            &review_comments_page("o/r", 9, None, 1),
            json!([comment_json(
                30,
                "carol",
                "inline note",
                "2026-01-02T00:00:02Z"
            )]),
        );
        fake.script_list(
            &reviews_page("o/r", 9),
            json!([review_json(
                40,
                "bob",
                "APPROVED",
                "looks good @me",
                "2026-01-02T00:00:03Z"
            )]),
        );
        script_events(
            &fake,
            "o/r",
            9,
            json!([
                state_event_json(10, "merged", "bob", "2026-01-02T00:00:00Z"),
                state_event_json(11, "ready_for_review", "bob", "2026-01-02T00:00:00Z"),
                review_requested_event_json(12, "bob", "me", "2026-01-02T00:00:00Z"),
            ]),
        );
        let (checks, status) = ci_outputs("failure");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pr-watch",
            None,
            NOW + 60,
        ))
        .unwrap();
        let kinds: Vec<EventKind> = events.iter().map(|event| event.kind).collect();
        for expected in [
            EventKind::PrState,
            EventKind::PrReadyForReview,
            EventKind::ReviewRequested,
            EventKind::PrComment,
            EventKind::PrReviewComment,
            EventKind::PrReview,
            EventKind::PrCi,
            EventKind::Mention,
        ] {
            assert!(
                kinds.contains(&expected),
                "missing {expected:?} in {kinds:?}: {events:?}"
            );
        }
        assert!(
            !kinds.contains(&EventKind::PrMergeable),
            "unknown first mergeable read gives no event: {events:?}"
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == EventKind::Mention)
                .count(),
            2,
            "one mention from the comment and one from the review: {events:?}"
        );
        assert!(
            events.iter().any(|event| {
                event.kind == EventKind::PrState && event.summary.contains("merged")
            })
        );
        assert!(
            events
                .iter()
                .any(|event| event.kind == EventKind::PrCi && event.summary.contains("failure"))
        );
        let ci_event = events
            .iter()
            .find(|event| event.kind == EventKind::PrCi)
            .unwrap();
        assert_eq!(
            ci_event.url.as_deref(),
            Some("https://ghe.example/o/r/commit/sha1/checks"),
            "CI link uses the PR host"
        );
        assert!(ci_event.id.contains("sha1:success->failure:"));
        assert!(events.iter().any(|event| {
            event.kind == EventKind::ReviewRequested && event.summary.contains("review")
        }));
    });
}

#[test]
fn unknown_and_null_mergeability_is_skipped_until_a_known_change() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![pr_target("o/r", 9)];
        let poll = |mergeable: Value, updated: &str, now: u64| {
            fake.script(
                "repos/o/r/pulls/9",
                json_http(
                    pr_json("open", false, false, mergeable, "sha1", &[], updated),
                    "\"p\"",
                ),
            );
            if now == NOW {
                script_viewer(&fake);
                script_events(&fake, "o/r", 9, json!([]));
                fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
                fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
                fake.script_list(&reviews_page("o/r", 9), json!([]));
                script_commit(&fake, "o/r", "sha1", "bob");
                let (checks, status) = ci_outputs("success");
                fake.script("repos/o/r/commits/sha1/check-runs", checks);
                fake.script("repos/o/r/commits/sha1/status", status);
            } else {
                script_pr_quiet_extras(&fake, "o/r", 9, "sha1", None, None);
            }
            block_on(poll_watch(
                fake.as_ref(),
                &ctx,
                &state_dir,
                "mergeable",
                (now == NOW).then(|| targets.clone()),
                now,
            ))
            .unwrap()
        };

        assert!(poll(json!(null), "t0", NOW).is_empty());
        assert!(
            poll(json!(true), "t1", NOW + 60).is_empty(),
            "unknown -> known is not an event"
        );
        assert!(
            poll(json!(null), "t2", NOW + 120).is_empty(),
            "null does not clear a known value"
        );
        let state = load_watch(&state_dir, "mergeable").unwrap().unwrap();
        assert_eq!(state.targets_state["pr:o/r#9"].mergeable, Some(true));
        assert!(
            poll(json!(true), "t3", NOW + 180).is_empty(),
            "known -> same known is quiet"
        );
        let events = poll(json!(false), "t4", NOW + 240);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrMergeable);
        assert!(events[0].summary.contains("conflicted"));
    });
}

// ── rate limit, backoff and fatal errors ──────────────────────────────────

#[test]
fn rate_limit_pauses_quietly_and_then_resumes() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![issue_target("o/r", 7)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        script_events(&fake, "o/r", 7, json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "rate",
            Some(targets),
            NOW,
        ))
        .unwrap();

        fake.script(
            "repos/o/r/issues/7",
            http(
                429,
                &[
                    ("retry-after", "60"),
                    ("x-ratelimit-limit", "5000"),
                    ("x-ratelimit-remaining", "0"),
                    ("x-ratelimit-reset", "1700000060"),
                    ("x-ratelimit-resource", "core"),
                ],
                r#"{"message":"secondary rate limit"}"#,
            ),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "rate",
            None,
            NOW + 10,
        ))
        .unwrap();
        assert!(events.is_empty(), "rate-limited poll stays quiet");
        let state = load_watch(&state_dir, "rate").unwrap().unwrap();
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("rate limit"))
        );
        assert_eq!(state.rate_limit.limit, Some(5000));
        assert_eq!(state.rate_limit.remaining, Some(0));
        assert_eq!(state.rate_limit.resource.as_deref(), Some("core"));
        assert_eq!(state.rate_limit.consecutive_failures, 1);
        let paused = state.rate_limit.paused_until.expect("paused until");
        assert!((NOW + 70..=NOW + 75).contains(&paused), "{paused}");

        let calls_before = fake.call_count();
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "rate",
            None,
            NOW + 11,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert_eq!(
            fake.call_count(),
            calls_before,
            "a paused poll makes no requests"
        );

        fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "rate",
            None,
            paused + 1,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert!(fake.call_count() > calls_before, "the poll resumed");
        let state = load_watch(&state_dir, "rate").unwrap().unwrap();
        assert_eq!(state.rate_limit.consecutive_failures, 0);
        assert!(state.last_error.is_none());
        assert_eq!(state.last_success_at, Some(paused + 1));
    });
}

#[test]
fn transient_failures_back_off_with_jitter_and_stay_quiet() {
    assert_eq!(transient_backoff_secs(1), 5);
    assert_eq!(transient_backoff_secs(2), 10);
    assert_eq!(transient_backoff_secs(3), 20);
    assert_eq!(transient_backoff_secs(7), 300);
    assert_eq!(transient_backoff_secs(99), 300);

    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![issue_target("o/r", 7)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        script_events(&fake, "o/r", 7, json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "transient",
            Some(targets),
            NOW,
        ))
        .unwrap();

        fake.script("repos/o/r/issues/7", http(500, &[], "boom"));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "transient",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty(), "a transient failure stays quiet");
        let state = load_watch(&state_dir, "transient").unwrap().unwrap();
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("HTTP 500"))
        );
        assert_eq!(state.rate_limit.consecutive_failures, 1);
        let paused = state.rate_limit.paused_until.expect("backoff pause");
        assert!(
            (NOW + 65..=NOW + 70).contains(&paused),
            "5s base plus at most 5s jitter: {paused}"
        );
        let calls_before = fake.call_count();
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "transient",
            None,
            NOW + 61,
        ))
        .unwrap();
        assert_eq!(fake.call_count(), calls_before);

        fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "transient",
            None,
            paused + 1,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "transient").unwrap().unwrap();
        assert_eq!(state.rate_limit.consecutive_failures, 0);
        assert!(state.last_error.is_none());
    });
}

#[test]
fn rate_limit_headers_on_success_pause_the_next_request() {
    let output = http(
        200,
        &[
            ("x-ratelimit-limit", "5000"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1010"),
            ("x-ratelimit-resource", "core"),
        ],
        "{}",
    );
    let response = parse_http_response(&output.stdout).unwrap();
    let mut rate = RateLimitState::default();
    rate.observe_headers(&response, 1000);
    assert_eq!(rate.limit, Some(5000));
    assert_eq!(rate.remaining, Some(0));
    assert_eq!(rate.reset_at, Some(1010));
    assert_eq!(rate.resource.as_deref(), Some("core"));
    let paused = rate.paused_until.expect("paused at reset");
    assert!((1010..=1015).contains(&paused), "{paused}");
    assert!(rate.is_paused(1009));
    assert!(!rate.is_paused(paused));
}

#[test]
fn fatal_auth_and_scope_errors_stop_clearly() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();

        // 401 on the `/user` lookup: no watch existed yet, yet the spec is
        // saved with the error and the call fails clearly.
        fake.script("user", http(401, &[], r#"{"message":"Bad credentials"}"#));
        let err = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "auth",
            Some(vec![issue_target("o/r", 7)]),
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("401"), "{err}");
        assert!(err.contains("gh auth login"), "{err}");
        let state = load_watch(&state_dir, "auth").unwrap().unwrap();
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("401"))
        );
        assert!(state.pending.is_empty());

        // A scope 403 is fatal, not a rate-limit pause.
        let mut saved = WatchState::new("scope", vec![issue_target("o/r", 7)]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();
        fake.script(
            "repos/o/r/issues/7",
            http(
                403,
                &[("x-ratelimit-remaining", "50")],
                r#"{"message":"Resource not accessible by integration"}"#,
            ),
        );
        let err = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "scope",
            None,
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("403"), "{err}");
        assert!(err.contains("denied") || err.contains("scope"), "{err}");
        let state = load_watch(&state_dir, "scope").unwrap().unwrap();
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("403"))
        );
        assert!(state.rate_limit.paused_until.is_none());

        // `gh` failing before any HTTP response with an auth message is fatal.
        let mut saved = WatchState::new("no-http", vec![issue_target("o/r", 7)]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();
        fake.script(
            "repos/o/r/issues/7",
            GhOutput {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "To get started with GitHub CLI, please run:  gh auth login".to_string(),
            },
        );
        let err = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "no-http",
            None,
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("not authenticated"), "{err}");
        assert!(err.contains("gh auth login"), "{err}");
    });
}

// ── locks, persisted state and tool surface ───────────────────────────────

#[test]
fn request_budget_rotates_targets_and_reports_the_early_stop() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 3;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let mut saved = WatchState::new(
            "budget",
            vec![issue_target("o/r", 1), issue_target("o/r", 2)],
        );
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        // Poll 1 spends the budget on target 1 and reports the early stop.
        fake.script(
            "repos/o/r/issues/1",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 1, json!([]));
        fake.script_list(&comments_page("o/r", 1, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "budget",
            None,
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert_eq!(
            fake.call_count(),
            3,
            "one issue target costs three requests"
        );
        assert!(
            fake.calls()
                .iter()
                .all(|call| !call.endpoint.contains("/issues/2"))
        );
        let state = load_watch(&state_dir, "budget").unwrap().unwrap();
        assert!(
            state.notes.iter().any(|note| note.contains("budget")),
            "the early stop is reported: {:?}",
            state.notes
        );
        assert!(
            state.notes.iter().any(|note| note.contains("issue o/r#2")),
            "the early-stop note names the stopped target: {:?}",
            state.notes
        );
        assert!(state.last_error.is_none());
        assert!(
            state.last_success_at.is_none(),
            "a budget-truncated poll is not recorded as a clean success"
        );
        assert_eq!(state.next_target_index, 1);

        // Poll 2 resumes at the second target instead of starving it.
        fake.script(
            "repos/o/r/issues/2",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i2\"",
            ),
        );
        script_events(&fake, "o/r", 2, json!([]));
        fake.script_list(&comments_page("o/r", 2, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "budget",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert_eq!(fake.call_count(), 6);
        assert!(
            fake.calls()[3..]
                .iter()
                .all(|call| call.endpoint != "user" && !call.endpoint.contains("/issues/1")),
            "the second target is polled next: {:?}",
            fake.calls()[3..]
                .iter()
                .map(|call| &call.endpoint)
                .collect::<Vec<_>>()
        );
        let state = load_watch(&state_dir, "budget").unwrap().unwrap();
        assert_eq!(
            state.targets_state["issue:o/r#2"].object_etag.as_deref(),
            Some("\"i2\"")
        );
        assert_eq!(state.next_target_index, 0);
        assert!(
            state.notes.iter().any(|note| note.contains("issue o/r#1")),
            "the early-stop note names the target cut off by the budget: {:?}",
            state.notes
        );

        // A budget that fits both targets completes cleanly and clears the note.
        ctx.nurture.max_requests_per_poll = 6;
        fake.script("repos/o/r/issues/1", not_modified("\"i1\""));
        fake.script_list(&comments_page("o/r", 1, None, 1), json!([]));
        fake.script("repos/o/r/issues/2", not_modified("\"i2\""));
        fake.script_list(&comments_page("o/r", 2, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "budget",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "budget").unwrap().unwrap();
        assert!(state.notes.is_empty(), "{:?}", state.notes);
        assert_eq!(state.last_success_at, Some(NOW + 120));
    });
}

#[test]
fn a_state_file_cannot_name_a_different_watch_or_escape_the_dir() {
    with_root(|root| {
        let dir = root.join("state");
        let path = watch_path(&dir, "good");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let state = WatchState::new("other", vec![issue_target("o/r", 1)]);
        let mut value = serde_json::to_value(&state).unwrap();
        value["watch_id"] = json!("../escape");
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let err = load_watch(&dir, "good").unwrap_err().to_string();
        assert!(err.contains("names watch"), "{err}");
        assert!(!root.join("escape.json").exists());

        let mut bad = state;
        bad.watch_id = "../escape".to_string();
        assert!(save_watch(&dir, &bad).is_err());
    });
}

#[test]
fn watch_lock_contention_names_the_holder_and_stale_locks_are_reaped() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let mut saved = WatchState::new("locked", vec![issue_target("o/r", 7)]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        let held = StoreLock::acquire(
            &watch_path(&state_dir, "locked"),
            StoreKind::NurtureWatch,
            false,
        )
        .unwrap();
        let err = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "locked",
            None,
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(&format!("held by live process {}", std::process::id())),
            "{err}"
        );
        assert!(
            fake.calls().is_empty(),
            "a contended poll makes no requests"
        );

        // Status stays readable while the lock is held and names the holder.
        let status =
            block_on(NurtureStatusTool.execute(json!({"watch_id": "locked"}), &ctx)).unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(
            status["watches"][0]["lock_holder"]["pid"],
            json!(std::process::id())
        );

        // Ack is a state mutation too and refuses with the holder named.
        let ack = block_on(
            NurtureAckTool.execute(json!({"watch_id": "locked", "event_ids": ["x"]}), &ctx),
        )
        .unwrap_err()
        .to_string();
        assert!(ack.contains("held by live process"), "{ack}");

        drop(held);
        // A stale lock from a dead PID is reaped and the poll proceeds.
        let lock_path = root.join("state/watches/locked.json.lock");
        let old = hrdr_tools::unix_now().saturating_sub(120);
        std::fs::write(&lock_path, format!("4294967294 {old}")).unwrap();
        let status =
            block_on(NurtureStatusTool.execute(json!({"watch_id": "locked"}), &ctx)).unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        assert!(
            status["watches"][0]["lock_holder"].is_null(),
            "a dead process's stale lock is not reported as a live holder: {status}"
        );
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "locked",
            None,
            NOW,
        ))
        .unwrap();
        assert!(!lock_path.exists(), "poll releases its lock");
    });
}

#[test]
fn state_round_trips_owner_only_and_status_lists_watches() {
    with_root(|root| {
        let dir = default_state_dir().expect("a state dir in the sandbox");
        hrdr_test_support::assert_sandboxed(&dir);
        assert_eq!(
            dir,
            PathBuf::from(std::env::var("XDG_STATE_HOME").unwrap())
                .join("hrdr")
                .join("nurture")
        );
        let targets: Vec<NurtureTarget> = [
            json!({"kind": "issue", "repo": "o/r", "number": 1}),
            json!({"kind": "pr", "repo": "o/r", "number": 2}),
            json!({"kind": "mine_prs", "repo": "o/r"}),
            json!({"kind": "repo", "repo": "o/r", "authors": ["alice"], "labels": ["bug"]}),
            json!({"kind": "org", "org": "acme", "include_repos": ["infra"]}),
        ]
        .iter()
        .map(|value| NurtureTarget::parse(value).unwrap())
        .collect();
        let mut state = WatchState::new("roundtrip-watch", targets.clone());
        state.viewer_login = Some("me".to_string());
        state.last_poll_at = Some(NOW);
        state.last_success_at = Some(NOW - 1);
        state.last_error = Some("transient: HTTP 500".to_string());
        state.rate_limit.limit = Some(5000);
        state.rate_limit.remaining = Some(17);
        state.rate_limit.reset_at = Some(NOW + 100);
        state.rate_limit.resource = Some("core".to_string());
        state.rate_limit.consecutive_failures = 2;
        let issue_id = targets[0].id();
        let ts = super::state::TargetState {
            object_etag: Some("\"etag-1\"".to_string()),
            comments_initialized: true,
            comments_since: Some("2026-01-01T00:00:00Z".to_string()),
            comments_max_id: Some(42),
            ..Default::default()
        };
        state.targets_state.insert(issue_id.clone(), ts);
        let event = NurtureEvent {
            id: "issue.comment:o/r#1:comment:42".to_string(),
            kind: EventKind::IssueComment,
            repo: "o/r".to_string(),
            number: 1,
            actor: Some("bob".to_string()),
            url: None,
            timestamp: Some("2026-01-01T00:00:00Z".to_string()),
            summary: "bob commented: hi".to_string(),
        };
        assert!(state.insert_pending(event.clone()));
        assert!(
            !state.insert_pending(event),
            "pending journal dedupes by id"
        );
        save_watch(&dir, &state).unwrap();
        let loaded = load_watch(&dir, "roundtrip-watch").unwrap().unwrap();
        assert_eq!(loaded, state);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dirs = [dir.clone(), dir.join("watches")];
            for opened in dirs {
                let mode = std::fs::metadata(&opened).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{} must be owner-only", opened.display());
            }
            let file = watch_path(&dir, "roundtrip-watch");
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "watch state must be owner-only");
        }

        let ctx = ToolContext::new(root.to_path_buf());
        let out = block_on(NurtureStatusTool.execute(json!({}), &ctx)).unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        let watch = out["watches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["watch_id"] == "roundtrip-watch")
            .expect("round-trip watch listed");
        assert_eq!(watch["targets"].as_array().unwrap().len(), 5);
        assert_eq!(watch["pending_count"], 1);
        assert_eq!(
            watch["pending_ids"],
            json!(["issue.comment:o/r#1:comment:42"])
        );
        assert_eq!(watch["last_error"], "transient: HTTP 500");
        assert_eq!(
            watch["cursors"][&issue_id]["object_etag"],
            json!("\"etag-1\"")
        );
        assert_eq!(watch["rate_limit"]["remaining"], 17);
        assert!(watch["lock_holder"].is_null());
    });
}

#[test]
fn agent_registers_nurture_tools_outside_jail_and_passes_config_through() {
    with_root(|root| {
        let agent = crate::Agent::new(crate::AgentConfig {
            cwd: root.to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let names: Vec<String> = agent.tools().into_iter().map(|(name, _)| name).collect();
        for tool in ["nurture_poll", "nurture_status", "nurture_ack"] {
            assert!(
                names.iter().any(|name| name == tool),
                "missing {tool}: {names:?}"
            );
        }
        let jailed = crate::Agent::new(crate::AgentConfig {
            cwd: root.to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::Jail,
            session_sandbox: hrdr_tools::SandboxMode::Jail,
            ..Default::default()
        })
        .unwrap();
        let jailed_names: Vec<String> = jailed.tools().into_iter().map(|(name, _)| name).collect();
        assert!(
            !jailed_names.iter().any(|name| name.starts_with("nurture")),
            "jail gets no nurture tools: {jailed_names:?}"
        );
        let sub = crate::Agent::new(crate::subagent_base_config(&crate::AgentConfig {
            cwd: root.to_path_buf(),
            ..Default::default()
        }))
        .unwrap();
        let sub_names: Vec<String> = sub.tools().into_iter().map(|(name, _)| name).collect();
        assert!(
            !sub_names.iter().any(|name| name.starts_with("nurture")),
            "delegated sub-agents get no session nurture tools: {sub_names:?}"
        );

        let configured = crate::Agent::new(crate::AgentConfig {
            cwd: root.to_path_buf(),
            nurture: NurtureConfig {
                poll_interval_secs: 42,
                max_targets_per_watch: 3,
                max_requests_per_poll: 9,
                owned_repos: vec!["me/repo".to_string()],
            },
            ..Default::default()
        })
        .unwrap();
        assert_eq!(configured.ctx.nurture.poll_interval_secs, 42);
        assert_eq!(configured.ctx.nurture.max_targets_per_watch, 3);
        assert_eq!(configured.ctx.nurture.max_requests_per_poll, 9);
        assert_eq!(
            configured.ctx.nurture.owned_repos,
            vec!["me/repo".to_string()]
        );
        assert_eq!(configured.ctx.nurture_state_dir, default_state_dir());
    });
}

// ── unsupported targets, self-authored transitions and review/CI edges ────

#[test]
fn mine_prs_and_org_are_refused_up_front_instead_of_dead_or_fatal_mid_loop() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let mine_prs = NurtureTarget::parse(&json!({"kind": "mine_prs", "repo": "o/r"})).unwrap();
        let err = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-prs",
            Some(vec![mine_prs]),
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("mine_prs"), "{err}");
        assert!(err.contains("not polled yet"), "{err}");
        assert_eq!(
            fake.call_count(),
            0,
            "unsupported target is refused before any request, not silently dead"
        );
        let state = load_watch(&state_dir, "mine-prs").unwrap().unwrap();
        assert_eq!(state.notes.len(), 1);
        assert!(state.notes[0].contains("mine_prs"));
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("mine_prs"))
        );

        let org = NurtureTarget::parse(&json!({"kind": "org", "org": "acme"})).unwrap();
        let err = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-only",
            Some(vec![org]),
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("org acme"), "{err}");
        assert!(err.contains("not polled yet"), "{err}");
        assert_eq!(
            fake.call_count(),
            0,
            "org-only watch refused before any request"
        );
    });
}

#[test]
fn org_target_is_noted_while_the_supported_target_still_polls() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![
            issue_target("o/r", 7),
            NurtureTarget::parse(&json!({"kind": "org", "org": "acme"})).unwrap(),
        ];
        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mixed",
            Some(targets),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "mixed").unwrap().unwrap();
        assert!(state.last_error.is_none(), "org does not abort the watch");
        assert_eq!(state.notes.len(), 1, "{:?}", state.notes);
        assert!(state.notes[0].contains("org acme"));

        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-02T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(
            &comments_page("o/r", 7, None, 1),
            json!([comment_json(
                1,
                "bob",
                "still watching",
                "2026-01-02T00:00:00Z"
            )]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mixed",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "supported target still emits: {events:?}");
        assert_eq!(events[0].kind, EventKind::IssueComment);
        let status =
            block_on(NurtureStatusTool.execute(json!({"watch_id": "mixed"}), &ctx)).unwrap();
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["watches"][0]["notes"].as_array().unwrap().len(), 1);
        assert!(
            status["watches"][0]["notes"][0]
                .as_str()
                .unwrap()
                .contains("org acme")
        );
    });
}

#[test]
fn pr_ci_emits_on_new_head_and_revisited_transitions_get_distinct_ids() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![pr_target("o/r", 9)];

        // Baseline on sha1, CI success.
        script_viewer(&fake);
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("open", false, false, json!(true), "sha1", &[], "t0"),
                "\"p1\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "bob");
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs_at("success", "t1", 7);
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "ci-head",
            Some(targets),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());

        // New head sha2 arrives already failing: first observation on the new
        // head still emits pr.ci.
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("open", false, false, json!(true), "sha2", &[], "t2"),
                "\"p2\"",
            ),
        );
        script_commit(&fake, "o/r", "sha2", "bob");
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs_at("failure", "t2", 8);
        fake.script("repos/o/r/commits/sha2/check-runs", checks);
        fake.script("repos/o/r/commits/sha2/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "ci-head",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrCi);
        let first_id = events[0].id.clone();
        assert!(
            first_id.contains("sha2:success->failure:t2:8"),
            "{first_id}"
        );
        assert_eq!(
            events[0].url.as_deref(),
            Some("https://ghe.example/o/r/commit/sha2/checks")
        );
        let mut state = load_watch(&state_dir, "ci-head").unwrap().unwrap();
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        // Same head revisits success with a new CI run/timestamp: new id.
        fake.script("repos/o/r/pulls/9", not_modified("\"p2\""));
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs_at("success", "t3", 9);
        fake.script("repos/o/r/commits/sha2/check-runs", checks);
        fake.script("repos/o/r/commits/sha2/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "ci-head",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrCi);
        assert!(events[0].id.contains("sha2:failure->success:t3:9"));
        assert_ne!(events[0].id, first_id, "revisited transition gets a new id");
    });
}

#[test]
fn self_authored_pr_close_mergeable_and_ci_changes_are_ignored() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![pr_target("o/r", 9)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("open", false, false, json!(true), "sha1", &[], "t0"),
                "\"p1\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "bob");
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs_at("success", "t1", 7);
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "self-pr",
            Some(targets),
            NOW,
        ))
        .unwrap();

        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("closed", true, false, json!(false), "sha2", &[], "t2"),
                "\"p2\"",
            ),
        );
        script_commit(&fake, "o/r", "sha2", "me");
        script_events(
            &fake,
            "o/r",
            9,
            json!([
                state_event_json(20, "merged", "me", "t2"),
                state_event_json(21, "ready_for_review", "me", "t2"),
            ]),
        );
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs_at("failure", "t2", 8);
        fake.script("repos/o/r/commits/sha2/check-runs", checks);
        fake.script("repos/o/r/commits/sha2/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "self-pr",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "own merge/ready, own-head mergeable and own-head CI all suppressed: {events:?}"
        );
        let state = load_watch(&state_dir, "self-pr").unwrap().unwrap();
        let ts = &state.targets_state["pr:o/r#9"];
        assert_eq!(ts.head_author.as_deref(), Some("me"));
        assert_eq!(ts.mergeable, Some(false));
        assert_eq!(ts.ci_conclusion.as_deref(), Some("failure"));
        assert_eq!(ts.events_max_id, Some(21));
    });
}

#[test]
fn review_dismissal_emits_when_a_known_review_changes_state() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![pr_target("o/r", 9)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("open", false, false, json!(true), "sha1", &[], "t0"),
                "\"p1\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "bob");
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "review-state",
            Some(targets),
            NOW,
        ))
        .unwrap();

        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("open", false, false, json!(true), "sha1", &[], "t1"),
                "\"p1\"",
            ),
        );
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(
            &reviews_page("o/r", 9),
            json!([review_json(40, "bob", "APPROVED", "looks good", "t1")]),
        );
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "review-state",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrReview);
        assert!(events[0].summary.contains("approved"));
        let approved_id = events[0].id.clone();
        let mut state = load_watch(&state_dir, "review-state").unwrap().unwrap();
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("open", false, false, json!(true), "sha1", &[], "t2"),
                "\"p1\"",
            ),
        );
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(
            &reviews_page("o/r", 9),
            json!([review_json(40, "bob", "DISMISSED", "looks good", "t2")]),
        );
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "review-state",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrReview);
        assert!(events[0].summary.contains("dismissed"));
        assert_ne!(events[0].id, approved_id);
        assert!(events[0].id.contains("APPROVED->DISMISSED"));
        let state = load_watch(&state_dir, "review-state").unwrap().unwrap();
        assert_eq!(
            state.targets_state["pr:o/r#9"]
                .review_states
                .get("40")
                .map(String::as_str),
            Some("DISMISSED")
        );
    });
}

#[test]
fn missing_gh_program_is_fatal_not_a_quiet_transient_backoff() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let runner = SandboxedGhRunner::with_program("definitely-missing-gh");
        let err = block_on(poll_watch(
            &runner,
            &ctx,
            &state_dir,
            "missing-gh",
            Some(vec![issue_target("o/r", 7)]),
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("definitely-missing-gh"), "{err}");
        assert!(err.contains("not found"), "{err}");
        let state = load_watch(&state_dir, "missing-gh").unwrap().unwrap();
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("definitely-missing-gh"))
        );
        assert!(
            state.rate_limit.paused_until.is_none(),
            "a missing program fails clearly instead of backing off quietly"
        );
        assert_eq!(state.rate_limit.consecutive_failures, 0);
    });
}

// ── tool schemas, refusals and narrowing ──────────────────────────────────

#[test]
fn tool_schemas_and_refusals_are_exact() {
    with_root(|root| {
        let fake = FakeGh::new();
        let poll = NurturePollTool::with_runner(fake_runner(&fake));
        let status = NurtureStatusTool;
        let ack = NurtureAckTool;

        let poll_schema = poll.parameters();
        assert_eq!(poll_schema["required"], json!(["watch_id"]));
        assert_eq!(poll_schema["additionalProperties"], false);
        assert!(poll_schema["properties"]["watch_id"].is_object());
        assert!(poll_schema["properties"]["targets"].is_object());
        let status_schema = status.parameters();
        assert_eq!(status_schema["additionalProperties"], false);
        assert!(status_schema["properties"]["watch_id"].is_object());
        assert!(status_schema.get("required").is_none());
        let ack_schema = ack.parameters();
        assert_eq!(ack_schema["required"], json!(["watch_id", "event_ids"]));
        assert_eq!(ack_schema["additionalProperties"], false);
        assert!(ack_schema["properties"]["event_ids"]["items"].is_object());
        assert!(!poll.read_only());
        assert!(status.read_only());
        assert!(poll.repeatable());

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(NurturePollTool::with_runner(fake_runner(&fake))));
        registry.register(Arc::new(NurtureStatusTool));
        registry.register(Arc::new(NurtureAckTool));
        let mut ctx = test_ctx(root);

        let err = block_on(registry.execute("nurture_poll", json!({}), &ctx))
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid nurture_poll args"), "{err}");
        let err =
            block_on(registry.execute("nurture_poll", json!({"watch_id": "w", "bogus": 1}), &ctx))
                .unwrap_err()
                .to_string();
        assert!(err.contains("bogus"), "{err}");
        let err = block_on(registry.execute("nurture_poll", json!({"watch_id": "../x"}), &ctx))
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid watch_id"), "{err}");
        let err = block_on(registry.execute("nurture_poll", json!({"watch_id": "missing"}), &ctx))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no saved watch"), "{err}");
        let err = block_on(registry.execute(
            "nurture_poll",
            json!({"watch_id": "empty", "targets": []}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("at least one target"), "{err}");
        let err = block_on(registry.execute(
            "nurture_poll",
            json!({"watch_id": "bad-kind", "targets": [{"kind": "wat", "repo": "o/r"}]}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown nurture target kind"), "{err}");
        let err = block_on(registry.execute(
            "nurture_poll",
            json!({"watch_id": "bad-repo", "targets": [{"kind": "issue", "repo": "nope", "number": 1}]}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("owner/name"), "{err}");
        let err = block_on(registry.execute(
            "nurture_poll",
            json!({"watch_id": "dup", "targets": [
                {"kind": "issue", "repo": "o/r", "number": 1},
                {"kind": "issue", "repo": "o/r", "number": 1},
            ]}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("duplicate target"), "{err}");
        ctx.nurture.max_targets_per_watch = 1;
        let err = block_on(registry.execute(
            "nurture_poll",
            json!({"watch_id": "too-many", "targets": [
                {"kind": "issue", "repo": "o/r", "number": 1},
                {"kind": "issue", "repo": "o/r", "number": 2},
            ]}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("max_targets_per_watch"), "{err}");

        let err =
            block_on(registry.execute("nurture_status", json!({"watch_id": "missing"}), &ctx))
                .unwrap_err()
                .to_string();
        assert!(err.contains("no saved watch"), "{err}");
        let err = block_on(registry.execute("nurture_status", json!({"bogus": 1}), &ctx))
            .unwrap_err()
            .to_string();
        assert!(err.contains("bogus"), "{err}");

        let err = block_on(registry.execute("nurture_ack", json!({"watch_id": "w"}), &ctx))
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid nurture_ack args"), "{err}");
        let err = block_on(registry.execute(
            "nurture_ack",
            json!({"watch_id": "w", "event_ids": []}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("at least one event id"), "{err}");
        let err = block_on(registry.execute(
            "nurture_ack",
            json!({"watch_id": "w", "event_ids": ["  "]}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("non-empty"), "{err}");
        let err = block_on(registry.execute(
            "nurture_ack",
            json!({"watch_id": "missing", "event_ids": ["id"]}),
            &ctx,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("no saved watch"), "{err}");

        // `nurture_poll` still runs under no_watches/no_background.
        ctx.narrowing = hrdr_tools::Narrowing {
            no_watches: true,
            no_background: true,
            ..Default::default()
        };
        ctx.nurture.max_targets_per_watch = 25;
        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        script_events(&fake, "o/r", 7, json!([]));
        let out = block_on(registry.execute(
            "nurture_poll",
            json!({"watch_id": "narrowed", "targets": [{"kind": "issue", "repo": "o/r", "number": 7}]}),
            &ctx,
        ))
        .expect("one-shot poll is allowed under no_watches");
        assert_eq!(out, "");
        assert!(fake.call_count() > 0);

        let arm = hrdr_tools::check_narrowing("nurture_arm", &json!({}), &ctx.narrowing)
            .unwrap_err()
            .to_string();
        assert!(arm.contains("nurture_poll"), "{arm}");
    });
}
