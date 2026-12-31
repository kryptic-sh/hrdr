//! A sub-agent's own background commands stop when the sub-agent is taken away.

use super::super::*;
use super::recorded_default_tests::{
    register_bg_subagent,
    write_settled_subagent_fixture,
};

/// A command row in `agent`'s own list, and what notifies its supervisor.
async fn hold_a_command(agent: &AgentHandle) -> Arc<tokio::sync::Notify> {
    let stop = Arc::new(tokio::sync::Notify::new());
    let agent = agent.lock().await;
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 900,
            kind: hrdr_tools::BackgroundKind::Command,
            cancel_notify: Some(Arc::clone(&stop)),
            ..Default::default()
        });
    stop
}

/// Run `take_away` and check that it told the command of `agent` to stop.
async fn assert_stops_the_command(agent: AgentHandle, take_away: impl Future<Output = ()>) {
    let stop = hold_a_command(&agent).await;
    let stopped = stop.notified();
    tokio::pin!(stopped);
    stopped.as_mut().enable();

    take_away.await;

    tokio::time::timeout(std::time::Duration::from_secs(30), stopped)
        .await
        .expect("the command is told to stop");
    assert!(
        agent
            .lock()
            .await
            .background_tasks()
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn agent_cancel_stops_the_commands_of_the_sub_agent() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let handles = bg_handles();
    let key = register_bg_subagent(&live, &ctx, &handles, 42, "explorer", true, false);
    let cancel = TaskCancelTool {
        bg_handles: handles,
        live: live.clone(),
    };

    assert_stops_the_command(live.handle(key).unwrap().0, async {
        hrdr_tools::Tool::execute(&cancel, serde_json::json!({ "id": 42 }), &ctx)
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn agent_release_stops_the_commands_of_the_sub_agent() {
    for args in [
        serde_json::json!({ "id": 42 }),
        serde_json::json!({ "all": true }),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
        let live = AgentRegistry::new();
        let handles = bg_handles();
        let key = register_bg_subagent(&live, &ctx, &handles, 42, "explorer", false, true);
        let release = TaskReleaseTool {
            bg_handles: handles,
            live: live.clone(),
        };

        assert_stops_the_command(live.handle(key).unwrap().0, async {
            let out = hrdr_tools::Tool::execute(&release, args, &ctx)
                .await
                .unwrap();
            assert!(out.contains("Released"), "{out}");
        })
        .await;
    }
}

/// Adopting another session drops the restored sub-agents of the one left.
#[tokio::test]
async fn pruning_a_restored_sub_agent_stops_its_commands() {
    let work = tempfile::tempdir().unwrap();
    let cwd = hrdr_tools::canonical_cwd_or_nearest(work.path());
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: cwd.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &cwd,
        "000-explore",
        &cwd,
        base_url,
        17,
        "inspect auth",
        "done",
    );
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let (key, _) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("the run restores")
        .expect("the restored run registers");
    let (restored, _) = parent.registry.handle(key).expect("a live restored run");

    assert_stops_the_command(restored, async {
        parent.prune_stale_restored_runs(&[]);
    })
    .await;
}
