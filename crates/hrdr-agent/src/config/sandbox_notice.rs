//! The notice explaining a sandbox mode that is not the one the user asked for.

use hrdr_tools::SandboxMode;

/// Explain how this agent's effective sandbox mode came about, or return `None`
/// when the effective mode is what was asked for and nothing was displaced.
///
/// `session` is the session's mode ([`AgentConfig::session_sandbox`]), including
/// a command-line sandbox flag when one was given; `declared` is the profile's
/// own declared mode; `chosen` is the mode selected between them
/// (`AgentConfig::sandbox` after `--agent` and
/// [`session_sandbox_after_profile`](super::session_sandbox_after_profile)); and
/// `effective` is what [`effective_sandbox`](super::effective_sandbox)
/// resolved from `chosen` and `read_only`. `delegated` says the agent is a
/// delegated sub-agent, which has no command-line flags.
///
/// Each step that changed the outcome is named, and nothing else: which of the
/// session and the declaration was chosen, then either the write floor raising a
/// write-capable agent's `read` to `write` (naming how to get a read-only agent,
/// except for a delegated agent that declared nothing — it has no command-line
/// flags and no profile to edit, so no route is named) or a read-only agent
/// lowering `write` to `read` when a mode was declared. The text always names
/// the effective mode. A read-only agent's ordinary `write`-to-`read` derivation
/// with no declaration is the default and prints nothing; `jail` never changes
/// effective mode, so it never produces a floor notice. When `jail` is kept over
/// a profile's declaration, the notice names the command-line flag that replaces
/// it.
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
            let mut clause =
                format!("it declares `{declared}`, but the session's `{session}` was kept");
            if session == SandboxMode::Jail && declared != SandboxMode::Jail && !delegated {
                let flag = match declared {
                    SandboxMode::None => "`--no-sandbox` (or `--yolo`)",
                    SandboxMode::Write => "`--sandbox write`",
                    SandboxMode::Read => "`--sandbox read`",
                    SandboxMode::Jail => "",
                };
                clause.push_str(&format!(" — pass {flag} to replace it"));
            }
            clauses.push(clause);
        } else {
            clauses.push(format!(
                "it declares `{declared}` against the session's `{session}`, but runs under `{chosen}`"
            ));
        }
    }
    if effective != chosen {
        if !read_only && chosen == SandboxMode::Read && effective == SandboxMode::Write {
            let how = match (declared.is_some(), delegated) {
                (true, false) => Some(
                    "set `read_only: true` on the profile, or use `--sandbox read` with a \
                     read-only agent such as `--agent explorer`"
                        .to_string(),
                ),
                (false, false) => Some(
                    "use `--sandbox read` with a read-only agent such as `--agent explorer`"
                        .to_string(),
                ),
                (true, true) => Some("set `read_only: true` on the profile".to_string()),
                (false, true) => None,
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
            let baseline = flag.unwrap_or(session);
            base.sandbox = baseline;
            base.session_sandbox = baseline;
            let profile = crate::builtin_subagent_profiles()
                .into_iter()
                .find(|p| p.name == agent)
                .expect("named a built-in profile");
            let mut cfg = crate::config_for_agent_profile(&base, &profile)
                .expect("a built-in profile applies");
            cfg.sandbox = crate::config::session_sandbox_after_profile(
                baseline,
                cfg.declared_sandbox,
                flag.is_some(),
            );
            effective_sandbox(cfg.sandbox, cfg.read_only)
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
                            let chosen = if delegated {
                                declared.unwrap_or(session)
                            } else {
                                crate::config::session_sandbox_after_profile(
                                    session, declared, flag_given,
                                )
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
                            let held_over_jail = !delegated
                                && chosen == session
                                && session == SandboxMode::Jail
                                && declared.is_some_and(|d| d != SandboxMode::Jail);
                            assert_eq!(
                                notice.contains("to replace it"),
                                held_over_jail,
                                "{row}: the flag that replaces jail is named only when jail held: {notice}"
                            );
                            if held_over_jail {
                                let flag = match declared {
                                    Some(SandboxMode::None) => "--no-sandbox",
                                    Some(SandboxMode::Write) => "--sandbox write",
                                    Some(SandboxMode::Read) => "--sandbox read",
                                    _ => "",
                                };
                                assert!(notice.contains(flag), "{row}: names {flag}: {notice}");
                            }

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
                                && chosen == SandboxMode::Read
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
                            assert!(
                                !notice.contains("prisoner"),
                                "{row}: jail never points at another profile: {notice}"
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
                                    for expected in ["--sandbox read", "--agent explorer"] {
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
                                        route(session, Some(SandboxMode::Read), "explorer"),
                                        SandboxMode::Read,
                                        "{row}: --sandbox read with --agent explorer is read"
                                    );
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
