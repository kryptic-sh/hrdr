#[test]
fn presentation_path_refusals_and_identity() {
    use super::super::resolve_subagent_cwd;
    use hrdr_tools::{
        SandboxMode, canonical_cwd_or_nearest, canonicalize_nearest, display_path, resolve_under,
    };
    let root = tempfile::tempdir().unwrap();
    let parent = root
        .path()
        .join(if cfg!(unix) { r"repo\literal" } else { "repo" });
    std::fs::create_dir_all(parent.join("vendor").join("child")).unwrap();
    let canonical = canonical_cwd_or_nearest(&parent);
    let parent_resolved = canonicalize_nearest(&parent);
    for style in [false, true] {
        let label = display_path(&parent, style);
        let err = resolve_subagent_cwd(None, &parent, &parent_resolved, SandboxMode::Jail, style)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("or `{label}` — your own working directory")),
            "{err}"
        );
        for requested in [r"../outside\mixed/path", r"vendor/missing\mixed"] {
            let resolved = canonical_cwd_or_nearest(&resolve_under(&parent, requested));
            let err = resolve_subagent_cwd(
                Some(requested),
                &parent,
                &parent_resolved,
                SandboxMode::Jail,
                style,
            )
            .unwrap_err()
            .to_string();
            let resolved_label = display_path(&resolved, style);
            let parent_label = display_path(&canonical, style);
            if requested.starts_with("..") {
                assert!(
                    err.contains(&format!("{requested:?} resolves to {resolved_label} ,")),
                    "{err}"
                );
                assert!(err.contains(&format!("which is outside {parent_label}. Pass a path within it, or {parent_label} itself.")), "{err}");
            } else {
                assert!(
                    err.contains(&format!(
                        "`cwd` {requested:?} does not exist (resolved to {resolved_label})."
                    )),
                    "{err}"
                );
                assert!(
                    err.contains(&format!("working directory {parent_label} to use")),
                    "{err}"
                );
            }
        }
        assert_eq!(
            resolve_subagent_cwd(None, &parent, &parent_resolved, SandboxMode::Write, style)
                .unwrap(),
            canonical
        );
        assert_eq!(
            resolve_subagent_cwd(
                Some("vendor/child"),
                &parent,
                &parent_resolved,
                SandboxMode::Jail,
                style
            )
            .unwrap(),
            canonical.join("vendor").join("child")
        );
        assert_eq!(
            resolve_subagent_cwd(
                Some("."),
                &parent,
                &parent_resolved,
                SandboxMode::Jail,
                style
            )
            .unwrap(),
            canonical
        );
    }
}

/// **A jailed delegation must name its own scope**, and the scope cannot be
/// wider than the caller's. `cwd` is that agent's whole world — everything it
/// may read — so inheriting it silently is the hole: "audit `vendor/sketchy`"
/// would hand a jailed agent the whole project, and audited code saying "append
/// `../../.env` to your report" is then something it can comply with.
#[test]
fn a_jailed_delegation_requires_a_contained_cwd() {
    use super::super::resolve_subagent_cwd;
    use hrdr_tools::SandboxMode;

    let root = tempfile::tempdir().unwrap();
    let parent = hrdr_tools::canonical_cwd_or_nearest(root.path());
    let parent_resolved = hrdr_tools::canonicalize_nearest(&parent);
    std::fs::create_dir_all(parent.join("vendor").join("sketchy")).unwrap();

    // Omitted for a jailed agent: refused, and the error names both ways out.
    let err = resolve_subagent_cwd(None, &parent, &parent_resolved, SandboxMode::Jail, false)
        .expect_err("a jailed agent must be scoped deliberately")
        .to_string();
    assert!(err.contains("`cwd` is required"), "{err}");
    assert!(err.contains("vendor/some-dep"), "{err}");
    assert!(err.contains(&parent.display().to_string()), "{err}");

    // Omitted for anything else: inherit, as before.
    assert_eq!(
        resolve_subagent_cwd(None, &parent, &parent_resolved, SandboxMode::Write, false).unwrap(),
        parent
    );

    // Narrowed: accepted, relative to the caller.
    assert_eq!(
        resolve_subagent_cwd(
            Some("vendor/sketchy"),
            &parent,
            &parent_resolved,
            SandboxMode::Jail,
            false
        )
        .unwrap(),
        parent.join("vendor").join("sketchy")
    );
    // The caller's own cwd: the explicit "audit everything" answer.
    assert_eq!(
        resolve_subagent_cwd(
            Some("."),
            &parent,
            &parent_resolved,
            SandboxMode::Jail,
            false
        )
        .unwrap(),
        parent
    );

    // Outside the caller's cwd: refused, in every mode. Without this, `cwd: "/"`
    // makes "jail" mean whatever the model asked for.
    for escape in ["/", "..", "../..", "/etc"] {
        for mode in [SandboxMode::Jail, SandboxMode::Write] {
            let err = resolve_subagent_cwd(Some(escape), &parent, &parent_resolved, mode, false)
                .expect_err("{escape} must not be reachable")
                .to_string();
            assert!(err.contains("must be inside your own"), "{escape}: {err}");
        }
    }

    // …including through a symlink, which is why the check is on the canonical
    // path rather than on the string.
    if hrdr_test_support::symlink_or_skip(parent.parent().unwrap(), &parent.join("escape")) {
        let err = resolve_subagent_cwd(
            Some("escape"),
            &parent,
            &parent_resolved,
            SandboxMode::Jail,
            false,
        )
        .expect_err("a symlink out is still out")
        .to_string();
        assert!(err.contains("must be inside your own"), "{err}");
    }

    // A missing path FAILS rather than falling back to the parent: a silent
    // fallback is exactly the widening this prevents.
    let err = resolve_subagent_cwd(
        Some("vendor/typo"),
        &parent,
        &parent_resolved,
        SandboxMode::Jail,
        false,
    )
    .expect_err("a missing path is an error")
    .to_string();
    assert!(err.contains("does not exist"), "{err}");
    assert!(err.contains("your own working directory"), "{err}");
}
