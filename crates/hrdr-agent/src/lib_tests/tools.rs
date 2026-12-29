use super::*;

/// A sub-agent is an agent: it keeps the main agent's capabilities. What it
/// may *do* is bounded by its type and permissions — a read-only agent has no
/// write tools, the memory writers included — never by the bare fact that it
/// was delegated.
#[test]
fn a_sub_agents_capabilities_are_bounded_by_permissions_not_by_being_a_sub_agent() {
    use super::subagent_base_config;
    let memory_tools = |agent: &Agent| -> Vec<String> {
        let mut names: Vec<String> = agent
            .tools
            .defs()
            .into_iter()
            .map(|d| d.function.name)
            .filter(|n| n.starts_with("memory"))
            .collect();
        names.sort();
        names
    };
    let mut all_five: Vec<&str> = MEMORY_TOOLS.to_vec();
    all_five.sort_unstable();

    let main = Agent::new(AgentConfig {
        memory: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        memory_tools(&main),
        all_five,
        "the session's agent can read and write memories"
    );
    assert!(!main.delegated, "the session's agent is not a sub-agent");

    // A delegated sub-agent keeps them — being delegated is not a permission.
    let sub = Agent::new(subagent_base_config(&AgentConfig {
        memory: true,
        ..Default::default()
    }))
    .unwrap();
    assert!(sub.delegated);
    assert_eq!(
        memory_tools(&sub),
        all_five,
        "a sub-agent is still an agent"
    );

    // A *read-only* sub-agent keeps only the readers — because the writers
    // are write tools, and its permissions say no. That is the axis features
    // are gated on.
    let mut ro_cfg = subagent_base_config(&AgentConfig {
        memory: true,
        ..Default::default()
    });
    ro_cfg.read_only = true;
    let ro = Agent::new(ro_cfg).unwrap();
    assert_eq!(
        memory_tools(&ro),
        ["memory_search", "memory_view"],
        "a read-only agent reads memory and writes none"
    );
}

/// A read-only agent must still be TOLD how to search. It keeps a shell (it
/// is confined by `SandboxMode::Read`, not by the absence of one) and then
/// loses the four jail-only search tools, so `shell.md` is the only section
/// that can name a search tool for it — and `shell.md` sits behind the
/// `can_write` gate.
///
/// This is built from a REAL `Agent`, not a hand-assembled registry: the
/// read-only tool set is `read_only_names()` *plus* a shell, and a test that
/// forgets the second half models an agent that does not exist.
#[test]
fn a_read_only_agent_is_still_told_what_to_search_with() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    };
    cfg.read_only = true;
    let ro = Agent::new(cfg).unwrap();

    let defs = ro.tools.defs();
    let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
    // The shape this test exists to pin: a shell, and none of the jail four.
    assert!(
        names.contains(&"shell"),
        "read-only keeps its shell: {names:?}"
    );
    for jail_only in ["grep", "find", "ls", "tree"] {
        assert!(
            !names.contains(&jail_only),
            "`{jail_only}` is jail-only and must be dropped here: {names:?}"
        );
    }

    let p = crate::prompt::render_system(&ro.tools, true).unwrap();
    assert!(
        p.contains("`rg` for content"),
        "a read-only agent must still be told the shell does its searching: {p}"
    );
    assert!(
        !p.contains("Searching:"),
        "…and must NOT get the jail section, whose tools it does not hold: {p}"
    );
}

#[test]
fn task_tool_present_only_when_subagents_enabled() {
    let has_task = |subagents: bool| {
        let cfg = AgentConfig {
            subagents,
            ..Default::default()
        };
        Agent::new(cfg)
            .unwrap()
            .tools()
            .iter()
            .any(|(n, _)| n == "agent")
    };
    assert!(has_task(true));
    assert!(!has_task(false)); // e.g. inside a sub-agent
}

