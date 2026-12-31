//! Expanded targets: `mine_prs` authored pull requests, `org` repo discovery
//! through its cached repo list, whole-repo filter expansion, pagination and
//! the shared budget and rate-limit pause across expanded children.

use serde_json::json;

use super::super::org_cache::{
    OrgRepo,
    load_org_cache,
    org_cache_path,
};
use super::super::poll_org::select_repos;
use super::*;

/// The authored-PR listing endpoint for `page_no`.
fn pulls_page(repo: &str, page_no: u32) -> String {
    page(
        &format!("repos/{repo}/pulls"),
        &[
            ("state", "open"),
            ("sort", "updated"),
            ("direction", "desc"),
        ],
        page_no,
    )
}

/// The org repository listing endpoint for `page_no`.
fn org_repos_page(org: &str, page_no: u32) -> String {
    page(
        &format!("orgs/{org}/repos"),
        &[("type", "all"), ("sort", "full_name")],
        page_no,
    )
}

/// One pull request as GitHub's pull listing returns it.
fn pulls_item(number: u64, author: &str) -> Value {
    json!({"number": number, "state": "open", "user": {"login": author}, "title": "t"})
}

/// One pull request object for `number`.
fn pr_object(
    number: u64,
    state: &str,
    merged: bool,
    mergeable: Value,
    head: &str,
    updated: &str,
) -> Value {
    json!({
        "number": number,
        "state": state,
        "merged": merged,
        "mergeable": mergeable,
        "head": {"sha": head, "repo": {"full_name": "o/r"}},
        "html_url": format!("https://github.com/o/r/pull/{number}"),
        "updated_at": updated,
        "title": "Mine",
        "user": {"login": "me"},
    })
}

/// One repository object as GitHub's org repos listing returns it.
fn org_repo_item(full_name: &str, archived: bool, fork: bool) -> Value {
    json!({"full_name": full_name, "archived": archived, "fork": fork})
}

/// Script a pull request's first poll (silent baseline) for `number` at `sha`.
fn script_pr_baseline(fake: &FakeGh, number: u64, sha: &str, etag: &str) {
    fake.script(
        &format!("repos/o/r/pulls/{number}"),
        json_http(
            pr_object(
                number,
                "open",
                false,
                json!(true),
                sha,
                "2026-01-01T00:00:00Z",
            ),
            etag,
        ),
    );
    script_commit(fake, "o/r", sha, "me");
    script_events(fake, "o/r", number, json!([]));
    fake.script_list(&comments_page("o/r", number, None, 1), json!([]));
    fake.script_list(&review_comments_page("o/r", number, None, 1), json!([]));
    fake.script_list(&reviews_page("o/r", number), json!([]));
    let (checks, status) = ci_outputs_at("success", "t1", 7);
    fake.script(&format!("repos/o/r/commits/{sha}/check-runs"), checks);
    fake.script(&format!("repos/o/r/commits/{sha}/status"), status);
}

/// Script a quiet re-poll of an already baselined pull request whose object is
/// unchanged (304): comments, review comments, reviews and CI.
fn script_pr_quiet_again(fake: &FakeGh, number: u64, sha: &str, etag: &str) {
    fake.script(&format!("repos/o/r/pulls/{number}"), not_modified(etag));
    fake.script_list(&comments_page("o/r", number, None, 1), json!([]));
    fake.script_list(&review_comments_page("o/r", number, None, 1), json!([]));
    fake.script_list(&reviews_page("o/r", number), json!([]));
    let (checks, status) = ci_outputs_at("success", "t1", 7);
    fake.script(&format!("repos/o/r/commits/{sha}/check-runs"), checks);
    fake.script(&format!("repos/o/r/commits/{sha}/status"), status);
}

/// Script one repository's baseline listing for an org child.
fn script_repo_baseline(fake: &FakeGh, full_name: &str, body: Value) {
    let endpoint = page(&format!("repos/{full_name}/issues"), &[("state", "all")], 1);
    fake.script_list(&endpoint, body);
}

fn mine_prs_target(repo: &str) -> NurtureTarget {
    NurtureTarget::parse(&json!({"kind": "mine_prs", "repo": repo})).unwrap()
}

fn org_target(org: &str, extra: Value) -> NurtureTarget {
    let mut value = json!({"kind": "org", "org": org});
    if let (Some(target), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in extra {
            target.insert(key.clone(), item.clone());
        }
    }
    NurtureTarget::parse(&value).unwrap()
}

/// `mine_prs` polls only pull requests our login authored, baselines them
/// silently without emitting `item.opened`, and then emits others' reviews,
/// comments, inline review comments, mergeability and CI changes while ignoring
/// our own activity.
#[test]
fn mine_prs_polls_viewer_authored_prs_and_emits_others_activity() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");

        script_viewer(&fake);
        fake.script_list(
            &pulls_page("o/r", 1),
            json!([pulls_item(9, "me"), pulls_item(10, "bob")]),
        );
        script_pr_baseline(&fake, 9, "sha1", "\"p9a\"");
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "baseline of an own pull request is silent: {events:?}"
        );
        let endpoints: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert!(endpoints.contains(&pulls_page("o/r", 1)), "{endpoints:?}");
        assert!(
            endpoints.iter().any(|e| e.ends_with("pulls/9")),
            "{endpoints:?}"
        );
        assert!(
            !endpoints.iter().any(|e| e.contains("pulls/10")),
            "another author's pull request is not polled: {endpoints:?}"
        );
        let state = load_watch(&state_dir, "mine").unwrap().unwrap();
        let parent = &state.targets_state["mine_prs:o/r"];
        assert_eq!(parent.mine_open, Some([9u64].into_iter().collect()));
        let child_key = format!("{}|pr:o/r#9", target.id());
        let child = &state.targets_state[&child_key];
        assert_eq!(child.ci_conclusion.as_deref(), Some("success"));
        assert_eq!(child.head_author.as_deref(), Some("me"));

        // Second poll: others' comments, inline review comments, review,
        // mergeability and CI change; our own comment and review are ignored.
        script_viewer(&fake);
        fake.script_list(
            &pulls_page("o/r", 1),
            json!([pulls_item(9, "me"), pulls_item(10, "bob")]),
        );
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "open",
                    false,
                    json!(false),
                    "sha1",
                    "2026-01-02T00:00:00Z",
                ),
                "\"p9b\"",
            ),
        );
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(
            &comments_page("o/r", 9, None, 1),
            json!([
                comment_json(100, "bob", "please fix @me", "2026-01-02T00:00:01Z"),
                comment_json(101, "me", "my own note", "2026-01-02T00:00:02Z"),
            ]),
        );
        fake.script_list(
            &review_comments_page("o/r", 9, None, 1),
            json!([comment_json(
                200,
                "carol",
                "inline note",
                "2026-01-02T00:00:03Z"
            )]),
        );
        fake.script_list(
            &reviews_page("o/r", 9),
            json!([
                review_json(
                    300,
                    "bob",
                    "CHANGES_REQUESTED",
                    "needs work",
                    "2026-01-02T00:00:04Z"
                ),
                review_json(301, "me", "COMMENTED", "self note", "2026-01-02T00:00:05Z"),
            ]),
        );
        let (checks, status) = ci_outputs_at("failure", "t2", 8);
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine",
            None,
            NOW + 60,
        ))
        .unwrap();
        let kinds: Vec<EventKind> = events.iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            vec![
                EventKind::PrMergeable,
                EventKind::PrComment,
                EventKind::Mention,
                EventKind::PrReviewComment,
                EventKind::PrReview,
                EventKind::PrCi,
            ],
            "{events:?}"
        );
        assert!(
            !kinds.contains(&EventKind::ItemOpened),
            "own pull requests never emit item.opened"
        );
        assert!(
            events
                .iter()
                .all(|event| event.actor.as_deref() != Some("me")),
            "self-authored activity is ignored: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.kind == EventKind::PrCi && event.summary.contains("failure")),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.kind == EventKind::PrMergeable
                    && event.summary.contains("conflicted")),
            "{events:?}"
        );
    });
}

