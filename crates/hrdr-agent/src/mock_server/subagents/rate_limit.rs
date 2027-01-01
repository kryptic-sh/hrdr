use super::results::subagent_tool_from;
use super::*;

use std::time::{
    Duration,
    Instant,
};

/// Two sub-agents spawned in one tick to a provider with a limit take rising
/// stagger slots, so their first requests do not go out together: the second
/// spawn's first request arrives about one slot (500 ms) after the first's.
/// The endpoint is a local mock server, so the limit comes from the configured
/// provider cap — a fan-out to a provider with no limit gets no stagger.
#[tokio::test]
async fn two_sub_agents_spawned_in_one_tick_stagger_their_first_requests() {
    use hrdr_tools::Tool;

    let arrivals: Arc<std::sync::Mutex<Vec<Instant>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&arrivals);
    let server = MockServer::start_with_hook(
        vec![
            MockResp::Sse(vec![
                text_chunk("c1", "one"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c2", "two"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_| recorded.lock().unwrap().push(Instant::now()),
    )
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    // A configured cap makes the provider limited, so the fan-out staggers
    // even though the endpoint is a loopback mock.
    cfg.providers.insert(
        "local".to_string(),
        crate::ProviderConfig {
            base_url: server.base_url(),
            max_concurrent_requests: Some(8),
            ..Default::default()
        },
    );
    let tool = subagent_tool_from(cfg);
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(json!({"prompt": "first", "description": "first"}), &ctx)
        .await
        .unwrap();
    tool.execute(json!({"prompt": "second", "description": "second"}), &ctx)
        .await
        .unwrap();
    for _ in 0..3_000 {
        let done = ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .filter(|task| task.done)
            .count();
        if done == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let arrivals = arrivals.lock().unwrap().clone();
    assert_eq!(arrivals.len(), 2, "each sub-agent made its first request");
    let gap = arrivals[1].duration_since(arrivals[0]);
    assert!(
        gap >= Duration::from_millis(500),
        "the second spawn's first request must wait a stagger slot, gap {gap:?}"
    );
    // Upper bound is only a sanity guard against a stuck run: the two workers
    // start on their own threads and a loaded runner can delay either one.
    assert!(
        gap < Duration::from_secs(10),
        "the stagger should be far below ten seconds, gap {gap:?}"
    );
}