#[test]
fn memory_tools_present_only_when_enabled() {
    let names = |memory: bool| -> Vec<String> {
        let cfg = AgentConfig {
            memory,
            ..Default::default()
        };
        Agent::new(cfg)
            .unwrap()
            .tools()
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    };
    let enabled = names(true);
    for tool in MEMORY_TOOLS {
        assert!(enabled.iter().any(|n| n == tool), "{tool}: {enabled:?}");
    }
    let disabled = names(false);
    assert!(
        !disabled.iter().any(|n| n.starts_with("memory")),
        "{disabled:?}"
    );
}

/// The single `memory` tool is gone from every tool set the built-in agent
/// profiles get, and its five replacements stand where it stood: all five
/// for a write agent, the two readers for a read-only one, none in jail.
#[test]
fn every_builtin_profile_holds_the_memory_tools_its_permissions_allow() {
    use crate::{
        builtin_subagent_profiles,
        config_for_agent_profile,
    };
    let dir = tempfile::tempdir().unwrap();
    let base = AgentConfig {
        cwd: dir.path().to_path_buf(),
        memory: true,
        ..Default::default()
    };
    // Which of the three tool sets the loop met, so it cannot pass vacuously.
    let mut met = [false; 3];
    for profile in builtin_subagent_profiles() {
        let agent = Agent::new(config_for_agent_profile(&base, &profile).unwrap()).unwrap();
        let names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
        assert!(
            !names.iter().any(|n| n == "memory"),
            "{}: {names:?}",
            profile.name
        );
        let (kind, expected): (usize, &[&str]) =
            if agent.sandbox_mode == hrdr_tools::SandboxMode::Jail {
                (0, &[])
            } else if profile.is_read_only() {
                (1, &["memory_view", "memory_search"])
            } else {
                (2, &MEMORY_TOOLS)
            };
        met[kind] = true;
        for tool in MEMORY_TOOLS {
            assert_eq!(
                names.iter().any(|n| n == tool),
                expected.contains(&tool),
                "{}: {tool} in {names:?}",
                profile.name
            );
        }
    }
    assert_eq!(
        met, [true; 3],
        "a jailed, a read-only and a write profile are all built in"
    );
}

#[test]
fn read_only_subagent_scopes_tools_and_appends_persona() {
    use super::{
        builtin_subagent_profiles,
        config_for_agent_profile,
        subagent_base_config,
    };
    // A read-only profile (like `explorer`) drops the mutating tools and
    // appends its persona to the system prompt.
    let base = AgentConfig::default();
    let prof = &builtin_subagent_profiles()[0]; // explorer
    let cfg = config_for_agent_profile(&subagent_base_config(&base), prof).unwrap();
    assert!(cfg.read_only);
    let agent = Agent::new(cfg).unwrap();
    let tools: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    assert!(tools.iter().any(|n| n == "read"));
    assert!(!tools.iter().any(|n| n == "write"));
    assert!(!tools.iter().any(|n| n == "edit"));
    // `grep` is NOT here: it is jail-only. Searching outside jail is `shell`'s
    // job, where `rg` is one call away and does it better.
    assert!(!tools.iter().any(|n| n == "grep"), "{tools:?}");
    // …and a SHELL: read-only is enforced by the sandbox
    // (`effective_sandbox` → `SandboxMode::Read`), not by withholding a
    // command line. Without one an explorer could not run `git log`, a test,
    // or a linter — it read whole files where a diff would have done.
    assert!(tools.iter().any(|n| n == "shell"));
    // A read-only sub-agent can't itself delegate.
    assert!(!tools.iter().any(|n| n == "agent"));
    // The persona made it into the system prompt.
    assert!(system_prompt(&agent).contains("EXPLORER sub-agent"));
}