/// An authored-PR listing spanning pages resumes at its stored page after a
/// budget stop instead of restarting from page 1.
#[test]
fn mine_prs_listing_paginates_and_resumes_after_a_budget_stop() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 2;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");

        script_viewer(&fake);
        // Page 1 links to page 2, but the budget (viewer + page 1) is spent
        // before page 2 can be fetched.
        fake.script(
            &pulls_page("o/r", 1),
            http(
                200,
                &[("link", "<https://api.github.com/next>; rel=\"next\"")],
                &json!([pulls_item(9, "me")]).to_string(),
            ),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-pages",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "mine-pages").unwrap().unwrap();
        let parent = &state.targets_state["mine_prs:o/r"];
        assert_eq!(parent.mine_list_page, 2, "page 2 resumes next poll");
        assert_eq!(parent.mine_list_pending, Some([9u64].into_iter().collect()));
        assert_eq!(parent.mine_open, None, "listing not complete yet");
        assert!(
            state.notes.iter().any(|note| note.contains("mine_prs o/r")),
            "{:?}",
            state.notes
        );
        assert_eq!(
            fake.call_count(),
            2,
            "no child poll started: {:?}",
            fake.calls()
        );

        // Second poll: page 2 completes the listing; the first authored pull
        // request is then started with what budget remains.
        ctx.nurture.max_requests_per_poll = 3;
        fake.script_list(
            &pulls_page("o/r", 2),
            json!([pulls_item(10, "me"), pulls_item(11, "bob")]),
        );
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "open",
                    false,
                    json!(true),
                    "sha1",
                    "2026-01-01T00:00:00Z",
                ),
                "\"p9a\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "me");
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-pages",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty(), "{events:?}");
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert!(
            calls.iter().filter(|e| **e == pulls_page("o/r", 1)).count() == 1,
            "page 1 was not fetched twice: {calls:?}"
        );
        assert!(calls.contains(&pulls_page("o/r", 2)), "{calls:?}");
        assert!(calls.iter().any(|e| e.ends_with("pulls/9")), "{calls:?}");
        let state = load_watch(&state_dir, "mine-pages").unwrap().unwrap();
        let parent = &state.targets_state["mine_prs:o/r"];
        assert_eq!(
            parent.mine_open,
            Some([9u64, 10].into_iter().collect()),
            "authored open pull requests only, across both pages"
        );
        assert_eq!(parent.mine_list_page, 1);
        assert_eq!(parent.mine_list_pending, None);
        assert_eq!(
            state
                .targets_state
                .keys()
                .filter(|key| key.contains('|'))
                .count(),
            1,
            "only the first child was started: {:?}",
            state.targets_state.keys()
        );
    });
}

/// A budget that cannot finish every authored pull request rotates to the next
/// one on the following poll instead of starving it.
#[test]
fn mine_prs_budget_rotates_to_the_next_authored_pr() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 5;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");

        // Poll 1 spends the budget inside PR #9 and stops before PR #10.
        script_viewer(&fake);
        fake.script_list(
            &pulls_page("o/r", 1),
            json!([pulls_item(9, "me"), pulls_item(10, "me")]),
        );
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "open",
                    false,
                    json!(true),
                    "sha1",
                    "2026-01-01T00:00:00Z",
                ),
                "\"p9-1\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "me");
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-rotate",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.endpoint.ends_with("pulls/10")),
            "PR #10 was not reached in poll 1: {:?}",
            fake.calls()
        );
        let state = load_watch(&state_dir, "mine-rotate").unwrap().unwrap();
        assert_eq!(state.targets_state["mine_prs:o/r"].child_index, 0);

        // Poll 2 finishes PR #9 and reaches PR #10: the budget rotates forward
        // in the stored child order instead of always starting at PR #9.
        ctx.nurture.max_requests_per_poll = 8;
        fake.script_list(
            &pulls_page("o/r", 1),
            json!([pulls_item(9, "me"), pulls_item(10, "me")]),
        );
        script_pr_quiet_again(&fake, 9, "sha1", "\"p9-1\"");
        fake.script(
            "repos/o/r/pulls/10",
            json_http(
                pr_object(
                    10,
                    "open",
                    false,
                    json!(true),
                    "sha2",
                    "2026-01-01T00:00:00Z",
                ),
                "\"p10-1\"",
            ),
        );
        fake.calls.lock().unwrap().clear();
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-rotate",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty(), "{events:?}");
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert!(
            calls.iter().any(|e| e.ends_with("pulls/9")),
            "PR #9 completed first: {calls:?}"
        );
        assert!(
            calls.iter().any(|e| e.ends_with("pulls/10")),
            "the pass rotated on to PR #10: {calls:?}"
        );
        assert!(
            calls.iter().any(|e| e == "repos/o/r/commits/sha1/status"),
            "PR #9's CI status stage ran: {calls:?}"
        );
        let state = load_watch(&state_dir, "mine-rotate").unwrap().unwrap();
        assert_eq!(
            state.targets_state["mine_prs:o/r"].child_index, 1,
            "the next poll resumes at PR #10"
        );
    });
}

/// A pull request that drops out of the authored-open listing gets one final
/// poll so its merge is emitted, then is no longer polled.
#[test]
fn mine_prs_polls_a_dropped_pr_once_for_its_merge() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");

        script_viewer(&fake);
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        script_pr_baseline(&fake, 9, "sha1", "\"p9a\"");
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-merge",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());

        // PR #9 is merged by someone else and no longer listed as open.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "closed",
                    true,
                    json!(true),
                    "sha1",
                    "2026-01-02T00:00:00Z",
                ),
                "\"p9b\"",
            ),
        );
        script_events(
            &fake,
            "o/r",
            9,
            json!([state_event_json(
                50,
                "merged",
                "bob",
                "2026-01-02T00:00:00Z"
            )]),
        );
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
            "mine-merge",
            None,
            NOW + 60,
        ))
        .unwrap();
        let kinds: Vec<EventKind> = events.iter().map(|event| event.kind).collect();
        assert_eq!(kinds, vec![EventKind::PrState], "{events:?}");
        assert!(events[0].summary.contains("merged"), "{:?}", events[0]);
        let merge_event_id = events[0].id.clone();
        let state = load_watch(&state_dir, "mine-merge").unwrap().unwrap();
        let parent = &state.targets_state["mine_prs:o/r"];
        assert!(
            parent
                .mine_open
                .as_ref()
                .is_some_and(|open| open.is_empty()),
            "{:?}",
            parent.mine_open
        );
        assert!(parent.mine_dropping.is_empty());
        let child_key = format!("{}|pr:o/r#9", target.id());
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("merged")
        );

        // Third poll: nothing left to poll, only the quiet listing.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.calls.lock().unwrap().clear();
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-merge",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<EventKind>>(),
            vec![EventKind::PrState],
            "only the unacknowledged merge event is re-emitted, no new one: {events:?}"
        );
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert_eq!(
            calls,
            vec![pulls_page("o/r", 1)],
            "merged PR not polled again"
        );
        let state = load_watch(&state_dir, "mine-merge").unwrap().unwrap();
        assert!(
            !state.targets_state.contains_key(&child_key),
            "completed pass reaped the merged PR's child state: {:?}",
            state.targets_state.keys()
        );
        block_on(NurtureAckTool.execute(
            json!({"watch_id": "mine-merge", "event_ids": [merge_event_id]}),
            &ctx,
        ))
        .unwrap();

        // Fourth poll: the pull request is reopened and listed open again. Its
        // reaped state re-baselines silently, with no spurious pr.state from
        // the earlier merge.
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        script_pr_baseline(&fake, 9, "sha1", "\"p9c\"");
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-merge",
            None,
            NOW + 180,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "a reopened PR re-baselines silently: {events:?}"
        );
        let state = load_watch(&state_dir, "mine-merge").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("open")
        );

        // Fifth poll: a review from someone else on the reopened PR emits.
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script("repos/o/r/pulls/9", not_modified("\"p9c\""));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(
            &reviews_page("o/r", 9),
            json!([review_json(
                300,
                "bob",
                "APPROVED",
                "lgtm",
                "2026-01-03T00:00:00Z"
            )]),
        );
        let (checks, status) = ci_outputs_at("success", "t1", 7);
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-merge",
            None,
            NOW + 240,
        ))
        .unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<EventKind>>(),
            vec![EventKind::PrReview],
            "{events:?}"
        );
    });
}

