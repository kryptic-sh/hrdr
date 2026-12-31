//! Jail Part B: cwd policy rebuild, isolated jail dirs, memory off in jail, and
//! the persisted `jailed` flag.

use super::*;

/// `set_cwd` rebuilds the sandbox policy for every mode, and the handle keeps
/// its lock-free copy in step.
#[tokio::test]
async fn set_cwd_rebuilds_the_sandbox_policy_for_every_mode() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    for mode in [
        hrdr_tools::SandboxMode::Write,
        hrdr_tools::SandboxMode::Read,
        hrdr_tools::SandboxMode::Jail,
    ] {
        let agent = Agent::new(AgentConfig {
            cwd: first.clone(),
            sandbox: mode,
            ..Default::default()
        })
        .unwrap();
        let handle = crate::AgentHandle::new(agent);
        let before = handle.sandbox_policy();
        assert!(
            before.readable_roots.iter().any(|r| r.ends_with("first")),
            "mode {mode:?}: readable root starts at first"
        );
        let mut guard = handle.lock().await;
        guard.set_cwd(second.clone());
        drop(guard);
        let after = handle.sandbox_policy();
        assert!(
            after.readable_roots.iter().any(|r| r.ends_with("second")),
            "mode {mode:?}: readable root moved to second: {:?}",
            after.readable_roots
        );
        assert!(
            !after.readable_roots.iter().any(|r| r.ends_with("first")),
            "mode {mode:?}: old cwd dropped"
        );
        if mode == hrdr_tools::SandboxMode::Write {
            assert!(
                after.writable_roots.iter().any(|r| r.ends_with("second")),
                "write mode writable root moved"
            );
        }
    }
}

/// Remove a symlink that points at a directory: Windows needs
/// `remove_dir` for directory symlinks, Unix `remove_file`.
fn remove_dir_symlink(path: &std::path::Path) {
    #[cfg(windows)]
    std::fs::remove_dir(path).unwrap();
    #[cfg(not(windows))]
    std::fs::remove_file(path).unwrap();
}

/// A symlinked cwd swapped after `Agent::new`/`set_cwd` resolved it keeps
/// project skill discovery and the sandbox skill-root grant on
/// `ctx.resolved_cwd`, not on the link's new target.
#[test]
fn a_swapped_cwd_link_keeps_skills_on_the_resolved_cwd() {
    let work = tempfile::tempdir().unwrap();
    let real = work.path().join("real");
    let swapped = work.path().join("swapped");
    for (root, name) in [
        (&real, "gap2b-real-skill"),
        (&swapped, "gap2b-swapped-skill"),
    ] {
        let bundle = root.join(".hrdr").join("skills").join(name);
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(
            bundle.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} bundle\n---\nbody\n"),
        )
        .unwrap();
    }
    let link = work.path().join("link");
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let real_canonical = hrdr_tools::canonicalize_nearest(&real);
    let swapped_canonical = hrdr_tools::canonicalize_nearest(&swapped);
    let skill_names = |agent: &Agent| -> Vec<String> {
        agent
            .skills
            .lock()
            .unwrap()
            .skills
            .iter()
            .map(|s| s.name.clone())
            .collect()
    };

    let mut agent = Agent::new(AgentConfig {
        cwd: link.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(agent.ctx.resolved_cwd, real_canonical);
    assert!(
        skill_names(&agent).contains(&"gap2b-real-skill".to_string()),
        "the constructor discovers the link target's skill"
    );

    // Swap the link after the agent resolved it.
    remove_dir_symlink(&link);
    if !hrdr_test_support::symlink_or_skip(&swapped, &link) {
        return;
    }
    assert_eq!(hrdr_tools::canonicalize_nearest(&link), swapped_canonical);

    agent.clear();
    let names = skill_names(&agent);
    assert!(
        names.contains(&"gap2b-real-skill".to_string()),
        "refresh_system discovers project skills from ctx.resolved_cwd: {names:?}"
    );
    assert!(
        !names.contains(&"gap2b-swapped-skill".to_string()),
        "the swapped link target contributes no skill: {names:?}"
    );

    // `set_cwd` rebuilds the policy from the same single resolution and grants
    // the canonical skill root under it.
    remove_dir_symlink(&link);
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    agent.set_cwd(link.clone());
    assert_eq!(agent.ctx.resolved_cwd, real_canonical);
    let skill_root = real_canonical.join(".hrdr").join("skills");
    assert!(
        agent.ctx.sandbox.readable_roots.contains(&real_canonical),
        "the rebuilt policy roots reads at the canonical cwd: {:?}",
        agent.ctx.sandbox.readable_roots
    );
    assert!(
        agent
            .ctx
            .sandbox
            .readable_roots
            .iter()
            .any(|r| skill_root.starts_with(r)),
        "the canonical skill root is readable: {:?}",
        agent.ctx.sandbox.readable_roots
    );
    assert_eq!(
        agent.ctx.sandbox.writable_roots.first(),
        Some(&real_canonical),
        "the rebuilt policy roots at the resolved cwd"
    );

    // Swapping after `set_cwd` leaves both the grant and the discovery on it.
    remove_dir_symlink(&link);
    if !hrdr_test_support::symlink_or_skip(&swapped, &link) {
        return;
    }
    agent.clear();
    let names = skill_names(&agent);
    assert!(names.contains(&"gap2b-real-skill".to_string()), "{names:?}");
    assert!(
        !names.contains(&"gap2b-swapped-skill".to_string()),
        "{names:?}"
    );
    assert!(
        agent
            .ctx
            .sandbox
            .readable_roots
            .iter()
            .any(|r| skill_root.starts_with(r)),
        "the policy keeps the canonical skill root after the swap"
    );
}

/// A jailed agent uses isolated scratch/output dirs as its readable roots, and
/// writes no memory index, no memory probe and holds no memory tool.
#[test]
fn jail_isolates_dirs_and_turns_memory_off() {
    let dir = tempfile::tempdir().unwrap();
    let mem = dir.path().join("memory");
    let proj = mem.join("project");
    let glob = mem.join("global");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&glob).unwrap();
    std::fs::write(proj.join("MEMORY.md"), "- JAIL-MEMORY-MARKER\n").unwrap();
    std::fs::write(glob.join("MEMORY.md"), "- JAIL-MEMORY-MARKER\n").unwrap();
    let cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Jail,
        memory: true,
        memory_roots: Some((proj.clone(), glob.clone())),
        ..Default::default()
    };
    let jailed = Agent::new(cfg).unwrap();
    let prompt = jailed.system_prompt().unwrap_or_default();
    assert!(!prompt.contains("JAIL-MEMORY-MARKER"), "{prompt}");
    assert!(jailed.ctx.memory_project.is_none());
    assert!(jailed.ctx.memory_global.is_none());
    let names: Vec<String> = jailed.tools().into_iter().map(|(n, _)| n).collect();
    assert!(!names.iter().any(|n| n.starts_with("memory")), "{names:?}");
    let out = jailed.ctx.output_dir();
    let scratch = jailed.ctx.scratch_dir();
    assert_ne!(
        out,
        hrdr_tools::tool_output_dir(),
        "not the process output dir"
    );
    assert_ne!(
        scratch,
        hrdr_tools::session_scratch_dir().to_path_buf(),
        "not the process scratch dir"
    );
    assert!(
        jailed
            .ctx
            .sandbox
            .readable_roots
            .contains(&hrdr_tools::canonicalize_nearest(&out)),
        "its isolated output dir is a readable root"
    );
    assert!(
        !std::fs::read_dir(&proj)
            .unwrap()
            .flatten()
            .any(|e| e.file_name() == ".hrdr-mtime-probe"),
        "no mtime probe is written into the memory folder"
    );
    assert!(
        !std::fs::read_dir(&glob)
            .unwrap()
            .flatten()
            .any(|e| e.file_name() == ".hrdr-mtime-probe")
    );
}