#[test]
fn planner_agent_is_read_only() {
    use super::{
        builtin_subagent_profiles,
        config_for_agent_profile,
        subagent_base_config,
    };
    let base = AgentConfig::default();
    let planner = builtin_subagent_profiles()
        .into_iter()
        .find(|p| p.name == "planner")
        .unwrap();
    let cfg = config_for_agent_profile(&subagent_base_config(&base), &planner).unwrap();
    // Fully read-only now (a dedicated plan-file capability is future work).
    assert!(cfg.read_only);
    let agent = Agent::new(cfg).unwrap();
    let tools: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    // No writers — but a shell, confined to reads by the sandbox.
    assert!(tools.iter().any(|n| n == "read"));
    assert!(!tools.iter().any(|n| n == "write"));
    assert!(!tools.iter().any(|n| n == "edit"));
    assert!(tools.iter().any(|n| n == "shell"));
    assert!(system_prompt(&agent).contains("PLANNER sub-agent"));
}

/// A narrowed agent drops the messaging tools and enforces the remaining
/// policy flags through its tool context.
#[test]
fn narrowing_no_messaging_removes_messaging_tools_and_policy_reaches_the_context() {
    let cfg = AgentConfig {
        model: r("local://m"),
        narrowing: hrdr_tools::Narrowing {
            no_messaging: true,
            no_background: true,
            no_watches: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let agent = Agent::new(cfg).unwrap();
    let names: Vec<String> = agent.tools().into_iter().map(|(name, _)| name).collect();
    for forbidden in ["session_list", "session_message", "agent_peer_access"] {
        assert!(
            !names.iter().any(|name| name == forbidden),
            "{forbidden} must be absent under no_messaging: {names:?}"
        );
    }
    assert!(agent.ctx.narrowing.no_background);
    assert!(agent.ctx.narrowing.no_watches);
    assert!(agent.ctx.narrowing.no_messaging);
}

/// The exact tool set each built-in sub-agent gets — the security boundary,
/// asserted rather than assumed.
///
/// `read_only` is not a flag the sub-agent is asked to respect: the tool
/// registry is *pruned* before it runs, so `explorer`, `reviewer`, and
/// `planner` have no `bash` at all and cannot write by shelling out.
#[test]
fn each_builtin_subagent_gets_exactly_the_tools_it_should() {
    let base = AgentConfig {
        model: r("local://m"),
        ..Default::default()
    };
    let base = super::subagent_base_config(&base);
    let tools = |name: &str| -> Vec<String> {
        let profile = super::builtin_subagent_profiles()
            .into_iter()
            .find(|p| p.name == name)
            .unwrap();
        let cfg = super::config_for_agent_profile(&base, &profile).unwrap();
        let agent = Agent::new(cfg).unwrap();
        let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
        names.sort();
        names
    };

    // Read-only: no writer, no shell, no delegation. `fetch`/`search` are in
    // the set — read-only means "does not mutate the working tree", not
    // "no network". `git` is here too: its subcommands are an allow-list of
    // read-only ones. `command` is here as well: it returns instructions and
    // writes nothing —
    // what a loaded command can then *do* is bounded by this very tool set.
    // The todo tools likewise: they change a list held in this agent's own
    // `ToolContext` and touch nothing on disk. They are in the set because
    // read-only profiles plan tasks too, `planner` above all, and the
    // tool-gated `todo.md` section covers them only while all three todo tools
    // stay registered.
    // The goal tools are in on the same terms as the todo tools: they change the
    // goal held in this agent's own `ToolContext` and touch nothing on disk, and
    // the turn-end goal nudge (which reads that same goal) applies to a
    // read-only agent as much as a write-capable one.
    // Short, and deliberately so. `grep`/`find`/`ls`/`tree` are NOT here: they
    // are jail-only now, because every other mode has `shell` — which does all
    // four in one call and better. `definition`/`references` are gone outright
    // (available and ignored: 2 calls in 9,350).
    // Sorted, because `tools` sorts.
    let readers = [
        // `agent_usage` reads the `/usage` cards a frontend cached; it
        // fetches nothing and touches nothing on disk.
        "agent_usage",
        "command",
        "fetch",
        "goal_clear",
        "goal_pause",
        "goal_resume",
        "goal_set",
        "goal_show",
        // The memory readers: they read the store and write nothing, so a
        // read-only agent consults memory too. Their writing siblings
        // (`memory_write`, `memory_edit`, `memory_delete`) are pruned.
        "memory_search",
        "memory_view",
        "models",
        "read",
        "search",
        // A shell, sandbox-confined to reads — `git log`/`diff`/`blame`, a
        // linter, a test all run here.
        "shell",
        // `skill` is here on the same terms as `command`: it returns a
        // bundle's instructions and writes nothing. A bundled `scripts/` has
        // no privilege of its own — running one is a `shell` call, bounded by
        // this same set and the sandbox.
        "skill",
        "todo_create",
        "todo_list",
        "todo_update",
    ];
    assert_eq!(tools("explorer"), readers);
    assert_eq!(tools("reviewer"), readers);
    // `planner` is read-only too: same reader set, no writers.
    assert_eq!(tools("planner"), readers);

    // The old single `goal` tool is gone from every built-in profile, with
    // no alias; each that carries the todo tools has the five goal tools
    // instead (`prisoner`'s jail set has neither).
    for profile in super::builtin_subagent_profiles() {
        let names = tools(&profile.name);
        assert!(
            !names.contains(&"goal".to_string()),
            "{}: {names:?}",
            profile.name
        );
        if !names.contains(&"todo_list".to_string()) {
            continue;
        }
        for goal_tool in [
            "goal_set",
            "goal_show",
            "goal_pause",
            "goal_resume",
            "goal_clear",
        ] {
            assert!(
                names.contains(&goal_tool.to_string()),
                "{} has {goal_tool}: {names:?}",
                profile.name
            );
        }
    }

    // A generalist sub-agent has the full set, shell included…
    let generalist = tools("generalist");
    for t in ["shell", "edit", "write", "replace", "read", "todo_update"] {
        assert!(
            generalist.contains(&t.to_string()),
            "generalist should have {t}"
        );
    }
    for t in MEMORY_TOOLS {
        assert!(
            generalist.contains(&t.to_string()),
            "generalist should have {t}"
        );
    }
    // …and not the tools that were cut: `shell` is how you copy, move, delete,
    // verify, watch and search now, and the search four belong to jail.
    for gone in [
        "move", "delete", "copy", "grep", "find", "ls", "tree", "verify", "watch",
    ] {
        assert!(
            !generalist.contains(&gone.to_string()),
            "`{gone}` was removed: {generalist:?}"
        );
    }
    // …but still cannot delegate further: sub-agents don't nest.
    assert!(
        !generalist.contains(&"agent".to_string()),
        "no nested delegation"
    );

    // `coder` is write-capable like `generalist` — same full set, shell
    // included.
    let coder = tools("coder");
    for t in ["shell", "edit", "write", "replace", "read", "todo_update"] {
        assert!(coder.contains(&t.to_string()), "coder should have {t}");
    }
    assert!(
        !coder.contains(&"agent".to_string()),
        "no nested delegation"
    );

    // Every sub-agent gets a shell — a read-only one is confined by the
    // sandbox, not by having no command line — but NONE of them may write or
    // delegate further.
    for ro in ["explorer", "reviewer", "planner"] {
        let t = tools(ro);
        assert!(
            t.contains(&"shell".to_string()),
            "{ro} needs a shell to run git, a test or a linter"
        );
        for w in ["write", "edit", "replace"] {
            assert!(!t.contains(&w.to_string()), "{ro} must not have `{w}`");
        }
        assert!(!t.contains(&"agent".to_string()), "{ro} must not delegate");
    }
}

#[test]
fn project_lsp_extensions_probe_manifests() {
    let dir = tempfile::tempdir().unwrap();
    assert!(super::project_lsp_extensions(dir.path()).is_empty());
    std::fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();
    std::fs::write(dir.path().join("package.json"), "{}").unwrap();
    std::fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
    assert_eq!(
        super::project_lsp_extensions(dir.path()),
        vec!["rs".to_string(), "ts".to_string()],
        "one representative extension per detected language, deduped"
    );
}