/// Org repo selection applies include/exclude, archived/fork and `max_repos`
/// filters deterministically.
#[test]
fn org_repo_selection_filters_include_exclude_archived_forks_and_cap() {
    let repos: Vec<OrgRepo> = [
        ("acme/gamma", false, false),
        ("acme/alpha", false, false),
        ("acme/beta", true, false),
        ("acme/forked", false, true),
        ("acme/delta", false, false),
    ]
    .into_iter()
    .map(|(full_name, archived, fork)| OrgRepo {
        full_name: full_name.to_string(),
        archived,
        fork,
    })
    .collect();
    let names = |selected: Vec<&OrgRepo>| -> Vec<String> {
        selected
            .into_iter()
            .map(|repo| repo.full_name.clone())
            .collect()
    };
    let none: Vec<String> = Vec::new();
    assert_eq!(
        names(select_repos(&repos, &none, &none, false, false, 25)),
        vec!["acme/alpha", "acme/delta", "acme/gamma"],
        "archived and fork repositories are skipped without their flags"
    );
    assert_eq!(
        names(select_repos(&repos, &none, &none, true, false, 25)),
        vec!["acme/alpha", "acme/beta", "acme/delta", "acme/gamma"]
    );
    assert_eq!(
        names(select_repos(&repos, &none, &none, false, true, 25)),
        vec!["acme/alpha", "acme/delta", "acme/forked", "acme/gamma"]
    );
    let exclude = vec!["gamma".to_string(), "acme/delta".to_string()];
    assert_eq!(
        names(select_repos(&repos, &none, &exclude, false, false, 25)),
        vec!["acme/alpha"],
        "exclude_repos matches a bare name or owner/name"
    );
    let include = vec!["beta".to_string(), "acme/forked".to_string()];
    assert_eq!(
        names(select_repos(&repos, &include, &none, false, false, 25)),
        vec!["acme/beta", "acme/forked"],
        "an explicitly included repository overrides the archived/fork default"
    );
    let overlap = vec!["alpha".to_string()];
    assert!(
        names(select_repos(&repos, &overlap, &overlap, true, true, 25)).is_empty(),
        "exclude_repos wins over include_repos for the same repository"
    );
    assert_eq!(
        names(select_repos(&repos, &none, &none, false, false, 2)),
        vec!["acme/alpha", "acme/delta"],
        "max_repos caps the selected repositories deterministically"
    );
}

/// An org target discovers its repositories through the cached repo list,
/// polls only the selected ones as repository listings, and emits a new item
/// they open; a fresh cache is reused without another org listing request.
#[test]
fn org_target_expands_selected_repos_from_the_cache() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target(
            "acme",
            json!({"include_archived": true, "exclude_repos": ["gamma"], "max_repos": 2}),
        );

        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([
                org_repo_item("acme/gamma", false, false),
                org_repo_item("acme/alpha", false, false),
                org_repo_item("acme/beta", true, false),
                org_repo_item("acme/forked", false, true),
                org_repo_item("acme/delta", false, false),
            ]),
        );
        script_repo_baseline(
            &fake,
            "acme/alpha",
            json!([{
                "number": 1,
                "state": "open",
                "user": {"login": "alice"},
                "labels": [],
                "title": "existing",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
            }]),
        );
        script_repo_baseline(&fake, "acme/beta", json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-watch",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty(), "baseline silent: {events:?}");
        let endpoints: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert!(
            endpoints
                .iter()
                .any(|e| e.contains("repos/acme/alpha/issues")),
            "allowlisted alpha polled: {endpoints:?}"
        );
        assert!(
            endpoints
                .iter()
                .any(|e| e.contains("repos/acme/beta/issues")),
            "archived beta polled with include_archived: {endpoints:?}"
        );
        for skipped in ["gamma", "forked", "delta"] {
            assert!(
                !endpoints
                    .iter()
                    .any(|e| e.contains(&format!("acme/{skipped}/"))),
                "{skipped} was filtered out: {endpoints:?}"
            );
        }
        let cache = load_org_cache(&state_dir, "acme").expect("org cache written");
        assert_eq!(cache.fetched_at, Some(NOW));
        assert_eq!(cache.repos.len(), 5);
        assert!(cache.pending.is_empty());
        assert_eq!(cache.next_page, 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = state_dir.join("orgs");
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "org cache dir is owner-only");
            let file = org_cache_path(&state_dir, "acme").unwrap();
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "org cache file is owner-only");
        }
        let state = load_watch(&state_dir, "org-watch").unwrap().unwrap();
        let alpha_key = format!("{}|repo:acme/alpha", target.id());
        assert_eq!(
            state.targets_state[&alpha_key].known_items,
            Some([1u64].into_iter().collect())
        );

        // Second poll: the cache is fresh, so no org listing request is made
        // and a new item on alpha emits item.opened.
        fake.calls.lock().unwrap().clear();
        let since_endpoint = page(
            "repos/acme/alpha/issues",
            &[("state", "all"), ("since", "2025-12-31T23:59:59Z")],
            1,
        );
        fake.script_list(
            &since_endpoint,
            json!([{
                "number": 2,
                "state": "open",
                "user": {"login": "alice"},
                "labels": [],
                "title": "new one",
                "html_url": "https://github.com/acme/alpha/issues/2",
                "created_at": "2026-01-02T00:00:00Z",
                "updated_at": "2026-01-02T00:00:00Z",
            }]),
        );
        script_repo_baseline(&fake, "acme/beta", json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-watch",
            None,
            NOW + 60,
        ))
        .unwrap();
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert!(
            !calls.iter().any(|e| e.starts_with("orgs/")),
            "a fresh cache is reused: {calls:?}"
        );
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].id, "item.opened:acme/alpha#2:opened:issue");
        assert_eq!(events[0].repo, "acme/alpha");
    });
}

