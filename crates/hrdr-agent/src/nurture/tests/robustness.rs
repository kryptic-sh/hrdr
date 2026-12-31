use super::super::state::TargetState;
use super::*;

/// GitHub emits both `merged` and `closed` for one merge; the derived state
/// transition emits one `pr.state` event, not two.
#[test]
fn merged_and_closed_events_emit_one_pr_state() {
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
            "merged-pair",
            Some(targets),
            NOW,
        ))
        .unwrap();

        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("closed", true, false, json!(true), "sha1", &[], "t1"),
                "\"p2\"",
            ),
        );
        script_events(
            &fake,
            "o/r",
            9,
            json!([
                state_event_json(30, "merged", "bob", "t1"),
                state_event_json(31, "closed", "bob", "t1"),
            ]),
        );
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "merged-pair",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "one merged event, not two: {events:?}");
        assert_eq!(events[0].kind, EventKind::PrState);
        assert!(events[0].summary.contains("merged"));
        let state = load_watch(&state_dir, "merged-pair").unwrap().unwrap();
        assert_eq!(
            state.targets_state["pr:o/r#9"].pr_state.as_deref(),
            Some("merged")
        );
    });
}

/// A mergeability or CI transition on our own unchanged head still emits; only
/// a changed own head is suppressed.
#[test]
fn own_authored_unchanged_head_mergeable_and_ci_still_emit() {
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
        script_commit(&fake, "o/r", "sha1", "me");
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
            "own-head",
            Some(targets),
            NOW,
        ))
        .unwrap();

        // Same head sha1, now conflicted and CI rerun to failure.
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("open", false, false, json!(false), "sha1", &[], "t2"),
                "\"p2\"",
            ),
        );
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs_at("failure", "t2", 8);
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "own-head",
            None,
            NOW + 60,
        ))
        .unwrap();
        let kinds: Vec<EventKind> = events.iter().map(|event| event.kind).collect();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(kinds.contains(&EventKind::PrMergeable), "{kinds:?}");
        assert!(kinds.contains(&EventKind::PrCi), "{kinds:?}");
    });
}

/// Event polling resumes at the stored last page, and a 304 primary object
/// skips timeline events entirely.
#[test]
fn event_pages_resume_and_304_skips_event_fetch() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![issue_target("o/r", 7)];
        let events_page_1 = events_page("o/r", 7);
        let events_page_2 = page("repos/o/r/issues/7/events", &[], 2);

        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(issue_json("open", &[], &[], "t0"), "\"i1\""),
        );
        fake.script(
            &events_page_1,
            linked_list(json!([label_event_json(1, "labeled", "bob", "bug", "t0")])),
        );
        fake.script_list(
            &events_page_2,
            json!([state_event_json(2, "closed", "bob", "t0")]),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "event-pages",
            Some(targets),
            NOW,
        ))
        .unwrap();
        let state = load_watch(&state_dir, "event-pages").unwrap().unwrap();
        let ts = &state.targets_state["issue:o/r#7"];
        assert_eq!(ts.events_page, 2);
        assert_eq!(ts.events_max_id, Some(2));

        fake.script(
            "repos/o/r/issues/7",
            json_http(issue_json("open", &[], &[], "t1"), "\"i2\""),
        );
        fake.script_list(
            &events_page_2,
            json!([
                state_event_json(2, "closed", "bob", "t0"),
                state_event_json(3, "reopened", "bob", "t1"),
            ]),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "event-pages",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events[0].summary.contains("reopened"));
        let events_1_calls = fake
            .calls()
            .iter()
            .filter(|call| call.endpoint == events_page_1)
            .count();
        let events_2_calls = fake
            .calls()
            .iter()
            .filter(|call| call.endpoint == events_page_2)
            .count();
        assert_eq!(events_1_calls, 1, "old event page is not re-read");
        assert_eq!(events_2_calls, 2, "poll resumes at the stored last page");
        let mut state = load_watch(&state_dir, "event-pages").unwrap().unwrap();
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        // 304 primary with no new comments: events are not fetched at all.
        fake.script("repos/o/r/issues/7", not_modified("\"i2\""));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "event-pages",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == events_page_2)
                .count(),
            2,
            "a 304 skips the events endpoint"
        );
    });
}

