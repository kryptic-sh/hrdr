//! Jail Part B: isolated per-agent scratch/output roots and guarded walk roots.

use super::*;

/// Every jailed agent gets its own scratch and tool-output directories, and
/// those (not the process-wide ones) are its readable roots.
#[test]
fn isolated_jail_dirs_are_per_agent_and_readable() {
    let a_scratch = crate::isolated_scratch_dir();
    let b_scratch = crate::isolated_scratch_dir();
    assert_ne!(a_scratch, b_scratch);
    assert!(a_scratch.is_dir());
    assert!(b_scratch.is_dir());
    let a_out = crate::isolated_tool_output_dir();
    let b_out = crate::isolated_tool_output_dir();
    assert_ne!(a_out, b_out);
    assert!(a_out.is_dir());
    let ws = tempfile::tempdir().unwrap();
    let cwd = ws.path().join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let policy =
        SandboxPolicy::for_agent_with_dirs(SandboxMode::Jail, &cwd, &[], &a_scratch, &a_out);
    let contains = |root: &Path| {
        let canon = crate::canonicalize_nearest(root);
        policy.readable_roots.iter().any(|r| r == &canon)
    };
    assert!(contains(&a_scratch), "own scratch is readable");
    assert!(contains(&a_out), "own output is readable");
    assert!(
        !contains(crate::session_scratch_dir()),
        "process scratch is not"
    );
    assert!(
        !contains(&crate::tool_output_dir()),
        "process output is not"
    );
    let _ = std::fs::remove_dir_all(&a_scratch);
    let _ = std::fs::remove_dir_all(&b_scratch);
    let _ = std::fs::remove_dir_all(&a_out);
    let _ = std::fs::remove_dir_all(&b_out);
}

/// A policy whose readable root is elsewhere refuses the default `grep`/`find`
/// walk root rather than walking an unchecked cwd.
#[tokio::test]
async fn default_walk_roots_are_resolved_through_the_read_guard() {
    use crate::{
        FindTool,
        GrepTool,
        Tool,
        ToolContext,
    };
    let cwd = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("a.txt"), "needle\n").unwrap();
    let mut ctx = ToolContext::new(cwd.path());
    let mut policy = SandboxPolicy::unconfined();
    policy.mode = SandboxMode::Jail;
    policy.readable_roots = vec![crate::canonicalize_nearest(outside.path())];
    ctx.sandbox = std::sync::Arc::new(policy);
    let err = GrepTool
        .execute(serde_json::json!({"pattern": "needle"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("sandbox: refusing to read"), "{err}");
    let err = FindTool
        .execute(serde_json::json!({"pattern": "*.txt"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("sandbox: refusing to read"), "{err}");
    let err = FindTool
        .execute(
            serde_json::json!({"pattern": "*.txt", "path": cwd.path().to_str().unwrap()}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("sandbox: refusing to read"), "{err}");
}