/// An org repo list cache goes stale after
/// `nurture.org_repo_cache_refresh_secs`: a stale refresh re-lists the org, a
/// transient refresh failure serves the stale list with a status note, and the
/// shared transient backoff pauses the rest of the poll.
#[test]
fn org_repo_cache_refreshes_when_stale_and_falls_back_to_the_stale_list() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.org_repo_cache_refresh_secs = 60;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target("acme", json!({}));

        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([org_repo_item("acme/alpha", false, false)]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-stale",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();

        // Within the refresh interval the org is not listed again.
        fake.calls.lock().unwrap().clear();
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-stale",
            None,
            NOW + 59,
        ))
        .unwrap();
        assert!(
            !fake.calls().iter().any(|c| c.endpoint.starts_with("orgs/")),
            "fresh cache reused: {:?}",
            fake.calls()
        );

        // Past the refresh interval the org is listed again and a newly
        // discovered repository is polled.
        fake.calls.lock().unwrap().clear();
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([
                org_repo_item("acme/alpha", false, false),
                org_repo_item("acme/delta", false, false),
            ]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        script_repo_baseline(&fake, "acme/delta", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-stale",
            None,
            NOW + 60,
        ))
        .unwrap();
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert_eq!(
            calls.iter().filter(|e| e.starts_with("orgs/")).count(),
            1,
            "stale cache refreshed once: {calls:?}"
        );
        assert!(
            calls.iter().any(|e| e.contains("repos/acme/delta/issues")),
            "the newly listed repo is polled: {calls:?}"
        );
        let cache = load_org_cache(&state_dir, "acme").unwrap();
        assert_eq!(cache.fetched_at, Some(NOW + 60));
        assert_eq!(cache.repos.len(), 2);

        // Stale again, and the refresh fails transiently: the stale list is
        // served with a status note and the poll stays quiet.
        fake.calls.lock().unwrap().clear();
        fake.script(
            &org_repos_page("acme", 1),
            http(500, &[], "{\"message\":\"boom\"}"),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-stale",
            None,
            NOW + 130,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "org-stale").unwrap().unwrap();
        assert!(
            state
                .notes
                .iter()
                .any(|note| note.contains("using the cached list")),
            "{:?}",
            state.notes
        );
        assert!(
            state.last_error.is_some(),
            "the transient failure pauses the rest of the poll: {:?}",
            state.last_error
        );
        assert!(
            !fake.calls().iter().any(|c| c.endpoint.contains("/issues")),
            "children wait while the transient backoff pauses: {:?}",
            fake.calls()
        );
        assert_eq!(
            load_org_cache(&state_dir, "acme").unwrap().repos.len(),
            2,
            "stale list kept intact"
        );
    });
}

/// A repo-list refresh cut short by the request budget persists its page and
/// accumulated repositories and resumes there on the next poll.
#[test]
fn org_repo_refresh_resumes_at_its_stored_page_after_a_budget_stop() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 2;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target("acme", json!({}));

        script_viewer(&fake);
        fake.script(
            &org_repos_page("acme", 1),
            http(
                200,
                &[("link", "<https://api.github.com/next>; rel=\"next\"")],
                &json!([org_repo_item("acme/alpha", false, false)]).to_string(),
            ),
        );
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-resume",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        let partial = load_org_cache(&state_dir, "acme").expect("partial cache saved");
        assert_eq!(partial.next_page, 2);
        assert_eq!(partial.pending.len(), 1);
        assert_eq!(partial.fetched_at, None);
        assert!(partial.repos.is_empty());
        assert_eq!(
            fake.call_count(),
            2,
            "only viewer and page 1: {:?}",
            fake.calls()
        );

        // Next poll resumes at page 2, completes the refresh and polls both
        // selected repositories.
        ctx.nurture.max_requests_per_poll = 5;
        fake.script_list(
            &org_repos_page("acme", 2),
            json!([org_repo_item("acme/delta", false, false)]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        script_repo_baseline(&fake, "acme/delta", json!([]));
        fake.calls.lock().unwrap().clear();
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-resume",
            None,
            NOW + 60,
        ))
        .unwrap();
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert_eq!(
            calls.first(),
            Some(&org_repos_page("acme", 2)),
            "resumed at page 2: {calls:?}"
        );
        assert!(
            !calls.contains(&org_repos_page("acme", 1)),
            "page 1 was not fetched again: {calls:?}"
        );
        assert!(
            calls.iter().any(|e| e.contains("repos/acme/alpha/issues")),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|e| e.contains("repos/acme/delta/issues")),
            "{calls:?}"
        );
        let done = load_org_cache(&state_dir, "acme").unwrap();
        assert_eq!(done.fetched_at, Some(NOW + 60));
        assert_eq!(done.next_page, 1);
        assert_eq!(done.pending.len(), 0);
        assert_eq!(done.repos.len(), 2, "{:?}", done.repos);
    });
}

/// Expanded children share the request budget round-robin: a child skipped for
/// budget gets first turn on the next poll, and a rate-limit response pauses
/// the whole watch until the pause is over.
#[test]
fn expanded_children_rotate_under_the_budget_and_honour_a_rate_limit_pause() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 3;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target("acme", json!({}));

        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([
                org_repo_item("acme/alpha", false, false),
                org_repo_item("acme/beta", false, false),
            ]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-rotate",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "org-rotate").unwrap().unwrap();
        assert_eq!(state.targets_state[&target.id()].child_index, 1);
        assert!(
            state
                .notes
                .iter()
                .any(|note| note.contains("request budget exhausted at org acme")),
            "{:?}",
            state.notes
        );
        assert!(
            !fake
                .calls()
                .iter()
                .any(|c| c.endpoint.contains("acme/beta/issues")),
            "beta was cut off by the budget: {:?}",
            fake.calls()
        );

        // Next poll: the fresh cache needs no org listing, and the stored child
        // index starts at beta before wrapping to alpha.
        ctx.nurture.max_requests_per_poll = 2;
        fake.script_list(
            &page("repos/acme/beta/issues", &[("state", "all")], 1),
            json!([]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        fake.calls.lock().unwrap().clear();
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-rotate",
            None,
            NOW + 60,
        ))
        .unwrap();
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls[0].contains("repos/acme/beta/issues"),
            "beta gets first turn: {calls:?}"
        );
        assert!(calls[1].contains("repos/acme/alpha/issues"), "{calls:?}");

        // Rate limit on a child: the poll pauses until Retry-After plus jitter
        // and makes no request while paused.
        ctx.nurture.max_requests_per_poll = 10;
        fake.script(
            &page("repos/acme/beta/issues", &[("state", "all")], 1),
            http(429, &[("retry-after", "30")], "{\"message\":\"slow down\"}"),
        );
        fake.calls.lock().unwrap().clear();
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-rotate",
            None,
            NOW + 120,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "org-rotate").unwrap().unwrap();
        let paused_until = state.rate_limit.paused_until.expect("paused");
        assert!(
            paused_until >= NOW + 120 + 30,
            "paused for at least Retry-After: {paused_until}"
        );
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|err| err.contains("429")),
            "{:?}",
            state.last_error
        );
        assert_eq!(
            fake.call_count(),
            1,
            "the pause stopped the pass at the rate-limited child: {:?}",
            fake.calls()
        );

        fake.calls.lock().unwrap().clear();
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-rotate",
            None,
            NOW + 121,
        ))
        .unwrap();
        assert_eq!(
            fake.call_count(),
            0,
            "a paused poll makes no request: {:?}",
            fake.calls()
        );

        // Once the pause is over the poll resumes at the child that was cut off.
        fake.script_list(
            &page("repos/acme/beta/issues", &[("state", "all")], 1),
            json!([]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-rotate",
            None,
            paused_until + 1,
        ))
        .unwrap();
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert!(
            calls
                .first()
                .is_some_and(|e| e.contains("repos/acme/beta/issues")),
            "resumed at the rate-limited child: {calls:?}"
        );
    });
}