/// Descending ids within one poll are all treated as new against the pre-poll
/// cursor, never skipped because a larger id advanced the in-loop max first.
#[test]
fn descending_event_and_comment_ids_are_not_skipped() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![issue_target("o/r", 7)];

        script_viewer(&fake);
        fake.script(
            "repos/o/r/issues/7",
            json_http(issue_json("open", &[], &[], "t0"), "\"i1\""),
        );
        script_events(
            &fake,
            "o/r",
            7,
            json!([label_event_json(2, "labeled", "bob", "bug", "t0")]),
        );
        fake.script_list(
            &comments_page("o/r", 7, None, 1),
            json!([comment_json(100, "bob", "base", "t0")]),
        );
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "descending",
            Some(targets),
            NOW,
        ))
        .unwrap();

        fake.script(
            "repos/o/r/issues/7",
            json_http(issue_json("open", &[], &[], "t1"), "\"i2\""),
        );
        script_events(
            &fake,
            "o/r",
            7,
            json!([
                state_event_json(5, "closed", "bob", "t1"),
                label_event_json(4, "labeled", "bob", "urgent", "t1"),
            ]),
        );
        fake.script_list(
            &comments_page("o/r", 7, Some("t0"), 1),
            json!([
                comment_json(103, "bob", "newer", "t1"),
                comment_json(101, "bob", "older", "t1"),
            ]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "descending",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 4, "{events:?}");
        let state_events = events
            .iter()
            .filter(|event| event.kind == EventKind::IssueState)
            .count();
        let comment_events = events
            .iter()
            .filter(|event| event.kind == EventKind::IssueComment)
            .count();
        assert_eq!(
            state_events, 2,
            "both descending event ids emitted: {events:?}"
        );
        assert_eq!(
            comment_events, 2,
            "both descending comment ids emitted: {events:?}"
        );
        let state = load_watch(&state_dir, "descending").unwrap().unwrap();
        let ts = &state.targets_state["issue:o/r#7"];
        assert_eq!(ts.events_max_id, Some(5));
        assert_eq!(ts.comments_max_id, Some(103));
    });
}

/// A budget that exactly covers the two targets' steady-state requests is a
/// complete poll: it records success and leaves no early-stop note.
#[test]
fn exact_fit_budget_completes_without_early_stop_note() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let mut saved = WatchState::new(
            "exact-fit",
            (1..=4).map(|number| issue_target("o/r", number)).collect(),
        );
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        ctx.nurture.max_requests_per_poll = 12;
        for number in 1..=4 {
            fake.script(
                &format!("repos/o/r/issues/{number}"),
                json_http(
                    issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                    &format!("\"i{number}\""),
                ),
            );
            script_events(&fake, "o/r", number, json!([]));
            fake.script_list(&comments_page("o/r", number, None, 1), json!([]));
        }
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "exact-fit",
            None,
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());

        // Steady state: four issues, each one 304 primary plus one comments
        // page, exactly the configured minimum of eight requests.
        ctx.nurture.max_requests_per_poll = 8;
        for number in 1..=4 {
            fake.script(
                &format!("repos/o/r/issues/{number}"),
                not_modified(&format!("\"i{number}\"")),
            );
            fake.script_list(&comments_page("o/r", number, None, 1), json!([]));
        }
        let before = fake.call_count();
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "exact-fit",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert_eq!(
            fake.call_count() - before,
            8,
            "steady-state poll spends exactly its eight requests"
        );
        let state = load_watch(&state_dir, "exact-fit").unwrap().unwrap();
        assert_eq!(state.last_success_at, Some(NOW + 60));
        assert!(state.notes.is_empty(), "{:?}", state.notes);
    });
}

