use super::*;

/// `max_cost` stops the turn before the first model call once the
/// session counter has reached the cap (a zero cap trips immediately), with
/// the typed cap error and no separate Notice (the error is the only report).
#[tokio::test]
async fn max_cost_zero_stops_before_any_model_call() {
    let server = MockServer::start(vec![]).await; // must never be hit
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_cost = Some(0.0);
    let mut agent = Agent::new(cfg).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    let err = agent
        .run_input("hi", |ev| events.push(ev.into_event()))
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<crate::BudgetCapReached>().is_some(),
        "typed budget-cap error: {err}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("cost budget"))),
        "the error is not duplicated as a Notice: {events:?}"
    );
}

/// Default (fail-closed): a `max_cost` run refuses an unpriced model at
/// preflight, before any model call. The model is pinned unpriced via the
/// price memo so the check is deterministic and never reads the catalog.
#[tokio::test]
async fn max_cost_refuses_unpriced_model_by_default() {
    let server = MockServer::start(vec![]).await; // must never be hit
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_cost = Some(5.0); // allow_unpriced defaults false
    let mut agent = Agent::new(cfg).unwrap();
    let key = agent.resolved.reference().clone();
    agent.cost_rates = Some((key, None)); // unpriced
    let mut events: Vec<AgentEvent> = Vec::new();
    let err = agent
        .run_input("hi", |ev| events.push(ev.into_event()))
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<crate::UnpricedBudgetRefusal>().is_some(),
        "typed unpriced refusal: {err}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unpriced model"))),
        "the error is not duplicated as a Notice: {events:?}"
    );
}

/// `allow_unpriced` lets the same capped run proceed on the unpriced
/// model; the call is excluded from the counter, so the session total is
/// reported as a floor (partial) and the `Usage` event admits it.
#[tokio::test]
async fn allow_unpriced_lets_a_capped_run_proceed_and_marks_it_partial() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "hi back"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_cost = Some(5.0);
    cfg.allow_unpriced = true;
    let mut agent = Agent::new(cfg).unwrap();
    let key = agent.resolved.reference().clone();
    agent.cost_rates = Some((key, None)); // unpriced, deterministic
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("hi", |ev| events.push(ev.into_event()))
        .await
        .expect("the unpriced call proceeds under allow_unpriced");
    assert!(
        agent.session_cost_partial(),
        "an excluded unpriced call makes the total a floor"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Usage {
                cost_partial: true,
                ..
            }
        )),
        "the usage event admits it excludes unpriced usage: {events:?}"
    );
    let notices: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Notice(n) if n.contains("max_cost cannot be applied") => Some(n),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices.len(),
        1,
        "the capped run says once that the cap cannot be applied: {events:?}"
    );
}

/// `allow_unpriced` does NOT disable the cap: once counted (priced) spend
/// reaches it, the run still stops. Seeding the counter past the cap
/// stands in for that priced spend (the counter is the enforcement point).
#[tokio::test]
async fn allow_unpriced_still_enforces_the_cap_on_counted_spend() {
    let server = MockServer::start(vec![]).await; // must never be hit
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_cost = Some(1.0);
    cfg.allow_unpriced = true;
    let mut agent = Agent::new(cfg).unwrap();
    agent.set_session_cost(2.0); // priced spend already past the cap
    let err = agent.run_input("hi", |_| {}).await.unwrap_err();
    assert!(
        err.to_string().contains("exhausted"),
        "cap still bites: {err}"
    );
}