/// One vanished child repository is skipped with a note instead of ending the
/// watch, and the other children still poll.
#[test]
fn org_child_404_is_skipped_not_fatal() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target("acme", json!({}));

        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([
                org_repo_item("acme/alpha", false, false),
                org_repo_item("acme/beta", false, false),
            ]),
        );
        fake.script(
            &page("repos/acme/alpha/issues", &[("state", "all")], 1),
            http(404, &[], "{\"message\":\"Not Found\"}"),
        );
        script_repo_baseline(&fake, "acme/beta", json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-404",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "org-404").unwrap().unwrap();
        assert!(
            state.last_error.is_none(),
            "a vanished repo does not end the watch: {:?}",
            state.last_error
        );
        assert!(
            state
                .notes
                .iter()
                .any(|note| note.contains("repo acme/alpha skipped")),
            "{:?}",
            state.notes
        );
        assert!(
            fake.calls()
                .iter()
                .any(|c| c.endpoint.contains("repos/acme/beta/issues")),
            "the other child still polled: {:?}",
            fake.calls()
        );
    });
}

/// A repo target listing both issues and pull requests applies its kind,
/// author, label and state filters locally, remembers every seen number before
/// filtering, and emits `item.opened` only for genuinely new matching items.
#[test]
fn repo_target_filters_both_kinds_and_emits_only_new_items() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = NurtureTarget::parse(&json!({
            "kind": "repo",
            "repo": "o/r",
            "include_issues": true,
            "include_prs": true,
            "authors": ["alice"],
            "labels": ["bug"],
            "state": "open",
        }))
        .unwrap();

        script_viewer(&fake);
        let baseline_query = [("state", "all")];
        fake.script(
            &page("repos/o/r/issues", &baseline_query, 1),
            http(
                200,
                &[("link", "<https://api.github.com/next>; rel=\"next\"")],
                &json!([
                    {"number": 1, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "existing issue", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"},
                    {"number": 2, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "existing PR", "pull_request": {}, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"},
                ])
                .to_string(),
            ),
        );
        fake.script_list(
            &page("repos/o/r/issues", &baseline_query, 2),
            json!([
                {"number": 3, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "feature"}], "title": "wrong label", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"},
                {"number": 4, "state": "open", "user": {"login": "bob"}, "labels": [{"name": "bug"}], "title": "wrong author", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"},
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "both-kinds",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "baseline across pages is silent: {events:?}"
        );
        let state = load_watch(&state_dir, "both-kinds").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&target.id()].known_items,
            Some([1u64, 2, 3, 4].into_iter().collect()),
            "every seen number is recorded before filters apply"
        );

        // New page: previously seen items still match but are not new; new
        // matching issue and PR emit; filtered items do not.
        let since_query = [("state", "all"), ("since", "2025-12-31T23:59:59Z")];
        fake.script_list(
            &page("repos/o/r/issues", &since_query, 1),
            json!([
                {"number": 1, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "existing issue", "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 2, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "existing PR", "pull_request": {}, "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 5, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "new issue", "html_url": "https://github.com/o/r/issues/5", "created_at": "2026-01-02T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 6, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "new PR", "pull_request": {}, "html_url": "https://github.com/o/r/pull/6", "created_at": "2026-01-02T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 7, "state": "open", "user": {"login": "bob"}, "labels": [{"name": "bug"}], "title": "wrong author", "created_at": "2026-01-02T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 8, "state": "open", "user": {"login": "alice"}, "labels": [{"name": "feature"}], "title": "wrong label", "created_at": "2026-01-02T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z"},
                {"number": 9, "state": "closed", "user": {"login": "alice"}, "labels": [{"name": "bug"}], "title": "closed", "created_at": "2026-01-02T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z"},
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "both-kinds",
            None,
            NOW + 60,
        ))
        .unwrap();
        let ids: Vec<&str> = events.iter().map(|event| event.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "item.opened:o/r#5:opened:issue",
                "item.opened:o/r#6:opened:PR",
            ],
            "{events:?}"
        );
        let state = load_watch(&state_dir, "both-kinds").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&target.id()].known_items,
            Some((1..=9).collect()),
            "filtered-out new numbers are still recorded as seen"
        );
    });
}

/// A dropped `mine_prs` pull request whose first `pr` poll never ran (the
/// budget stopped before any child state was saved) is still known open from
/// the listing, so its final poll emits the merge from the pull request object
/// instead of reading it as a silent first observation.
#[test]
fn mine_prs_dropped_pr_never_baselined_emits_its_merge_from_the_object() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 3;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");

        // Poll 1: viewer, listing and the PR object spend the budget; the
        // commit lookup stops the poll before the child state is saved.
        script_viewer(&fake);
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "open",
                    false,
                    json!(true),
                    "sha1",
                    "2026-01-01T00:00:00Z",
                ),
                "\"p9-1\"",
            ),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-never",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "mine-never").unwrap().unwrap();
        assert!(
            state.targets_state.keys().all(|key| !key.contains('|')),
            "the pull request was never polled: {:?}",
            state.targets_state.keys()
        );
        assert_eq!(
            state.targets_state["mine_prs:o/r"].mine_open,
            Some([9u64].into_iter().collect())
        );

        // Poll 2: the pull request merged and dropped out of the open listing.
        // The timeline baseline skips its pre-baseline merge event, so the
        // close/merge has to come from the object state.
        ctx.nurture.max_requests_per_poll = 12;
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "closed",
                    true,
                    json!(true),
                    "sha1",
                    "2026-01-02T00:00:00Z",
                ),
                "\"p9-2\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "me");
        script_events(
            &fake,
            "o/r",
            9,
            json!([state_event_json(
                50,
                "merged",
                "bob",
                "2026-01-02T00:00:00Z"
            )]),
        );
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
            "mine-never",
            None,
            NOW + 60,
        ))
        .unwrap();
        let kinds: Vec<EventKind> = events.iter().map(|event| event.kind).collect();
        assert_eq!(kinds, vec![EventKind::PrState], "{events:?}");
        assert!(events[0].summary.contains("merged"), "{:?}", events[0]);
        assert_eq!(
            events[0].id, "pr.state:o/r#9:event:50:merged",
            "the skipped timeline event supplies the stable id"
        );
        assert_eq!(
            events[0].actor.as_deref(),
            Some("bob"),
            "the skipped timeline event supplies the actor"
        );
        assert_eq!(
            events[0].timestamp.as_deref(),
            Some("2026-01-02T00:00:00Z"),
            "the skipped timeline event supplies the timestamp"
        );
        let child_key = format!("{}|pr:o/r#9", target.id());
        let state = load_watch(&state_dir, "mine-never").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("merged")
        );

        // Poll 3: the dropped PR has been polled once; the next completed pass
        // reaps its child state.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-never",
            None,
            NOW + 120,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "mine-never").unwrap().unwrap();
        assert!(
            !state.targets_state.contains_key(&child_key),
            "child state reaped after its final poll: {:?}",
            state.targets_state.keys()
        );
    });
}