/// A repo baseline larger than one poll's budget resumes at the stored page
/// and folds the earlier page's timestamp into the cursor.
#[test]
fn repo_baseline_spans_budgets_and_resumes_at_the_stored_page() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 1;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = NurtureTarget::parse(&json!({"kind": "repo", "repo": "o/r"})).unwrap();
        let id = target.id();
        let mut saved = WatchState::new("repo-pages", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        let page_1 = page("repos/o/r/issues", &[("state", "all")], 1);
        let page_2 = page("repos/o/r/issues", &[("state", "all")], 2);
        fake.script(
            &page_1,
            linked_list(json!([{
                "number": 1,
                "state": "open",
                "user": {"login": "alice"},
                "labels": [{"name": "bug"}],
                "title": "first",
                "created_at": "2026-01-02T00:00:00Z",
                "updated_at": "2026-01-02T00:00:00Z",
            }])),
        );
        fake.script_list(
            &page_2,
            json!([
                {
                    "number": 2,
                    "state": "open",
                    "user": {"login": "alice"},
                    "labels": [{"name": "bug"}],
                    "title": "second",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                },
                {
                    "number": 3,
                    "state": "open",
                    "user": {"login": "bob"},
                    "labels": [{"name": "bug"}],
                    "title": "created mid-baseline",
                    "html_url": "https://github.com/o/r/issues/3",
                    "created_at": "2027-01-15T08:00:30Z",
                    "updated_at": "2027-01-15T08:00:30Z",
                },
            ]),
        );

        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "repo-pages",
            None,
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "repo-pages").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.repo_page, 2);
        assert!(!ts.repo_baseline_done);
        assert_eq!(ts.repo_baseline_at, Some(NOW));
        assert_eq!(ts.known_items, Some([1].into_iter().collect()));
        assert_eq!(
            ts.repo_pending_since.as_deref(),
            Some("2026-01-02T00:00:00Z")
        );
        assert_eq!(ts.repo_since, None);
        assert!(state.last_success_at.is_none());
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == page_1)
                .count(),
            1
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == page_2)
                .count(),
            0
        );

        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "repo-pages",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(
            events.len(),
            1,
            "an item created between baseline polls is emitted: {events:?}"
        );
        assert_eq!(events[0].kind, EventKind::ItemOpened);
        assert_eq!(events[0].id, "item.opened:o/r#3:opened:issue");
        let state = load_watch(&state_dir, "repo-pages").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.repo_page, 1);
        assert!(ts.repo_baseline_done);
        assert_eq!(ts.repo_baseline_at, None);
        assert_eq!(ts.known_items, Some([1, 2, 3].into_iter().collect()));
        assert_eq!(ts.repo_since.as_deref(), Some("2027-01-15T08:00:30Z"));
        assert_eq!(ts.repo_pending_since, None);
        assert_eq!(state.last_success_at, Some(NOW + 60));
        assert!(state.notes.is_empty(), "{:?}", state.notes);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == page_1)
                .count(),
            1,
            "the first page is not refetched"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == page_2)
                .count(),
            1
        );
    });
}

/// An events baseline larger than one poll's budget resumes on the next poll
/// instead of restarting at page 1.
#[test]
fn events_baseline_spans_budgets_and_resumes_at_the_stored_page() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 2;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = issue_target("o/r", 7);
        let id = target.id();
        let mut saved = WatchState::new("event-budget", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        let events_1 = events_page("o/r", 7);
        let events_2 = page("repos/o/r/issues/7/events", &[], 2);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        fake.script(
            &events_1,
            linked_list(json!([label_event_json(
                1,
                "labeled",
                "bob",
                "bug",
                "2026-12-01T00:00:00Z"
            )])),
        );
        fake.script_list(
            &events_2,
            json!([
                label_event_json(2, "labeled", "bob", "deps", "2026-12-02T00:00:00Z"),
                label_event_json(3, "labeled", "bob", "urgent", "2027-01-15T08:00:30Z"),
            ]),
        );

        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "event-budget",
            None,
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "event-budget").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.events_page, 2);
        assert!(!ts.events_initialized);
        assert_eq!(ts.events_max_id, Some(1));
        assert_eq!(ts.events_baseline_at, Some(NOW));
        assert!(ts.events_reconcile);
        assert!(state.last_success_at.is_none());
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == events_1)
                .count(),
            1
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == events_2)
                .count(),
            0
        );

        // The 304 primary still resumes the incomplete events baseline, and
        // the event created during the baseline walk is emitted.
        fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "event-budget",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(
            events.len(),
            1,
            "an event created between baseline polls is emitted: {events:?}"
        );
        assert_eq!(events[0].kind, EventKind::IssueState);
        assert!(events[0].summary.contains("urgent"), "{events:?}");
        let mut state = load_watch(&state_dir, "event-budget").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert!(ts.events_initialized);
        assert_eq!(ts.events_page, 2);
        assert_eq!(ts.events_max_id, Some(3));
        assert_eq!(ts.events_baseline_at, None);
        assert!(!ts.events_reconcile);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == events_1)
                .count(),
            1,
            "the baseline resumed at page 2 without rereading page 1"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == events_2)
                .count(),
            1
        );
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        // The budget's exact fit on the next poll completes the comments
        // baseline and records success.
        fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "event-budget",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "event-budget").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert!(ts.comments_initialized);
        assert_eq!(state.last_success_at, Some(NOW + 120));
        assert!(state.notes.is_empty(), "{:?}", state.notes);
    });
}

