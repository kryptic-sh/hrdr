//! The notice explaining a sandbox mode that is not the one the user asked for.

use hrdr_tools::SandboxMode;

/// Explain how this agent's effective sandbox mode came about, or return `None`
/// when the effective mode is what was asked for and nothing was displaced.
///
/// `session` is the session's mode ([`AgentConfig::session_sandbox`]), including
/// a command-line sandbox flag when one was given; `declared` is the profile's
/// own declared mode; `chosen` is the mode selected between them
/// (`AgentConfig::sandbox` after `--agent` and the flag/declaration merge); and
/// `effective` is what [`effective_sandbox`](super::effective_sandbox)
/// resolved from `chosen` and `read_only`. `delegated` says the agent is a
/// delegated sub-agent, which has no command-line flags.
///
/// Each step that changed the outcome is named, and nothing else: which of the
/// session and the declaration was chosen, then either the write floor raising
/// `read`/`jail` to `write` for a write-capable agent (naming how to get a
/// read-only agent, except for a delegated agent that declared nothing — it has
/// no command-line flags and no profile to edit, so no route is named) or a
/// read-only agent lowering `write` to `read` when a mode was declared. The
/// text always names the effective mode. A read-only agent's ordinary
/// `write`-to-`read` derivation with no declaration is the default and prints
/// nothing.
pub(crate) fn sandbox_notice(
    session: SandboxMode,
    declared: Option<SandboxMode>,
    chosen: SandboxMode,
    read_only: bool,
    delegated: bool,
    effective: SandboxMode,
) -> Option<String> {
    let declared_differs = declared.filter(|&declared| declared != session);
    let lowered_by_read_only =
        read_only && chosen == SandboxMode::Write && effective == SandboxMode::Read;
    if declared.is_none() && lowered_by_read_only {
        return None;
    }
    if declared_differs.is_none() && effective == chosen {
        return None;
    }

    let mut clauses: Vec<String> = Vec::new();
    if let Some(declared) = declared_differs {
        if chosen == declared {
            clauses.push(format!(
                "it declares `{declared}`, overriding the session's `{session}`"
            ));
        } else if chosen == session {
            clauses.push(format!(
                "it declares `{declared}`, but the session's `{session}` was kept"
            ));
        } else {
            clauses.push(format!(
                "it declares `{declared}` against the session's `{session}`, but runs under `{chosen}`"
            ));
        }
    }
    if effective != chosen {
        if !read_only
            && matches!(chosen, SandboxMode::Read | SandboxMode::Jail)
            && effective == SandboxMode::Write
        {
            let how = match (chosen, declared.is_some(), delegated) {
                (SandboxMode::Jail, true, false) => Some(
                    "set `read_only: true` on the profile, or use `--sandbox jail` with a \
                     read-only agent such as `--agent explore`, or `--agent prisoner`"
                        .to_string(),
                ),
                (SandboxMode::Jail, false, false) => Some(
                    "use `--sandbox jail` with a read-only agent such as `--agent explore`, or \
                     `--agent prisoner`"
                        .to_string(),
                ),
                (SandboxMode::Read, true, false) => Some(
                    "set `read_only: true` on the profile, or use `--sandbox read` with a \
                     read-only agent such as `--agent explore`"
                        .to_string(),
                ),
                (SandboxMode::Read, false, false) => Some(
                    "use `--sandbox read` with a read-only agent such as `--agent explore`"
                        .to_string(),
                ),
                (_, true, true) => Some("set `read_only: true` on the profile".to_string()),
                (_, false, true) => None,
                _ => unreachable!("the guard limits chosen to `read` or `jail`"),
            };
            match how {
                Some(how) => clauses.push(format!(
                    "`{chosen}` needs a read-only agent — a write-capable agent floors at \
                     `write`; to get it, {how}"
                )),
                None => clauses.push(format!(
                    "`{chosen}` needs a read-only agent — a write-capable agent floors at `write`"
                )),
            }
        } else if read_only && chosen == SandboxMode::Write && effective == SandboxMode::Read {
            clauses.push(format!(
                "it is read-only (`read_only: true`), which lowers `{chosen}` to `{effective}`"
            ));
        } else {
            clauses.push(format!(
                "`{chosen}` resolves to `{effective}` for this agent"
            ));
        }
    }
    Some(format!(
        "sandbox: this agent runs under `{effective}` — {}.",
        clauses.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::effective_sandbox;

    /// Every session mode × declared mode (and no declaration) × read_only ×
    /// whether the session mode came from a flag × delegated. The notice names
    /// the effective mode, blames only a step that applied, is absent when the
    /// effective mode is what was asked for and nothing was displaced or when
    /// no mode was declared and only a read-only agent's `write` became `read`,
    /// and every route its advice names resolves to the mode it claims for that
    /// row's session.
    #[test]
    fn the_sandbox_notice_table_names_the_effective_mode_and_only_applied_causes() {
        let modes = [
            SandboxMode::None,
            SandboxMode::Write,
            SandboxMode::Read,
            SandboxMode::Jail,
        ];
        // Resolve a route the advice names from a row's own session mode: apply
        // `--sandbox <flag>` (it sets the session mode), then `--agent
        // <profile>` (`config_for_agent_profile`), then the flag/declaration
        // merge `main.rs` applies.
        let route = |session: SandboxMode, flag: Option<SandboxMode>, agent: &str| -> SandboxMode {
            let mut base = crate::AgentConfig::default();
            base.sandbox = flag.unwrap_or(session);
            base.session_sandbox = base.sandbox;
            let profile = crate::builtin_subagent_profiles()
                .into_iter()
                .find(|p| p.name == agent)
                .expect("named a built-in profile");
            let cfg = crate::config_for_agent_profile(&base, &profile)
                .expect("a built-in profile applies");
            let chosen = match (flag, cfg.declared_sandbox) {
                (Some(flag), Some(declared)) => flag.more_confined(declared),
                _ => cfg.sandbox,
            };
            effective_sandbox(chosen, cfg.read_only)
        };
        for delegated in [false, true] {
            for session in modes {
                for declared in [
                    None,
                    Some(SandboxMode::None),
                    Some(SandboxMode::Write),
                    Some(SandboxMode::Read),
                    Some(SandboxMode::Jail),
                ] {
                    for read_only in [false, true] {
                        for flag_given in [false, true] {
                            // A delegated sub-agent has no command-line sandbox flag.
                            if delegated && flag_given {
                                continue;
                            }
                            let chosen = match (flag_given, declared) {
                                (true, Some(declared)) => session.more_confined(declared),
                                (true, None) => session,
                                (false, Some(declared)) => declared,
                                (false, None) => session,
                            };
                            let effective = effective_sandbox(chosen, read_only);
                            let notice = sandbox_notice(
                                session, declared, chosen, read_only, delegated, effective,
                            );
                            let row = format!(
                                "delegated={delegated} session={session:?} \
                                 declared={declared:?} chosen={chosen:?} \
                                 read_only={read_only} flag={flag_given} \
                                 effective={effective:?}"
                            );

                            let displaced = declared.is_some_and(|declared| declared != session);
                            let changed = effective != chosen;
                            let lowered_by_read_only = read_only
                                && chosen == SandboxMode::Write
                                && effective == SandboxMode::Read;
                            let expected_absent = (!displaced && !changed)
                                || (declared.is_none() && lowered_by_read_only);
                            assert_eq!(
                                notice.is_none(),
                                expected_absent,
                                "{row}: notice={notice:?}"
                            );
                            let Some(notice) = notice else {
                                continue;
                            };
                            assert!(
                                notice.starts_with(&format!(
                                    "sandbox: this agent runs under `{effective}`"
                                )),
                                "{row}: the effective mode is named: {notice}"
                            );
                            assert_eq!(
                                notice.contains("it declares `"),
                                displaced,
                                "{row}: a declaration is mentioned only when it applied: {notice}"
                            );
                            assert!(
                                !notice.contains("more confined")
                                    && !notice
                                        .contains("containment is part of what this agent is"),
                                "{row}: no non-step rationale: {notice}"
                            );

                            if let Some(declared) = declared.filter(|&declared| declared != session)
                            {
                                if chosen == declared {
                                    assert!(
                                        notice.contains(&format!(
                                            "it declares `{declared}`, overriding the session's `{session}`"
                                        )),
                                        "{row}: the declaration that was chosen is named: {notice}"
                                    );
                                    assert!(!notice.contains("was kept"), "{row}: {notice}");
                                } else {
                                    assert_eq!(chosen, session, "{row}: one side was chosen");
                                    assert!(
                                        notice.contains(&format!(
                                            "it declares `{declared}`, but the session's `{session}` was kept"
                                        )),
                                        "{row}: the session that was kept is named: {notice}"
                                    );
                                    assert!(!notice.contains("overriding"), "{row}: {notice}");
                                }
                            }

                            let floor = !read_only
                                && matches!(chosen, SandboxMode::Read | SandboxMode::Jail)
                                && effective == SandboxMode::Write;
                            assert_eq!(
                                notice.contains("needs a read-only agent"),
                                floor,
                                "{row}: the write floor is named only when it raised the mode: {notice}"
                            );
                            assert_eq!(
                                notice.contains("floors at `write`"),
                                floor,
                                "{row}: the write-capable floor is named only when it applied: {notice}"
                            );
                            if floor {
                                assert!(!notice.contains("more confined"), "{row}: {notice}");
                                let profile_route = notice.contains("on the profile");
                                assert_eq!(
                                    profile_route,
                                    declared.is_some(),
                                    "{row}: the profile is named only when a mode was declared: {notice}"
                                );
                                if profile_route {
                                    assert_eq!(
                                        effective_sandbox(chosen, true),
                                        chosen,
                                        "{row}: `read_only: true` on the profile yields the requested mode"
                                    );
                                }
                                if delegated {
                                    assert!(
                                        !notice.contains("--agent")
                                            && !notice.contains("--sandbox"),
                                        "{row}: no command-line flags for a delegated agent: {notice}"
                                    );
                                    if declared.is_none() {
                                        assert!(
                                            !notice.contains("to get it"),
                                            "{row}: no unusable route is named: {notice}"
                                        );
                                    }
                                } else {
                                    match chosen {
                                        SandboxMode::Jail => {
                                            for expected in [
                                                "--sandbox jail",
                                                "--agent explore",
                                                "--agent prisoner",
                                            ] {
                                                assert!(
                                                    notice.contains(expected),
                                                    "{row}: jail advice should name {expected:?}: {notice}"
                                                );
                                            }
                                            assert!(
                                                !notice.contains("alone gives `read`"),
                                                "{row}: jail advice must not claim `--agent explore` alone gives `read`: {notice}"
                                            );
                                            // The routes the text names, applied to this
                                            // row's own session mode: `--sandbox jail` with
                                            // `--agent explore`, and `--agent prisoner`
                                            // (which declares `jail`).
                                            assert_eq!(
                                                route(session, Some(SandboxMode::Jail), "explore"),
                                                SandboxMode::Jail,
                                                "{row}: --sandbox jail with --agent explore is jail"
                                            );
                                            assert_eq!(
                                                route(session, None, "prisoner"),
                                                SandboxMode::Jail,
                                                "{row}: --agent prisoner is jail"
                                            );
                                        }
                                        SandboxMode::Read => {
                                            for expected in ["--sandbox read", "--agent explore"] {
                                                assert!(
                                                    notice.contains(expected),
                                                    "{row}: read advice should name {expected:?}: {notice}"
                                                );
                                            }
                                            assert!(
                                                !notice.contains("--sandbox jail")
                                                    && !notice.contains("--agent prisoner")
                                                    && !notice.contains("alone gives `read`"),
                                                "{row}: read advice names only routes that give read: {notice}"
                                            );
                                            assert_eq!(
                                                route(session, Some(SandboxMode::Read), "explore"),
                                                SandboxMode::Read,
                                                "{row}: --sandbox read with --agent explore is read"
                                            );
                                        }
                                        other => panic!(
                                            "{row}: unexpected floor mode {other:?}: {notice}"
                                        ),
                                    }
                                }
                            } else {
                                assert!(!notice.contains("--agent "), "{row}: {notice}");
                                assert!(
                                    !notice.contains("on the profile"),
                                    "{row}: no profile advice outside the floor: {notice}"
                                );
                            }

                            let lowered = read_only
                                && chosen == SandboxMode::Write
                                && effective == SandboxMode::Read;
                            assert_eq!(
                                notice.contains("which lowers `write` to `read`"),
                                lowered,
                                "{row}: the read-only lowering is named only when it applied: {notice}"
                            );
                            if lowered {
                                assert!(notice.contains("`read_only: true`"), "{row}: {notice}");
                            }
                        }
                    }
                }
            }
        }
    }
}
