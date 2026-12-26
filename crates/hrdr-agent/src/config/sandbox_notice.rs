//! The notice explaining a sandbox mode that is not the one the user asked for.

use hrdr_tools::SandboxMode;

/// Explain how this agent's effective sandbox mode came about, or return `None`
/// when the effective mode is what was asked for and nothing was displaced.
///
/// `session` is the session baseline ([`AgentConfig::session_sandbox`]): the
/// command-line sandbox flag when `flag_given`, otherwise the session's
/// config/environment mode (or a delegated child's inherited baseline).
/// `declared` is the profile's own declared mode; `chosen` is the mode selected
/// (`AgentConfig::sandbox` after `config_for_agent_profile`); `flag_given` says
/// a command-line sandbox flag is in force (`AgentConfig::sandbox_flag`);
/// `effective` is what [`effective_sandbox`](super::effective_sandbox) resolved
/// from `chosen` and `read_only`. `delegated` says the agent is a delegated
/// sub-agent: it never gets command-line advice.
///
/// Each step that changed the outcome is named, and nothing else: which of the
/// session/flag and the declaration was chosen (the built-in `prisoner`'s `jail`
/// is chosen over a flag), then either the write floor raising a write-capable
/// agent's `read` to `write` (naming how to get a read-only agent, except for a
/// delegated agent that declared nothing — no profile of its own to edit and no
/// command-line flags to pass) or a read-only agent lowering `write` to `read`
/// when a mode was declared.
/// The text always names the effective mode. A read-only agent's ordinary
/// `write`-to-`read` derivation with no declaration is the default and prints
/// nothing; `jail` never changes effective mode, so it never produces a floor
/// notice. When config/environment `jail` is kept over a profile's declaration
/// without a flag, the notice names the command-line flag that replaces it
/// (for the main agent only).
pub(crate) fn sandbox_notice(
    session: SandboxMode,
    declared: Option<SandboxMode>,
    chosen: SandboxMode,
    read_only: bool,
    delegated: bool,
    effective: SandboxMode,
    flag_given: bool,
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
            if flag_given {
                clauses.push(format!(
                    "it declares `{declared}`, overriding the command-line sandbox flag's `{session}`"
                ));
            } else {
                clauses.push(format!(
                    "it declares `{declared}`, overriding the session's `{session}`"
                ));
            }
        } else if chosen == session {
            if flag_given {
                clauses.push(format!(
                    "it declares `{declared}`, but the command-line sandbox flag sets `{session}`"
                ));
            } else {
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
            }
        } else {
            clauses.push(format!(
                "it declares `{declared}` against the session's `{session}`, but runs under `{chosen}`"
            ));
        }
    }
    if effective != chosen {
        if !read_only && chosen == SandboxMode::Read && effective == SandboxMode::Write {
            let how = match (declared.is_some(), delegated, flag_given) {
                (true, true, _) => Some("set `read_only: true` on the profile".to_string()),
                (false, true, _) => None,
                (true, false, true) => Some(
                    "set `read_only: true` on the profile, or combine `--sandbox read` with a \
                     read-only agent such as `--agent explorer`"
                        .to_string(),
                ),
                (false, false, true) => Some(
                    "combine `--sandbox read` with a read-only agent such as `--agent explorer`"
                        .to_string(),
                ),
                (true, false, false) => Some(
                    "set `read_only: true` on the profile, or use `--sandbox read` with a \
                     read-only agent such as `--agent explorer`"
                        .to_string(),
                ),
                (false, false, false) => Some(
                    "use `--sandbox read` with a read-only agent such as `--agent explorer`"
                        .to_string(),
                ),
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
            let why = if declared == Some(SandboxMode::Jail) {
                "because it declares `jail`"
            } else {
                "(`read_only: true`)"
            };
            clauses.push(format!(
                "it is read-only {why}, which lowers `{chosen}` to `{effective}`"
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

    /// Every session mode × flag (or none) × declared mode × read_only ×
    /// delegated × built-in `prisoner`. Modes are resolved by the real
    /// `config_for_agent_profile`, and the notice names the effective mode,
    /// blames only a step that applied, is absent when the effective mode is
    /// what was chosen and nothing was displaced (or a read-only agent's
    /// ordinary `write`-to-`read` with no declaration), never gives CLI advice
    /// to a delegated agent, and every route its advice names resolves to the
    /// mode it claims.
    #[test]
    fn the_sandbox_notice_table_names_the_effective_mode_and_only_applied_causes() {
        let modes = [
            SandboxMode::None,
            SandboxMode::Write,
            SandboxMode::Read,
            SandboxMode::Jail,
        ];
        let route = |session: SandboxMode, flag: Option<SandboxMode>, agent: &str| -> SandboxMode {
            let base = crate::AgentConfig {
                sandbox: flag.unwrap_or(session),
                sandbox_flag: flag,
                ..Default::default()
            };
            let profile = crate::builtin_subagent_profiles()
                .into_iter()
                .find(|p| p.name == agent)
                .expect("named a built-in profile");
            let cfg = crate::config_for_agent_profile(&base, &profile)
                .expect("a built-in profile applies");
            effective_sandbox(cfg.sandbox, cfg.read_only)
        };
        for delegated in [false, true] {
            for session in modes {
                for flag in [None].into_iter().chain(modes.into_iter().map(Some)) {
                    for declared in [
                        None,
                        Some(SandboxMode::None),
                        Some(SandboxMode::Write),
                        Some(SandboxMode::Read),
                        Some(SandboxMode::Jail),
                    ] {
                        for builtin_prisoner in [false, true] {
                            let declared = if builtin_prisoner {
                                Some(SandboxMode::Jail)
                            } else {
                                declared
                            };
                            for read_only in [false, true] {
                                let read_only = if builtin_prisoner { true } else { read_only };
                                let base = crate::AgentConfig {
                                    sandbox: session,
                                    sandbox_flag: flag,
                                    delegated,
                                    ..Default::default()
                                };
                                let profile = crate::SubagentProfile {
                                    name: if builtin_prisoner {
                                        "prisoner"
                                    } else {
                                        "custom"
                                    }
                                    .to_string(),
                                    read_only: Some(read_only),
                                    sandbox: declared,
                                    builtin_only: builtin_prisoner,
                                    ..Default::default()
                                };
                                let cfg = crate::config_for_agent_profile(&base, &profile)
                                    .expect("profile applies");
                                let chosen = cfg.sandbox;
                                let session_baseline = cfg.session_sandbox;
                                let effective = effective_sandbox(chosen, cfg.read_only);
                                let flag_given = flag.is_some();
                                let notice = sandbox_notice(
                                    session_baseline,
                                    cfg.declared_sandbox,
                                    chosen,
                                    cfg.read_only,
                                    delegated,
                                    effective,
                                    flag_given,
                                );
                                let row = format!(
                                    "delegated={delegated} session={session:?} flag={flag:?} \
                                     declared={declared:?} builtin_prisoner={builtin_prisoner} \
                                     chosen={chosen:?} read_only={read_only} \
                                     effective={effective:?}"
                                );

                                let displaced =
                                    declared.is_some_and(|declared| declared != session_baseline);
                                let changed = effective != chosen;
                                let lowered_by_read_only = cfg.read_only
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
                                    "{row}: a declaration is mentioned only when displaced: {notice}"
                                );
                                assert!(
                                    !notice.contains("more confined")
                                        && !notice
                                            .contains("containment is part of what this agent is"),
                                    "{row}: no non-step rationale: {notice}"
                                );
                                let held_over_jail = !flag_given
                                    && !delegated
                                    && chosen == session_baseline
                                    && session_baseline == SandboxMode::Jail
                                    && declared.is_some_and(|d| d != SandboxMode::Jail);
                                assert_eq!(
                                    notice.contains("to replace it"),
                                    held_over_jail,
                                    "{row}: the flag that replaces config/env jail is named only when that jail held: {notice}"
                                );
                                if held_over_jail {
                                    let flag_word = match declared {
                                        Some(SandboxMode::None) => "--no-sandbox",
                                        Some(SandboxMode::Write) => "--sandbox write",
                                        Some(SandboxMode::Read) => "--sandbox read",
                                        _ => "",
                                    };
                                    assert!(
                                        notice.contains(flag_word),
                                        "{row}: names {flag_word}: {notice}"
                                    );
                                }

                                if let Some(declared) =
                                    declared.filter(|&declared| declared != session_baseline)
                                {
                                    if chosen == declared {
                                        if flag_given {
                                            assert!(
                                                notice.contains(&format!(
                                                    "it declares `{declared}`, overriding the command-line sandbox flag's `{session_baseline}`"
                                                )),
                                                "{row}: built-in declaration over flag is named: {notice}"
                                            );
                                        } else {
                                            assert!(
                                                notice.contains(&format!(
                                                    "it declares `{declared}`, overriding the session's `{session_baseline}`"
                                                )),
                                                "{row}: the declaration that was chosen is named: {notice}"
                                            );
                                        }
                                        assert!(!notice.contains("was kept"), "{row}: {notice}");
                                    } else {
                                        assert_eq!(
                                            chosen, session_baseline,
                                            "{row}: one side was chosen"
                                        );
                                        if flag_given {
                                            assert!(
                                                notice.contains(&format!(
                                                    "it declares `{declared}`, but the command-line sandbox flag sets `{session_baseline}`"
                                                )),
                                                "{row}: the flag that won is named: {notice}"
                                            );
                                            assert!(
                                                !notice.contains("was kept"),
                                                "{row}: flag wording does not say 'was kept': {notice}"
                                            );
                                        } else {
                                            assert!(
                                                notice.contains(&format!(
                                                    "it declares `{declared}`, but the session's `{session_baseline}` was kept"
                                                )),
                                                "{row}: the session that was kept is named: {notice}"
                                            );
                                        }
                                        assert!(!notice.contains("overriding"), "{row}: {notice}");
                                    }
                                }

                                let floor = !cfg.read_only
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

                                assert_eq!(
                                    notice.contains("which lowers `write` to `read`"),
                                    lowered_by_read_only,
                                    "{row}: the read-only lowering is named only when it applied: {notice}"
                                );
                                if lowered_by_read_only {
                                    let why = if declared == Some(SandboxMode::Jail) {
                                        "read-only because it declares `jail`"
                                    } else {
                                        "read-only (`read_only: true`)"
                                    };
                                    assert!(notice.contains(why), "{row}: {notice}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