/// A comments baseline larger than one poll's budget resumes at the stored
/// page and folds both pages' timestamps into the cursor.
#[test]
fn comment_drain_spans_budgets_and_resumes_at_the_stored_page() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 3;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = issue_target("o/r", 7);
        let id = target.id();
        let mut saved = WatchState::new("comment-budget", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        let comments_1 = comments_page("o/r", 7, None, 1);
        let comments_2 = comments_page("o/r", 7, None, 2);
        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script(
            &comments_1,
            linked_list(json!([comment_json(
                10,
                "bob",
                "one",
                "2026-01-01T00:00:01Z"
            )])),
        );
        fake.script_list(
            &comments_2,
            json!([
                comment_json(11, "bob", "two", "2026-01-01T00:00:02Z"),
                comment_json(12, "bob", "three", "2027-01-15T08:00:30Z"),
            ]),
        );

        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "comment-budget",
            None,
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "comment-budget").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.comments_page, 2);
        assert!(!ts.comments_initialized);
        assert_eq!(ts.comments_baseline_at, Some(NOW));
        assert_eq!(ts.comments_max_id, Some(10));
        assert_eq!(ts.comments_since, None);
        assert_eq!(
            ts.comments_pending_since.as_deref(),
            Some("2026-01-01T00:00:01Z")
        );
        assert!(state.last_success_at.is_none());
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == comments_1)
                .count(),
            1
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == comments_2)
                .count(),
            0
        );

        ctx.nurture.max_requests_per_poll = 2;
        fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "comment-budget",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(
            events.len(),
            1,
            "a comment created between baseline polls is emitted: {events:?}"
        );
        assert_eq!(events[0].kind, EventKind::IssueComment);
        assert_eq!(events[0].id, "issue.comment:o/r#7:comment:12");
        let state = load_watch(&state_dir, "comment-budget").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.comments_page, 1);
        assert!(ts.comments_initialized);
        assert_eq!(ts.comments_baseline_at, None);
        assert_eq!(ts.comments_max_id, Some(12));
        assert_eq!(ts.comments_since.as_deref(), Some("2027-01-15T08:00:30Z"));
        assert_eq!(ts.comments_pending_since, None);
        assert_eq!(state.last_success_at, Some(NOW + 60));
        assert!(state.notes.is_empty(), "{:?}", state.notes);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == comments_1)
                .count(),
            1,
            "the first page is not refetched"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == comments_2)
                .count(),
            1
        );
    });
}

/// When the primary object shows a merge before the timeline catches up, the
/// next 304 poll still reads events and reconciles the missed transition.
#[test]
fn pr_state_reconciles_a_lagged_merge_event_after_a_304() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = pr_target("o/r", 9);
        let id = target.id();
        let mut saved = WatchState::new("pr-reconcile", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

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
            "pr-reconcile",
            None,
            NOW,
        ))
        .unwrap();

        // Primary says merged, timeline is lagging with no events yet.
        fake.script(
            "repos/o/r/pulls/9",
            json_http(
                pr_json("closed", true, false, json!(true), "sha1", &[], "t1"),
                "\"p2\"",
            ),
        );
        script_events(&fake, "o/r", 9, json!([]));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pr-reconcile",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty(), "the lagged event is not invented");
        let state = load_watch(&state_dir, "pr-reconcile").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&id].object_state.as_deref(),
            Some("merged")
        );
        assert_eq!(state.targets_state[&id].pr_state.as_deref(), Some("open"));

        // A 304 primary still reconciles against events and emits once.
        fake.script("repos/o/r/pulls/9", not_modified("\"p2\""));
        script_events(
            &fake,
            "o/r",
            9,
            json!([
                state_event_json(30, "merged", "bob", "t1"),
                state_event_json(31, "closed", "bob", "t1"),
            ]),
        );
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pr-reconcile",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrState);
        assert!(events[0].summary.contains("merged"));
        let mut state = load_watch(&state_dir, "pr-reconcile").unwrap().unwrap();
        assert_eq!(state.targets_state[&id].pr_state.as_deref(), Some("merged"));
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        // Once object and event state agree, a 304 skips events again.
        fake.script("repos/o/r/pulls/9", not_modified("\"p2\""));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "pr-reconcile",
            None,
            NOW + 180,
        ))
        .unwrap();
        assert!(events.is_empty());
        let events_calls = fake
            .calls()
            .iter()
            .filter(|call| call.endpoint == events_page("o/r", 9))
            .count();
        assert_eq!(
            events_calls, 3,
            "baseline, lagged primary and reconciliation once each"
        );
    });
}

