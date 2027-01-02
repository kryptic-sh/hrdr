//! The state a settled run saves, and the agent rebuilt from it.

use super::*;

/// A run whose state cannot be written says so on its transcript, and still
/// delivers its report.
#[tokio::test]
async fn a_run_whose_state_cannot_be_saved_says_so() {
    use hrdr_tools::Tool;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let ts = ts_dir.path().to_path_buf();
    // While the run's request is in flight its transcript exists: put a
    // directory where its state file goes.
    let server = MockServer::start_with_body_hook(
        vec![MockResp::Sse(vec![
            text_chunk("c1", "sub work done"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ])],
        move |_, _| {
            for entry in std::fs::read_dir(&ts).unwrap().flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    let _ = std::fs::create_dir(path.with_extension("json"));
                }
            }
        },
    )
    .await;
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    let args = json!({"prompt": "do the sub task", "description": "probe"});

    tool.execute(args, &ctx).await.unwrap();
    let result = await_background(&tool, &ctx).await;

    assert!(
        result.contains("sub work done"),
        "delivered result: {result}"
    );
    let (_path, events) = read_events(ts_dir.path());
    assert!(
        events.iter().any(|e| matches!(
            e,
            transcript_log::Record::Notice { msg } if msg.contains("could not be saved")
        )),
        "the failed save is on the transcript: {events:?}"
    );
}