/// A 404 from a secondary pull request endpoint (here the head commit lookup
/// and a review-comments fetch) is never a vanished child: the author stays
/// unknown, the child state is kept, and the poll stays quiet-transient.
#[test]
fn secondary_404_on_a_pr_child_does_not_prune_it() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");
        let child_key = format!("{}|pr:o/r#9", target.id());

        script_viewer(&fake);
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "open",
                    false,
                    json!(true),
                    "sha1",
                    "2026-01-01T00:00:00Z",
                ),
                "\"p9-1\"",
            ),
        );
        fake.script(
            "repos/o/r/commits/sha1",
            http(404, &[], "{\"message\":\"Not Found\"}"),
        );
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script(
            &review_comments_page("o/r", 9, None, 1),
            http(404, &[], "{\"message\":\"Not Found\"}"),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-secondary",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "mine-secondary").unwrap().unwrap();
        let child = state
            .targets_state
            .get(&child_key)
            .expect("a secondary 404 keeps the child state");
        assert_eq!(child.head_author, None, "fork head author stays unknown");
        assert_eq!(child.head_author_sha.as_deref(), Some("sha1"));
        assert_eq!(child.pr_state.as_deref(), Some("open"));
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|err| err.contains("404")),
            "a secondary 404 is transient: {:?}",
            state.last_error
        );
        assert!(
            state
                .rate_limit
                .paused_until
                .is_some_and(|until| until >= NOW + 5),
            "a secondary 404 records the transient backoff: {:?}",
            state.rate_limit
        );
        assert!(
            state.rate_limit.consecutive_failures >= 1,
            "{:?}",
            state.rate_limit
        );
        assert!(
            state.notes.is_empty(),
            "a secondary 404 is not a skipped child: {:?}",
            state.notes
        );

        // After the backoff the secondary endpoints answer and the child
        // finishes its poll.
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script("repos/o/r/pulls/9", not_modified("\"p9-1\""));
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
            "mine-secondary",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty(), "{events:?}");
        let state = load_watch(&state_dir, "mine-secondary").unwrap().unwrap();
        assert!(state.last_error.is_none(), "{:?}", state.last_error);
        assert!(state.targets_state.contains_key(&child_key));
    });
}

/// A 404 on a watch's own primary target is still fatal, not a skipped child.
#[test]
fn top_level_target_404_stays_fatal() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            http(404, &[], "{\"message\":\"Not Found\"}"),
        );
        let err = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "gone",
            Some(vec![issue_target("o/r", 7)]),
            NOW,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("404"), "{err}");
        let state = load_watch(&state_dir, "gone").unwrap().unwrap();
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|err| err.contains("404")),
            "{:?}",
            state.last_error
        );
        assert!(state.notes.is_empty(), "{:?}", state.notes);
    });
}

/// A `mine_prs` child whose primary object answers 404 is skipped with a note
/// and pruned, without stopping the other authored pull requests.
#[test]
fn mine_prs_child_404_is_skipped_then_reaped() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");

        script_viewer(&fake);
        fake.script_list(
            &pulls_page("o/r", 1),
            json!([pulls_item(9, "me"), pulls_item(10, "me")]),
        );
        fake.script(
            "repos/o/r/pulls/9",
            http(404, &[], "{\"message\":\"Not Found\"}"),
        );
        script_pr_baseline(&fake, 10, "sha2", "\"p10-1\"");
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-404",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "mine-404").unwrap().unwrap();
        assert!(state.last_error.is_none(), "{:?}", state.last_error);
        assert!(
            state
                .notes
                .iter()
                .any(|note| note.contains("pr o/r#9 skipped")),
            "{:?}",
            state.notes
        );
        assert!(
            !state
                .targets_state
                .contains_key(&format!("{}|pr:o/r#9", target.id()))
        );
        let kept = format!("{}|pr:o/r#10", target.id());
        assert!(state.targets_state.contains_key(&kept));

        // PR #9 is gone from the listing too; PR #10 stays tracked.
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(10, "me")]));
        script_pr_quiet_again(&fake, 10, "sha2", "\"p10-1\"");
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-404",
            None,
            NOW + 60,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "mine-404").unwrap().unwrap();
        assert!(state.targets_state.contains_key(&kept));

        // PR #10 is merged and drops out of the listing: its final poll runs,
        // then the next empty pass reaps the last child state.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script(
            "repos/o/r/pulls/10",
            json_http(
                pr_object(
                    10,
                    "closed",
                    true,
                    json!(true),
                    "sha2",
                    "2026-01-03T00:00:00Z",
                ),
                "\"p10-2\"",
            ),
        );
        script_events(
            &fake,
            "o/r",
            10,
            json!([state_event_json(
                60,
                "merged",
                "bob",
                "2026-01-03T00:00:00Z"
            )]),
        );
        fake.script_list(&comments_page("o/r", 10, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 10, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 10), json!([]));
        let (checks, status) = ci_outputs_at("success", "t1", 7);
        fake.script("repos/o/r/commits/sha2/check-runs", checks);
        fake.script("repos/o/r/commits/sha2/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-404",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<EventKind>>(),
            vec![EventKind::PrState],
            "{events:?}"
        );
        let state = load_watch(&state_dir, "mine-404").unwrap().unwrap();
        assert!(state.targets_state.contains_key(&kept));

        fake.script_list(&pulls_page("o/r", 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-404",
            None,
            NOW + 180,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "mine-404").unwrap().unwrap();
        assert!(
            state.targets_state.keys().all(|key| !key.contains('|')),
            "child states reaped: {:?}",
            state.targets_state.keys()
        );
    });
}

/// Child state for an org repository no longer selected is reaped after a
/// completed pass, kept while a pass stops before polling, and dropped when the
/// parent target leaves the spec.
#[test]
fn org_child_state_is_reaped_on_shrink_kept_when_stopped_and_dropped_on_spec_change() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.org_repo_cache_refresh_secs = 60;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target("acme", json!({}));
        let alpha_key = format!("{}|repo:acme/alpha", target.id());
        let beta_key = format!("{}|repo:acme/beta", target.id());

        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([
                org_repo_item("acme/alpha", false, false),
                org_repo_item("acme/beta", false, false),
            ]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        script_repo_baseline(&fake, "acme/beta", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-reap",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "org-reap").unwrap().unwrap();
        assert!(state.targets_state.contains_key(&alpha_key));
        assert!(state.targets_state.contains_key(&beta_key));

        // Poll 2 (stale cache, budget 1): the refresh lists only alpha and
        // spends the whole budget; the stopped pass keeps beta's state.
        ctx.nurture.max_requests_per_poll = 1;
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([org_repo_item("acme/alpha", false, false)]),
        );
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-reap",
            None,
            NOW + 60,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "org-reap").unwrap().unwrap();
        assert!(
            state.targets_state.contains_key(&alpha_key)
                && state.targets_state.contains_key(&beta_key),
            "a stopped pass keeps in-flight child state: {:?}",
            state.targets_state.keys()
        );

        // Poll 3 (cache still fresh): the completed pass visits only alpha and
        // reaps beta.
        ctx.nurture.max_requests_per_poll = 120;
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-reap",
            None,
            NOW + 119,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "org-reap").unwrap().unwrap();
        assert!(state.targets_state.contains_key(&alpha_key));
        assert!(
            !state.targets_state.contains_key(&beta_key),
            "completed pass reaped the removed repo: {:?}",
            state.targets_state.keys()
        );

        // Poll 4: replacing the spec drops the org target and its child state.
        fake.script(
            "repos/o/r/issues/1",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 1, json!([]));
        fake.script_list(&comments_page("o/r", 1, None, 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-reap",
            Some(vec![issue_target("o/r", 1)]),
            NOW + 180,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "org-reap").unwrap().unwrap();
        assert!(
            state.targets_state.keys().all(|key| !key.contains('|')),
            "child state follows its parent out of the spec: {:?}",
            state.targets_state.keys()
        );
        assert!(state.targets_state.contains_key("issue:o/r#1"));
    });
}