/// When the primary issue object shows `closed` before its timeline event
/// arrives, a later 304 poll still fetches events and emits the transition.
#[test]
fn issue_state_reconciles_a_lagged_close_event_after_a_304() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = issue_target("o/r", 7);
        let id = target.id();
        let mut saved = WatchState::new("issue-reconcile", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        fake.script(
            "repos/o/r/issues/7",
            json_http(issue_json("open", &[], &[], "t0"), "\"i1\""),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "issue-reconcile",
            None,
            NOW,
        ))
        .unwrap();

        fake.script(
            "repos/o/r/issues/7",
            json_http(issue_json("closed", &[], &[], "t1"), "\"i2\""),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "issue-reconcile",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "issue-reconcile").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&id].object_state.as_deref(),
            Some("closed")
        );
        assert_eq!(
            state.targets_state[&id].issue_state.as_deref(),
            Some("open")
        );

        fake.script("repos/o/r/issues/7", not_modified("\"i2\""));
        script_events(
            &fake,
            "o/r",
            7,
            json!([state_event_json(1, "closed", "bob", "t1")]),
        );
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "issue-reconcile",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::IssueState);
        assert!(events[0].summary.contains("closed"));
        let mut state = load_watch(&state_dir, "issue-reconcile").unwrap().unwrap();
        assert_eq!(
            state.targets_state[&id].issue_state.as_deref(),
            Some("closed")
        );
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        fake.script("repos/o/r/issues/7", not_modified("\"i2\""));
        fake.script_list(&comments_page("o/r", 7, None, 1), json!([]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "issue-reconcile",
            None,
            NOW + 180,
        ))
        .unwrap();
        assert!(events.is_empty());
        let events_calls = fake
            .calls()
            .iter()
            .filter(|call| call.endpoint == events_page("o/r", 7))
            .count();
        assert_eq!(
            events_calls, 3,
            "baseline, lagged primary and reconciliation once each"
        );
    });
}

#[test]
fn since_cursors_widen_by_one_second_for_same_second_updates() {
    assert_eq!(
        widened_since("2026-01-01T00:00:00Z"),
        "2025-12-31T23:59:59Z"
    );
    assert_eq!(widened_since("t0"), "t0");
    assert_eq!(widened_since(""), "");
}

/// An old comment edited after the baseline advances `comments_since` without
/// emitting a new comment event, so the next poll does not redownload it.
#[test]
fn edited_old_comment_advances_since_without_a_new_event() {
    with_root(|root| {
        let ctx = test_ctx(root);
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = issue_target("o/r", 7);
        let id = target.id();
        let mut saved = WatchState::new("edit-cursor", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        fake.script(
            "repos/o/r/issues/7",
            json_http(
                issue_json("open", &[], &[], "2026-01-01T00:00:00Z"),
                "\"i1\"",
            ),
        );
        script_events(&fake, "o/r", 7, json!([]));
        fake.script_list(
            &comments_page("o/r", 7, None, 1),
            json!([comment_json(10, "bob", "original", "2026-01-01T00:00:01Z")]),
        );
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "edit-cursor",
            None,
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        let state = load_watch(&state_dir, "edit-cursor").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.comments_since.as_deref(), Some("2026-01-01T00:00:01Z"));
        assert_eq!(ts.comments_max_id, Some(10));

        fake.script("repos/o/r/issues/7", not_modified("\"i1\""));
        let edited = json!({
            "id": 10,
            "user": {"login": "bob"},
            "body": "edited",
            "html_url": "https://github.com/o/r/issues/7#issuecomment-10",
            "created_at": "2026-01-01T00:00:01Z",
            "updated_at": "2026-01-02T00:00:00Z",
        });
        let since_query = comments_page("o/r", 7, Some("2026-01-01T00:00:01Z"), 1);
        fake.script_list(&since_query, json!([edited]));
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "edit-cursor",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "an edit emits no new comment: {events:?}"
        );
        let state = load_watch(&state_dir, "edit-cursor").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.comments_since.as_deref(), Some("2026-01-02T00:00:00Z"));
        assert_eq!(ts.comments_max_id, Some(10));
        assert_eq!(ts.comments_pending_since, None);
        assert!(ts.comments_initialized);
        assert_eq!(state.last_success_at, Some(NOW + 60));
        assert!(
            fake.calls().iter().any(|call| call.endpoint == since_query),
            "the edited comment is fetched through the widened since query: {:?}",
            fake.calls()
                .iter()
                .map(|call| &call.endpoint)
                .collect::<Vec<_>>()
        );
    });
}

