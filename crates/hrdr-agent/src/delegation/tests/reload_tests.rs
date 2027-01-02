//! Rebuilding a run under a parent: what it takes from the parent.

use super::super::*;
use super::recorded_default_tests::write_settled_subagent_fixture;

/// A rebuilt run keeps its memory where a spawned one does, in the parent's
/// project, not in one derived from its own folder.
#[test]
fn a_rebuilt_run_shares_its_parents_project_memory() {
    hrdr_test_support::with_test_env(|_| {
        let work = tempfile::tempdir().unwrap();
        let base_url = "http://127.0.0.1:9/v1";
        let mut cfg = crate::mock_server::memory_test_cfg(base_url.to_string(), work.path());
        cfg.model = "local://m".parse().unwrap();
        let parent = Agent::new(cfg.clone()).unwrap();
        let (record, saved) = write_settled_subagent_fixture(
            &work.path().join("subagents"),
            work.path(),
            "000-memory",
            work.path(),
            base_url,
            1,
            "inspect",
            "done",
        );
        // The launch config names no memory folders; the parent agent has them.
        cfg.memory_roots = None;

        let rebuilt = parent
            .rebuild_run(&cfg, &record, &saved, work.path(), Reload::NewProcess)
            .expect("the run rebuilds")
            .agent;

        assert!(parent.ctx.memory_project.is_some());
        assert_eq!(rebuilt.ctx.memory_project, parent.ctx.memory_project);
        assert_eq!(rebuilt.ctx.memory_global, parent.ctx.memory_global);
    });
}