/// Older session files without `jailed` read as `false`; a jailed session
/// round-trips the flag.
#[test]
fn session_jailed_flag_defaults_false_and_round_trips() {
    let old: crate::SessionState = serde_json::from_value(serde_json::json!({
        "model": "local://model",
        "cwd": "/tmp/x"
    }))
    .unwrap();
    assert!(
        !old.jailed,
        "pre-existing session files default to not jailed"
    );
    let state = crate::SessionState {
        jailed: true,
        ..Default::default()
    };
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(value["jailed"], serde_json::Value::Bool(true));
    let back: crate::SessionState = serde_json::from_value(value).unwrap();
    assert!(back.jailed);
}

/// Turn-time relevance recall is suppressed in jail even when the recall path
/// itself is enabled: the deliver-time guard, not only `Agent::new`, keeps a
/// jailed turn from reading memory.
#[tokio::test]
async fn turn_time_memory_recall_is_suppressed_in_jail() {
    let dir = tempfile::tempdir().unwrap();
    let mem = dir.path().join("memory");
    let proj = mem.join("project");
    let glob = mem.join("global");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&glob).unwrap();
    std::fs::write(
        proj.join("deploy.md"),
        "---\nname: deploy\ndescription: how to deploy the widget service\ntype: project\n---\n\
         JAIL-RECALL-MARKER: run ./deploy.sh --prod after tagging.\n",
    )
    .unwrap();
    let typed = "how do I deploy the widget service?";

    // Control: the same fixture and query recall the body outside jail.
    let mut open = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        memory: true,
        memory_roots: Some((proj.clone(), glob.clone())),
        ..Default::default()
    })
    .unwrap();
    open.deliver_user_message(
        crate::Envelope::user(crate::Steer::plain(typed)),
        /*opening*/ true,
        &mut |_| {},
    )
    .await
    .unwrap();
    let open_content = open.messages().last().unwrap().content.clone().unwrap();
    assert!(
        open_content.contains("JAIL-RECALL-MARKER"),
        "outside jail the fixture recalls: {open_content}"
    );

    let mut jailed = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Jail,
        memory: true,
        memory_roots: Some((proj.clone(), glob.clone())),
        ..Default::default()
    })
    .unwrap();
    // Force the recall inputs `Agent::new` deliberately withholds in jail, so
    // the deliver-time jail check is the thing under test.
    jailed.memory_enabled = true;
    jailed.ctx.memory_project = Some(proj);
    jailed.ctx.memory_global = Some(glob);
    jailed
        .deliver_user_message(
            crate::Envelope::user(crate::Steer::plain(typed)),
            /*opening*/ true,
            &mut |_| {},
        )
        .await
        .unwrap();
    let jailed_content = jailed.messages().last().unwrap().content.clone().unwrap();
    assert!(
        jailed_content.ends_with(typed),
        "jailed opening turn carries only the typed text: {jailed_content}"
    );
    assert!(
        !jailed_content.contains("[relevant memory]"),
        "{jailed_content}"
    );
    assert!(
        !jailed_content.contains("JAIL-RECALL-MARKER"),
        "{jailed_content}"
    );
}