/// The accepted minimum request budget reaches every PR stage, including the
/// status fetch that emits `pr.ci`.
#[test]
fn minimum_budget_reaches_pr_ci_status_and_emits_ci() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = hrdr_tools::MIN_NURTURE_MAX_REQUESTS;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = pr_target("o/r", 9);
        let id = target.id();
        let mut saved = WatchState::new("min-budget-pr", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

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
        let (checks, status) = ci_outputs_at("success", "2026-01-02T00:00:05Z", 7);
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let before = fake.call_count();
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "min-budget-pr",
            None,
            NOW,
        ))
        .unwrap();
        assert!(events.is_empty());
        assert_eq!(
            fake.call_count() - before,
            8,
            "a base-repo PR poll spends eight requests; the ninth of the minimum \
             budget covers a fork head's commit lookup"
        );
        let state = load_watch(&state_dir, "min-budget-pr").unwrap().unwrap();
        assert_eq!(state.last_success_at, Some(NOW));
        assert!(state.notes.is_empty(), "{:?}", state.notes);
        assert_eq!(
            state.targets_state[&id].ci_conclusion.as_deref(),
            Some("success")
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == "repos/o/r/commits/sha1/status")
                .count(),
            1
        );

        fake.script("repos/o/r/pulls/9", not_modified("\"p1\""));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&reviews_page("o/r", 9), json!([]));
        let (checks, status) = ci_outputs_at("failure", "2026-01-02T00:05:00Z", 8);
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "min-budget-pr",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, EventKind::PrCi);
        assert!(events[0].summary.contains("failure"), "{events:?}");
        let state = load_watch(&state_dir, "min-budget-pr").unwrap().unwrap();
        assert_eq!(state.last_success_at, Some(NOW + 60));
        assert!(state.notes.is_empty(), "{:?}", state.notes);
        assert_eq!(
            state.targets_state[&id].ci_conclusion.as_deref(),
            Some("failure")
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == "repos/o/r/commits/sha1/status")
                .count(),
            2
        );
    });
}

