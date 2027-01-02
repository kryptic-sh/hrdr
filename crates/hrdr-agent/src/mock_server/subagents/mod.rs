//! Delegated sub-agent tests against the mock server, by what they cover; the
//! helpers more than one area uses live here.

use super::*;

use crate::{
    ChildDirCell,
    SubagentTool,
    transcript_log,
};

mod child_setup;
mod continuations;
mod rate_limit;
mod release;
mod results;
mod snapshots;
mod transcripts;
mod unload;

/// A child transcript directory for a test: `dir` paired with its form
/// relative to its parent, the test's stand-in session directory.
fn test_child_dir(dir: &std::path::Path) -> crate::ChildTranscriptDir {
    crate::ChildTranscriptDir::new(
        dir.parent().expect("a temp dir has a parent"),
        dir.to_path_buf(),
    )
    .expect("a temp dir is under its parent")
}

/// Build a `task` tool whose spawned sub-agents talk to `base_url` and
/// whose transcripts land in `ts_dir`.
fn transcript_tool(
    base_url: String,
    cwd: &std::path::Path,
    ts_dir: &std::path::Path,
) -> SubagentTool {
    let mut cfg = test_cfg(base_url, cwd);
    // Read-only: the mock sub-agent only streams text, and a read-only
    // sub-agent shares the cwd (no git worktree is set up), keeping the
    // test's tempdir free of git plumbing.
    cfg.read_only = true;
    transcript_tool_on(cfg, ts_dir, super::AgentRegistry::new())
}

/// [`transcript_tool`] with its sub-agents' config and the registry they land in
/// given, for a test that watches them or needs them configured otherwise.
fn transcript_tool_on(
    cfg: AgentConfig,
    ts_dir: &std::path::Path,
    live: super::AgentRegistry,
) -> SubagentTool {
    let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        test_child_dir(ts_dir),
    ))));
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live,
    )
}

/// Drive a just-spawned background sub-agent to its first report: wait for the
/// row to settle, then return the delivered result recorded on the registry.
///
/// Deliberately not "await the task": a settled run stays addressable for its
/// retention window, so its task keeps waiting for one more prompt and outlives
/// the report it already published.
async fn await_background(_tool: &SubagentTool, ctx: &hrdr_tools::ToolContext) -> String {
    for _ in 0..3_000 {
        if let Ok(v) = ctx.background_tasks.lock()
            && let Some(result) = v.iter().find(|t| t.done).and_then(|t| t.result.clone())
        {
            return result;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the background task settled within the timeout");
}

fn read_events(ts_dir: &std::path::Path) -> (std::path::PathBuf, Vec<transcript_log::Record>) {
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(ts_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        // The sub-agent now writes a sibling `<stem>.json` state snapshot
        // next to its `<stem>.jsonl` crash-trail; this helper reads the
        // jsonl record stream only.
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    assert_eq!(files.len(), 1, "exactly one transcript file: {files:?}");
    let body = std::fs::read_to_string(&files[0]).unwrap();
    let events = body
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (files[0].clone(), events)
}