/// A cached org repo entry with an invalid `full_name` or a corrupt cache file
/// is discarded and rewritten, and a bad org name never maps onto a cache path.
#[test]
fn org_cache_discards_invalid_entries_and_refuses_bad_org_names() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        assert!(org_cache_path(&state_dir, "../evil").is_err());
        assert!(org_cache_path(&state_dir, "two/slugs").is_err());
        assert!(org_cache_path(&state_dir, "").is_err());
        assert!(load_org_cache(&state_dir, "../evil").is_none());

        let dir = state_dir.join("orgs");
        std::fs::create_dir_all(&dir).unwrap();
        let path = org_cache_path(&state_dir, "acme").unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "version": 1,
                "org": "acme",
                "fetched_at": NOW,
                "repos": [
                    {"full_name": "../escape", "archived": false, "fork": false},
                    {"full_name": "acme/alpha", "archived": false, "fork": false},
                ],
                "next_page": 1,
                "pending": [],
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            load_org_cache(&state_dir, "acme").is_none(),
            "an invalid cached full_name discards the cache"
        );
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_org_cache(&state_dir, "acme").is_none());

        // With no usable cache the poll refreshes and writes a valid one.
        let target = org_target("acme", json!({}));
        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([org_repo_item("acme/alpha", false, false)]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-bad-cache",
            Some(vec![target]),
            NOW,
        ))
        .unwrap();
        let cache = load_org_cache(&state_dir, "acme").expect("valid cache rewritten");
        assert_eq!(cache.fetched_at, Some(NOW));
        assert_eq!(cache.repos.len(), 1);
        assert_eq!(cache.repos[0].full_name, "acme/alpha");
    });
}

/// Status notes name `include_repos` entries that match no repository and an
/// empty selection, instead of watching fewer repositories silently.
#[test]
fn org_include_repos_unmatched_entries_and_empty_selection_are_noted() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target(
            "acme",
            json!({"include_repos": ["ghost", "alpha"], "exclude_repos": ["alpha"]}),
        );
        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([
                org_repo_item("acme/alpha", false, false),
                org_repo_item("acme/beta", false, false),
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-notes",
            Some(vec![target]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "org-notes").unwrap().unwrap();
        assert!(state.last_error.is_none(), "{:?}", state.last_error);
        assert!(
            state
                .notes
                .iter()
                .any(|note| note.contains("include_repos matched no repository: ghost")),
            "{:?}",
            state.notes
        );
        assert!(
            state
                .notes
                .iter()
                .any(|note| note.contains("no repositories selected to poll")),
            "{:?}",
            state.notes
        );
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.endpoint.contains("/issues")),
            "an empty selection polls no repository: {:?}",
            fake.calls()
        );
    });
}

/// The stale org repo list also covers a rate-limited refresh (429 + Retry-After
/// pauses the poll), not only a 5xx transient.
#[test]
fn org_stale_cache_list_is_served_on_a_rate_limited_refresh() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.org_repo_cache_refresh_secs = 60;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target("acme", json!({}));

        script_viewer(&fake);
        fake.script_list(
            &org_repos_page("acme", 1),
            json!([org_repo_item("acme/alpha", false, false)]),
        );
        script_repo_baseline(&fake, "acme/alpha", json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-429",
            Some(vec![target]),
            NOW,
        ))
        .unwrap();

        fake.calls.lock().unwrap().clear();
        fake.script(
            &org_repos_page("acme", 1),
            http(429, &[("retry-after", "20")], "{\"message\":\"slow down\"}"),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-429",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "org-429").unwrap().unwrap();
        assert!(
            state
                .notes
                .iter()
                .any(|note| note.contains("using the cached list") && note.contains("429")),
            "{:?}",
            state.notes
        );
        let paused_until = state.rate_limit.paused_until.expect("paused");
        assert!(
            paused_until >= NOW + 60 + 20,
            "paused for at least Retry-After: {paused_until}"
        );
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|err| err.contains("paused")),
            "the pause stops the rest of the poll: {:?}",
            state.last_error
        );
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.endpoint.contains("/issues")),
            "children wait while the pause holds: {:?}",
            fake.calls()
        );
        assert_eq!(
            load_org_cache(&state_dir, "acme").unwrap().repos.len(),
            1,
            "the complete cached list stays intact"
        );
    });
}

/// A partially refreshed org repo list survives a transient failure mid-refresh
/// and resumes at its stored page once the backoff ends, without re-listing
/// page 1.
#[test]
fn org_partial_refresh_resumes_after_a_transient_failure() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 2;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = org_target("globex", json!({}));

        // Poll 1: the budget stops after page 1 and persists the partial list.
        script_viewer(&fake);
        fake.script(
            &org_repos_page("globex", 1),
            http(
                200,
                &[("link", "<https://api.github.com/next>; rel=\"next\"")],
                &json!([org_repo_item("globex/alpha", false, false)]).to_string(),
            ),
        );
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-partial",
            Some(vec![target]),
            NOW,
        ))
        .unwrap();
        let partial = load_org_cache(&state_dir, "globex").expect("partial cache saved");
        assert_eq!(partial.next_page, 2);
        assert_eq!(partial.pending.len(), 1);

        // Poll 2: page 2 fails transiently; with no complete list yet the
        // failure is quiet and the partial cache on disk is untouched.
        ctx.nurture.max_requests_per_poll = 10;
        fake.script(
            &org_repos_page("globex", 2),
            http(500, &[], "{\"message\":\"boom\"}"),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-partial",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "org-partial").unwrap().unwrap();
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|err| err.contains("500")),
            "{:?}",
            state.last_error
        );
        assert!(state.notes.is_empty(), "{:?}", state.notes);
        let partial = load_org_cache(&state_dir, "globex").unwrap();
        assert_eq!(partial.next_page, 2);
        assert_eq!(partial.pending.len(), 1);
        assert_eq!(partial.fetched_at, None);

        // Poll 3 after the backoff resumes at page 2 and completes the refresh.
        fake.script_list(
            &org_repos_page("globex", 2),
            json!([org_repo_item("globex/delta", false, false)]),
        );
        script_repo_baseline(&fake, "globex/alpha", json!([]));
        script_repo_baseline(&fake, "globex/delta", json!([]));
        fake.calls.lock().unwrap().clear();
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "org-partial",
            None,
            NOW + 120,
        ))
        .unwrap();
        let calls: Vec<String> = fake.calls().into_iter().map(|call| call.endpoint).collect();
        assert_eq!(
            calls.first(),
            Some(&org_repos_page("globex", 2)),
            "resumed at page 2: {calls:?}"
        );
        assert!(
            !calls.contains(&org_repos_page("globex", 1)),
            "page 1 was not re-fetched: {calls:?}"
        );
        let done = load_org_cache(&state_dir, "globex").unwrap();
        assert_eq!(done.fetched_at, Some(NOW + 120));
        assert_eq!(done.next_page, 1);
        assert_eq!(done.repos.len(), 2);
    });
}

/// A seeded dropped pull request merged by our own login emits nothing: the
/// recovered timeline event's actor is self-authored, so the state advances
/// silently and no wake is produced.
#[test]
fn mine_prs_seeded_dropped_pr_merged_by_viewer_emits_nothing() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 3;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");

        // Poll 1: budget stops before the first poll of PR #9 saves anything.
        script_viewer(&fake);
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "open",
                    false,
                    json!(true),
                    "sha1",
                    "2026-01-01T00:00:00Z",
                ),
                "\"p9-1\"",
            ),
        );
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-self",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();

        // Poll 2: our own merge. The baseline sees the timeline event with our
        // login as actor, so the object-derived transition is suppressed.
        ctx.nurture.max_requests_per_poll = 12;
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "closed",
                    true,
                    json!(true),
                    "sha1",
                    "2026-01-02T00:00:00Z",
                ),
                "\"p9-2\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "me");
        script_events(
            &fake,
            "o/r",
            9,
            json!([state_event_json(50, "merged", "me", "2026-01-02T00:00:00Z")]),
        );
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
            "mine-self",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "our own merge does not wake the watch: {events:?}"
        );
        let child_key = format!("{}|pr:o/r#9", target.id());
        let state = load_watch(&state_dir, "mine-self").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("merged")
        );

        // Poll 3: reconciled, so the next completed pass reaps the child.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-self",
            None,
            NOW + 120,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "mine-self").unwrap().unwrap();
        assert!(!state.targets_state.contains_key(&child_key));
    });
}