/// A target cut off by the budget is named in the note and gets first turn on
/// the next poll, so both targets reach their CI stage under the minimum budget.
#[test]
fn budget_stop_note_names_stopped_target_and_prioritizes_it() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = hrdr_tools::MIN_NURTURE_MAX_REQUESTS;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let targets = vec![pr_target("o/r", 9), pr_target("o/r", 10)];
        let id_9 = targets[0].id();
        let id_10 = targets[1].id();
        let seeded = |sha: &str| TargetState {
            object_etag: Some("\"p\"".to_string()),
            object_state: Some("open".to_string()),
            pr_state: Some("open".to_string()),
            events_initialized: true,
            comments_initialized: true,
            review_comments_initialized: true,
            reviews_initialized: true,
            head_sha: Some(sha.to_string()),
            head_author_sha: Some(sha.to_string()),
            head_author: Some("bob".to_string()),
            ci_sha: Some(sha.to_string()),
            ci_conclusion: Some("pending".to_string()),
            ..Default::default()
        };
        let mut saved = WatchState::new("fair-rotation", targets);
        saved.viewer_login = Some("me".to_string());
        saved.targets_state.insert(id_9.clone(), seeded("sha9"));
        saved.targets_state.insert(id_10.clone(), seeded("sha10"));
        save_watch(&state_dir, &saved).unwrap();

        let script_full = |number: u64, sha: &str, at: &str, run_id: u64| {
            fake.script(&format!("repos/o/r/pulls/{number}"), not_modified("\"p\""));
            fake.script_list(&comments_page("o/r", number, None, 1), json!([]));
            fake.script_list(&review_comments_page("o/r", number, None, 1), json!([]));
            fake.script_list(&reviews_page("o/r", number), json!([]));
            let (checks, status) = ci_outputs_at("success", at, run_id);
            fake.script(&format!("repos/o/r/commits/{sha}/check-runs"), checks);
            fake.script(&format!("repos/o/r/commits/{sha}/status"), status);
        };
        let script_partial = |number: u64| {
            fake.script(&format!("repos/o/r/pulls/{number}"), not_modified("\"p\""));
            fake.script_list(&comments_page("o/r", number, None, 1), json!([]));
            fake.script_list(&review_comments_page("o/r", number, None, 1), json!([]));
        };

        // Poll 1: target 9 takes six requests and finishes; target 10 gets three
        // for primary, conversation comments and review comments, then stops at
        // reviews under the nine-request minimum budget.
        script_full(9, "sha9", "2027-01-15T08:00:10Z", 1);
        script_partial(10);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "fair-rotation",
            None,
            NOW,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].number, 9);
        assert_eq!(events[0].kind, EventKind::PrCi);
        let mut state = load_watch(&state_dir, "fair-rotation").unwrap().unwrap();
        assert_eq!(state.next_target_index, 1);
        assert!(
            state.notes.iter().any(|note| note.contains("pr o/r#10")),
            "{:?}",
            state.notes
        );
        assert!(state.last_success_at.is_none());
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        // Poll 2 starts target 10: it gets a full budget and reaches CI.
        script_full(10, "sha10", "2027-01-15T08:01:10Z", 2);
        script_partial(9);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "fair-rotation",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].number, 10);
        assert_eq!(events[0].kind, EventKind::PrCi);
        let mut state = load_watch(&state_dir, "fair-rotation").unwrap().unwrap();
        assert_eq!(state.next_target_index, 0);
        assert_eq!(
            state.targets_state[&id_10].ci_conclusion.as_deref(),
            Some("success")
        );
        assert!(
            state.notes.iter().any(|note| note.contains("pr o/r#9")),
            "{:?}",
            state.notes
        );
        state.pending.clear();
        save_watch(&state_dir, &state).unwrap();

        // Poll 3 starts target 9 again, showing the rotation keeps cycling.
        script_full(9, "sha9", "2027-01-15T08:02:10Z", 3);
        script_partial(10);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "fair-rotation",
            None,
            NOW + 120,
        ))
        .unwrap();
        assert!(events.is_empty(), "{events:?}");
        let state = load_watch(&state_dir, "fair-rotation").unwrap().unwrap();
        assert_eq!(state.next_target_index, 1);
        assert!(
            state.notes.iter().any(|note| note.contains("pr o/r#10")),
            "{:?}",
            state.notes
        );
    });
}

#[test]
fn baseline_timestamp_comparison_requires_a_later_iso_timestamp() {
    assert!(!timestamp_after(None, Some(NOW)));
    assert!(!timestamp_after(Some("t1"), Some(NOW)));
    assert!(!timestamp_after(Some("2027-01-15T08:00:00Z"), Some(NOW)));
    assert!(timestamp_after(Some("2027-01-15T08:00:01Z"), Some(NOW)));
    assert!(!timestamp_after(Some("2027-01-15T08:00:01Z"), None));
}

/// Response `Date` headers parse as RFC 2822 HTTP dates; missing or malformed
/// dates return `None` so callers fall back to the poll clock.
#[test]
fn response_date_header_parses_and_missing_or_bad_headers_fall_back() {
    let dated = http(200, &[("date", "Fri, 15 Jan 2027 08:00:00 GMT")], "{}");
    let response = parse_http_response(&dated.stdout).expect("an HTTP response");
    assert_eq!(response.date_seconds(), Some(NOW));

    let undated = http(200, &[], "{}");
    let response = parse_http_response(&undated.stdout).expect("an HTTP response");
    assert_eq!(response.date_seconds(), None);

    let malformed = http(200, &[("date", "not an HTTP date")], "{}");
    let response = parse_http_response(&malformed.stdout).expect("an HTTP response");
    assert_eq!(response.date_seconds(), None);
}

