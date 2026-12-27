use super::super::*;

/// Running background work is any row that has neither finished nor been
/// cancelled, whatever produced it.
#[tokio::test]
async fn running_background_work_counts_every_unfinished_uncancelled_row() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let tasks = agent.background_tasks();
    let row = |kind, done, cancelled| hrdr_tools::BackgroundTask {
        id: 1,
        kind,
        done,
        cancelled,
        ..Default::default()
    };
    let cases = [
        (hrdr_tools::BackgroundKind::Command, false, false, true),
        (hrdr_tools::BackgroundKind::Tool, false, false, true),
        (hrdr_tools::BackgroundKind::Task, false, false, true),
        (hrdr_tools::BackgroundKind::Command, true, false, false),
        (hrdr_tools::BackgroundKind::Command, false, true, false),
    ];
    for (kind, done, cancelled, running) in cases {
        *tasks.lock().unwrap() = vec![row(kind, done, cancelled)];
        assert_eq!(
            agent.has_running_background_work(),
            running,
            "{kind:?} done={done} cancelled={cancelled}"
        );
    }
}

/// The user's own `!command` reports to the user, so a turn that ends while it
/// runs is not waiting on it.
#[tokio::test]
async fn a_users_command_is_not_the_agents_background_work() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    *agent.background_tasks().lock().unwrap() = vec![hrdr_tools::BackgroundTask {
        id: 1,
        user_command: Some("npm run dev".to_string()),
        ..Default::default()
    }];
    assert!(!agent.has_running_background_work());
}