/// A seeded dropped pull request whose timeline baseline walks an empty page
/// stays in the expansion with no event invented; a later poll whose timeline
/// read reports the close emits it with the timeline's actor and id, and only
/// then reaps the child.
#[test]
fn mine_prs_seeded_dropped_pr_waits_for_a_timeline_read_to_attribute_the_close() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 3;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");
        let child_key = format!("{}|pr:o/r#9", target.id());

        script_viewer(&fake);
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "open",
                    false,
                    json!(true),
                    "sha1",
                    "2026-01-01T00:00:00Z",
                ),
                "\"p9-1\"",
            ),
        );
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-lag-seed",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();

        // Poll 2: dropped and closed, and the timeline baseline walks an empty
        // page: no event is invented and the child stays in the expansion.
        ctx.nurture.max_requests_per_poll = 12;
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "closed",
                    false,
                    json!(true),
                    "sha1",
                    "2026-01-02T00:00:00Z",
                ),
                "\"p9-2\"",
            ),
        );
        script_commit(&fake, "o/r", "sha1", "me");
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
            "mine-lag-seed",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "no unattributed event while the timeline lacks it: {events:?}"
        );
        let state = load_watch(&state_dir, "mine-lag-seed").unwrap().unwrap();
        assert_eq!(
            state.targets_state["mine_prs:o/r"].mine_dropping,
            [9u64].into_iter().collect(),
            "the seeded child stays until a timeline read attributes the close"
        );
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("open")
        );
        assert_eq!(
            state.targets_state[&child_key].object_state.as_deref(),
            Some("closed")
        );

        // Poll 3: the timeline read reports the close; it emits attributed and
        // the child leaves the expansion.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script("repos/o/r/pulls/9", not_modified("\"p9-2\""));
        script_events(
            &fake,
            "o/r",
            9,
            json!([state_event_json(
                30,
                "closed",
                "bob",
                "2026-01-02T00:00:00Z"
            )]),
        );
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
            "mine-lag-seed",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrState);
        assert_eq!(events[0].id, "pr.state:o/r#9:event:30:closed");
        assert_eq!(events[0].actor.as_deref(), Some("bob"));
        assert!(events[0].summary.contains("closed"), "{:?}", events[0]);
        let state = load_watch(&state_dir, "mine-lag-seed").unwrap().unwrap();
        assert!(state.targets_state["mine_prs:o/r"].mine_dropping.is_empty());
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("closed")
        );

        // Poll 4: the reconciled dropped child is reaped on the next pass.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-lag-seed",
            None,
            NOW + 180,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "mine-lag-seed").unwrap().unwrap();
        assert!(!state.targets_state.contains_key(&child_key));
    });
}

/// A dropped, baselined pull request whose object shows a merge the timeline
/// has not reported yet stays in the expansion; a later poll reconciles it,
/// emits the timeline's `pr.state`, and only then reaps the child.
#[test]
fn mine_prs_dropped_pr_lagging_timeline_is_retained_until_reconciled() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");
        let child_key = format!("{}|pr:o/r#9", target.id());

        script_viewer(&fake);
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        script_pr_baseline(&fake, 9, "sha1", "\"p9-1\"");
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-lag",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();

        // Poll 2: dropped and merged, but the timeline page is still empty.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_object(
                    9,
                    "closed",
                    true,
                    json!(true),
                    "sha1",
                    "2026-01-02T00:00:00Z",
                ),
                "\"p9-2\"",
            ),
        );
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
            "mine-lag",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "the lagging timeline invents nothing: {events:?}"
        );
        let state = load_watch(&state_dir, "mine-lag").unwrap().unwrap();
        assert_eq!(
            state.targets_state["mine_prs:o/r"].mine_dropping,
            [9u64].into_iter().collect(),
            "the dropped child stays until its timeline agrees"
        );
        assert_eq!(
            state.targets_state[&child_key].object_state.as_deref(),
            Some("merged")
        );
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("open")
        );

        // Poll 3: the timeline now reports the merge; it emits once and the
        // dropped child leaves the expansion.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        fake.script("repos/o/r/pulls/9", not_modified("\"p9-2\""));
        script_events(
            &fake,
            "o/r",
            9,
            json!([state_event_json(
                30,
                "merged",
                "bob",
                "2026-01-02T00:00:00Z"
            )]),
        );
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
            "mine-lag",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrState);
        assert_eq!(events[0].actor.as_deref(), Some("bob"));
        assert_eq!(events[0].id, "pr.state:o/r#9:event:30:merged");
        let state = load_watch(&state_dir, "mine-lag").unwrap().unwrap();
        assert!(state.targets_state["mine_prs:o/r"].mine_dropping.is_empty());
        assert_eq!(
            state.targets_state[&child_key].pr_state.as_deref(),
            Some("merged")
        );

        // Poll 4: the reconciled dropped child is reaped on the next pass.
        fake.script_list(&pulls_page("o/r", 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "mine-lag",
            None,
            NOW + 180,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "mine-lag").unwrap().unwrap();
        assert!(!state.targets_state.contains_key(&child_key));
    });
}

/// A fork pull request's head commit is looked up in the head repository when
/// the base repository answers 404, so the head author resolves and our own
/// fork pushes stay suppressed.
#[test]
fn fork_head_commit_404_retries_the_head_repo_and_keeps_self_push_suppressed() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = mine_prs_target("o/r");
        let child_key = format!("{}|pr:o/r#9", target.id());

        fn fork_pr(head: &str, mergeable: Value, updated: &str) -> Value {
            let mut value = pr_object(9, "open", false, mergeable, head, updated);
            value["head"]["repo"]["full_name"] = json!("forker/r-fork");
            value
        }

        // Poll 1: the base repository answers 404 for the fork head; the author
        // resolves from the pull request's head repository.
        script_viewer(&fake);
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                fork_pr("sha1", json!(true), "2026-01-01T00:00:00Z"),
                "\"p9-1\"",
            ),
        );
        fake.script(
            "repos/o/r/commits/sha1",
            http(404, &[], "{\"message\":\"Not Found\"}"),
        );
        fake.script(
            "repos/forker/r-fork/commits/sha1",
            json_http(json!({"author": {"login": "me"}}), "\"fork-c1\""),
        );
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
            "mine-fork",
            Some(vec![target.clone()]),
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty(), "{events:?}");
        let state = load_watch(&state_dir, "mine-fork").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&child_key].head_author.as_deref(),
            Some("me")
        );

        // Poll 2: our own fork push (new head, now conflicted, CI failing) is
        // suppressed because the head author resolved to our login.
        fake.script_list(&pulls_page("o/r", 1), json!([pulls_item(9, "me")]));
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                fork_pr("sha2", json!(false), "2026-01-02T00:00:00Z"),
                "\"p9-2\"",
            ),
        );
        fake.script(
            "repos/o/r/commits/sha2",
            http(404, &[], "{\"message\":\"Not Found\"}"),
        );
        fake.script(
            "repos/forker/r-fork/commits/sha2",
            json_http(json!({"author": {"login": "me"}}), "\"fork-c2\""),
        );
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
            "mine-fork",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "our own fork push suppresses mergeable and CI: {events:?}"
        );
        let state = load_watch(&state_dir, "mine-fork").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&child_key].head_author.as_deref(),
            Some("me")
        );
        assert_eq!(
            state.targets_state[&child_key].head_author_sha.as_deref(),
            Some("sha2")
        );
    });
}