/// A reviews baseline larger than one poll's budget resumes on the next poll,
/// uses the first page's `Date` header as its start, and emits a review
/// submitted during the walk.
#[test]
fn reviews_baseline_spans_budgets_and_emits_a_mid_walk_review() {
    with_root(|root| {
        let mut ctx = test_ctx(root);
        ctx.nurture.max_requests_per_poll = 6;
        let state_dir = root.join("state");
        let fake = FakeGh::new();
        let target = pr_target("o/r", 9);
        let id = target.id();
        let mut saved = WatchState::new("review-budget", vec![target]);
        saved.viewer_login = Some("me".to_string());
        save_watch(&state_dir, &saved).unwrap();

        let reviews_1 = reviews_page("o/r", 9);
        let reviews_2 = page("repos/o/r/pulls/9/reviews", &[], 2);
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
        fake.script(
            &reviews_1,
            dated_linked_list(
                "Fri, 15 Jan 2027 09:00:00 GMT",
                json!([review_json(
                    1,
                    "bob",
                    "COMMENTED",
                    "early review",
                    "2027-01-15T08:30:00Z"
                )]),
            ),
        );
        fake.script(
            &reviews_2,
            dated_list(
                "Fri, 15 Jan 2027 09:05:00 GMT",
                json!([
                    review_json(
                        2,
                        "bob",
                        "COMMENTED",
                        "still before baseline",
                        "2027-01-15T08:45:00Z"
                    ),
                    review_json(
                        3,
                        "bob",
                        "APPROVED",
                        "mid-walk review",
                        "2027-01-15T09:02:00Z"
                    ),
                ]),
            ),
        );

        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "review-budget",
            None,
            NOW,
        ))
        .unwrap();
        assert!(
            events.is_empty(),
            "a review submitted before the first page's Date is baseline: {events:?}"
        );
        let state = load_watch(&state_dir, "review-budget").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.reviews_page, 2);
        assert!(!ts.reviews_initialized);
        assert_eq!(ts.reviews_max_id, Some(1));
        assert_eq!(ts.reviews_baseline_at, Some(NOW + 3600));
        assert!(state.last_success_at.is_none());
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == reviews_1)
                .count(),
            1
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == reviews_2)
                .count(),
            0
        );

        fake.script("repos/o/r/pulls/9", not_modified("\"p1\""));
        fake.script_list(&comments_page("o/r", 9, None, 1), json!([]));
        fake.script_list(&review_comments_page("o/r", 9, None, 1), json!([]));
        let (checks, status) = ci_outputs("success");
        fake.script("repos/o/r/commits/sha1/check-runs", checks);
        fake.script("repos/o/r/commits/sha1/status", status);
        let events = block_on(poll_watch(
            fake.as_ref(),
            &ctx,
            &state_dir,
            "review-budget",
            None,
            NOW + 60,
        ))
        .unwrap();
        assert_eq!(
            events.len(),
            1,
            "a review submitted after the baseline started is emitted: {events:?}"
        );
        assert_eq!(events[0].kind, EventKind::PrReview);
        assert!(events[0].summary.contains("mid-walk review"), "{events:?}");
        let state = load_watch(&state_dir, "review-budget").unwrap().unwrap();
        let ts = &state.targets_state[&id];
        assert_eq!(ts.reviews_page, 1);
        assert!(ts.reviews_initialized);
        assert_eq!(ts.reviews_baseline_at, None);
        assert_eq!(ts.reviews_max_id, Some(3));
        assert_eq!(
            ts.review_states.get("1").map(String::as_str),
            Some("COMMENTED")
        );
        assert_eq!(
            ts.review_states.get("2").map(String::as_str),
            Some("COMMENTED")
        );
        assert_eq!(
            ts.review_states.get("3").map(String::as_str),
            Some("APPROVED")
        );
        assert_eq!(state.last_success_at, Some(NOW + 60));
        assert!(state.notes.is_empty(), "{:?}", state.notes);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == reviews_1)
                .count(),
            1
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.endpoint == reviews_2)
                .count(),
            1
        );
    });
}
