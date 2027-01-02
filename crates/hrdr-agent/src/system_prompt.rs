use std::path::Path;
use std::sync::Arc;

use super::*;

/// Append a sub-agent persona (its role / operating instructions) after the base
/// system prompt. A no-op when `persona` is empty.
pub(super) fn persona_section(persona: Option<&str>) -> String {
    let Some(p) = persona.map(str::trim).filter(|p| !p.is_empty()) else {
        return String::new();
    };
    format!(
        "\n\n# Your role\n\nThis role is your specific assignment; where it \
         conflicts with the general guidance above, the role wins.\n\n{p}"
    )
}

/// The most of a memory index loaded into the prompt each session, in lines /
/// bytes — the rest is left on disk for on-demand `read`/`grep` (matching Claude
/// Code's ~200-line / 25 KB budget).
const MEMORY_INDEX_MAX_LINES: usize = 200;
const MEMORY_INDEX_MAX_BYTES: usize = 25_600;

/// Storage roots for agent memory, resolved for one cwd: the project folder
/// (slug-derived under `<memory>/projects` unless explicit roots override it),
/// the global folder, and what resolution found out about old-scheme project
/// folders.
pub(super) struct MemoryDirs {
    pub project: PathBuf,
    pub global: PathBuf,
    /// The normalized cwd the project folder was derived for — the content of
    /// its `cwd` marker, written by the memory tools when they create it.
    /// `None` for explicit roots, which were never slug-derived.
    pub marker: Option<String>,
    /// Old-scheme sibling folders resolution found but left in place
    /// (ambiguous, or a failed move), so `memory_view` can name them.
    pub legacy: Vec<PathBuf>,
    /// Resolves and claims the derived project folder now (the memory tools
    /// call it before every access): a folder another colliding cwd claimed
    /// since session start re-resolves to the hash-suffixed sibling, and a
    /// write creates and claims the folder with its `cwd` marker. `None` for
    /// explicit roots.
    pub claim: Option<Arc<dyn Fn(bool) -> std::io::Result<PathBuf> + Send + Sync>>,
}

/// The `<memory base>` a cwd's project folder sits under: `override_base` (from
/// `memory_dir` config / `--memory-dir` / `$HRDR_MEMORY_DIR`) or the default
/// `<XDG data>/memory`. `None` when no data dir resolves.
fn memory_base(override_base: Option<&Path>) -> Option<PathBuf> {
    match override_base {
        Some(p) => Some(p.to_path_buf()),
        None => hjkl_xdg::data_dir("hrdr").ok().map(|d| d.join("memory")),
    }
}

/// The `<memory base>/projects` root project-scoped memory folders live under,
/// beneath `override_base` or the default `<XDG data>/memory`. `None` when no
/// data dir resolves. Shared with the startup legacy-folder migration so both
/// sweep and read the same directory.
pub fn memory_projects_root(override_base: Option<&Path>) -> Option<PathBuf> {
    memory_base(override_base).map(|base| base.join("projects"))
}

/// Storage roots for agent memory: project scoped by cwd, global shared across
/// projects, beneath `override_base` (from `memory_dir` config) or the default
/// `<XDG data>/memory`. `None` when no data dir resolves.
///
/// The project folder is resolved through the same rule the session store uses
/// (`paths::project_dir`): an old-scheme folder for the cwd is adopted on the
/// spot, and a plain folder belonging to another cwd resolves to the
/// hash-suffixed name. A lookup — nothing is created here; the memory tools
/// claim the folder (marker and all) on their first write.
pub(super) fn memory_dirs(cwd: &Path, override_base: Option<&Path>) -> Option<MemoryDirs> {
    let base = memory_base(override_base)?;
    let root = base.join("projects");
    let cwd_text = cwd.to_string_lossy().into_owned();
    let resolved = crate::project_dir(&root, &cwd_text);
    let marker = crate::normalize_cwd(&cwd_text, cfg!(windows)).into_owned();
    let claim_root = root.clone();
    let claim_cwd = cwd_text.clone();
    let claim: Arc<dyn Fn(bool) -> std::io::Result<PathBuf> + Send + Sync> =
        Arc::new(move |create| {
            if create {
                crate::claim_project_dir_with(&claim_root, &claim_cwd, cfg!(windows))
                    .map(|resolved| resolved.path)
            } else {
                // A read resolves (and adopts an old folder) but never claims
                // an existing unclaimed folder or creates one.
                Ok(crate::project_dir(&claim_root, &claim_cwd).path)
            }
        });
    Some(MemoryDirs {
        project: resolved.path,
        global: base.join("global"),
        marker: Some(marker),
        legacy: resolved.legacy,
        claim: Some(claim),
    })
}

/// Read a scope's memory index, bounded to the prompt budget. Returns the
/// index's own file when it is the file holding the text shown, plus that
/// bounded text; `None` when there's no index or it's empty.
///
/// The text is the index derived from the memory files at load (see
/// `hrdr_tools::memory::load_index`), so a `MEMORY.md` that drifted from the
/// files cannot reach the prompt, and its lines are not what is shown. Only the
/// file that actually holds the text is named: an OKF store keeps its own
/// `index.md` across a load, and a store an index write could not reach keeps
/// whatever stale `MEMORY.md` it had — in both, the derived index the prompt
/// shows lives in no file, so the file returned is `None` and the section goes
/// unheaded.
fn read_memory_index(
    root: &std::path::Path,
    unix_style_paths: bool,
) -> Option<(Option<PathBuf>, String)> {
    let derived = hrdr_tools::memory::load_index(root);
    let text = match derived {
        Some(text) => text,
        None => std::fs::read_to_string(hrdr_tools::memory::index_file(root)?).ok()?,
    };
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let file = hrdr_tools::memory::index_file(root)
        .filter(|file| std::fs::read_to_string(file).is_ok_and(|on_disk| on_disk.trim() == text));
    if text.len() <= MEMORY_INDEX_MAX_BYTES && text.lines().count() <= MEMORY_INDEX_MAX_LINES {
        return Some((file, text.to_string()));
    }
    let mut out = String::new();
    for line in text.lines().take(MEMORY_INDEX_MAX_LINES) {
        if out.len() + line.len() + 1 > MEMORY_INDEX_MAX_BYTES {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&match &file {
        Some(file) => format!(
            "… (truncated — read the full index at {})",
            hrdr_tools::display_path(file, unix_style_paths)
        ),
        None => "… (truncated — the memory files hold the rest)".to_string(),
    });
    Some((file, out))
}

/// Assemble the memory block for the system prompt from the two scopes' indexes
/// (global first, then project). `None` when both are empty.
/// The saved-memory index split by scope, so each can be its own prompt section.
///
/// Same reason as [`prompt::AgentDocs`]: the global index is identical in every
/// project, so a section of its own keeps it inside the reusable prefix when the
/// project index differs.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemoryIndex {
    pub(crate) global: Option<String>,
    pub(crate) project: Option<String>,
}

impl MemoryIndex {
    /// Whether either scope found an index. Test-only: production code passes the
    /// struct straight to the section builders, which no-op per scope.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.global.is_none() && self.project.is_none()
    }
}

pub(super) fn gather_memory(
    project: &std::path::Path,
    global: &std::path::Path,
    unix_style_paths: bool,
) -> MemoryIndex {
    let section = |(file, content): (Option<PathBuf>, String)| match file {
        Some(file) => format!(
            "## {}\n\n{content}",
            hrdr_tools::display_path(&file, unix_style_paths)
        ),
        // No index file on disk to name (a store that could not be written):
        // the derived index still carries the pointers, without a header
        // pointing at a file that is not there.
        None => content,
    };
    MemoryIndex {
        global: read_memory_index(global, unix_style_paths).map(section),
        project: read_memory_index(project, unix_style_paths).map(section),
    }
}

/// Append the saved-memory block after the base system prompt. A no-op when
/// there's no memory.
pub(super) fn global_memory_section(memory: Option<&str>) -> String {
    let Some(m) = memory.map(str::trim).filter(|m| !m.is_empty()) else {
        return String::new();
    };
    format!("\n\n# Memory — global\n\n{MEMORY_PREAMBLE}\n\n{m}")
}

/// The project-scoped memory index as its own section.
///
/// Carries the shared preamble only when there is no global section above it to
/// have carried it already — the explanation is the same either way, and paying
/// for it twice is pure waste.
pub(super) fn project_memory_section(memory: Option<&str>, global_present: bool) -> String {
    let Some(m) = memory.map(str::trim).filter(|m| !m.is_empty()) else {
        return String::new();
    };
    if global_present {
        format!("\n\n# Memory — project\n\n{m}")
    } else {
        format!("\n\n# Memory — project\n\n{MEMORY_PREAMBLE}\n\n{m}")
    }
}

/// What the memory block means, stated once. Whichever memory section comes
/// first carries it.
const MEMORY_PREAMBLE: &str = "Durable notes you saved in earlier sessions (via the memory \
     tools). Trust them but verify against the code before acting; update or prune entries as \
     things change. Detail lives in topic files you can `read`/`grep`.";

/// Build the system prompt as ordered, named sections.
///
/// Least-volatile first, so the longest possible prefix is byte-identical across
/// runs and a provider prefix cache covers it. The order is the cache strategy
/// and is documented in full on [`prompt::render_system`]; the short version:
///
///   1. base        — changes only when hrdr itself changes
///   2. project_agents_md — changes when the project's docs change on disk
///   3. memory      — changes when the agent saves a note
///   4. persona     — differs per agent profile
///   5. environment — cwd and date: the start of the volatile tail
///   6. sandbox     — the confinement mode and its roots (which name the cwd),
///      as volatile as the environment block, so it goes dead last
///
/// Open a new session in a project whose docs and memory are untouched and
/// everything up to (4) is a cache hit.
///
/// Persona sits at (4) rather than earlier on purpose. The common case is
/// several *different* profiles working the *same* project — an `explorer`, a
/// `reviewer` and a `coder` sub-agent — and they share the project's docs and
/// memory while differing in persona. Putting persona last-but-one lets all of
/// them share everything above it. The reverse case (one profile across
/// different projects) shares less, but switching projects is far rarer than
/// switching profiles within one.
// One parameter per prompt input, deliberately: the argument list is the list of
// things the prompt is built from, and a bag struct would let a caller forget to
// fill one without the compiler saying so.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_system_prompt_sections(
    tools: &ToolRegistry,
    cwd: &std::path::Path,
    docs: &prompt::AgentDocs,
    memory: &MemoryIndex,
    commands: &[Command],
    skills: &[Skill],
    persona: Option<&str>,
    delegated: bool,
    sandbox: &hrdr_tools::SandboxPolicy,
    limits: prompt::SubagentLimits,
    gate: &hrdr_tools::Gate,
    unix_style_paths: bool,
) -> Result<prompt::SystemPrompt> {
    use prompt::{
        SECTION_BASE,
        SECTION_COMMANDS,
        SECTION_ENVIRONMENT,
        SECTION_GATE,
        SECTION_GLOBAL_AGENTS_MD,
        SECTION_GLOBAL_MEMORY,
        SECTION_MEMORY,
        SECTION_PERSONA,
        SECTION_PROJECT_AGENTS_MD,
        SECTION_PROJECT_MEMORY,
        SECTION_SANDBOX,
        SECTION_SKILLS,
    };
    let mut p = prompt::SystemPrompt::default();
    // 1. identical for every agent hrdr runs
    p.push(SECTION_BASE, prompt::base_section());
    // 2-3. global scope: identical in every project, so it stays cached across them
    p.push(
        SECTION_GLOBAL_AGENTS_MD,
        prompt::global_agent_docs_section(docs.global.as_deref()),
    );
    p.push(
        SECTION_GLOBAL_MEMORY,
        global_memory_section(memory.global.as_deref()),
    );
    // 4-5. project scope: identical across every agent working this project
    // NOTE: these bytes come off disk from the working tree, which a write
    // sub-agent can edit — so a sub-agent can author instructions the parent
    // reads back as project conventions on its next prompt rebuild (`/clear`,
    // `set_cwd`, a new agent). Left open deliberately: AGENTS.md is also how a
    // project legitimately carries instructions and prompt-processing detail, and
    // narrowing it would cost that. Revisit if the injection path ever matters
    // more than the feature.
    p.push(
        SECTION_PROJECT_AGENTS_MD,
        prompt::project_agent_docs_section(docs.project.as_deref()),
    );
    p.push(
        SECTION_PROJECT_MEMORY,
        project_memory_section(memory.project.as_deref(), memory.global.is_some()),
    );
    // 6. the capability-gated group, each fragment its own named section so which
    // ones an agent got is inspectable. After the project content on purpose: a
    // read-only `explorer` and a write `coder` in the same project then share every
    // byte above this line and diverge only here.
    for (name, body) in prompt::capability_sections(tools, delegated) {
        p.push(name, prompt::section_text(body));
    }
    // 7. how to SAVE a durable fact — gated on `memory_write` being registered,
    // which a read-only agent's is not. Reading memory is separate: the index sits
    // in sections 3 and 5 and every agent gets it.
    p.push(SECTION_MEMORY, prompt::memory_section(tools));
    // 8. what the `command` tool can load — names and one-liners, no bodies. Gated
    // on that tool being registered (see `prompt::commands_section`), and above the
    // persona because every profile working this project sees the same commands.
    p.push(SECTION_COMMANDS, prompt::commands_section(tools, commands));
    // …and the skill bundles, immediately after and on the same terms: gated on the
    // `skill` tool, names and one-liners only, shared by every profile in this
    // project.
    p.push(SECTION_SKILLS, prompt::skills_section(tools, skills));
    // 8-10. per-agent, then the volatile tail. The sandbox roots name this agent's
    // cwd, so they sit below the environment block — the cache split is taken
    // before `SECTION_ENVIRONMENT`, so appending here costs the prefix nothing.
    p.push(SECTION_PERSONA, persona_section(persona));
    p.push(
        SECTION_ENVIRONMENT,
        prompt::environment_section(unix_style_paths, cwd, tools, limits),
    );
    p.push(SECTION_GATE, prompt::gate_section(gate, tools));
    p.push(
        SECTION_SANDBOX,
        prompt::sandbox_section(unix_style_paths, sandbox),
    );
    Ok(p)
}

/// The assembled system prompt. See [`build_system_prompt_sections`] for the
/// order and why it is that order.
/// The assembled prompt, plus the byte offset where its cache-stable prefix ends
/// — everything before the environment block, which is the volatile tail (`cwd`,
/// date). The native Anthropic path turns the offset into a second
/// `cache_control` breakpoint so sibling write sub-agents, which share a persona
/// but differ below it, stop re-sending the shared part.
#[allow(clippy::too_many_arguments)] // mirrors `build_system_prompt_sections`
pub(super) fn build_system_prompt(
    tools: &ToolRegistry,
    cwd: &std::path::Path,
    docs: &prompt::AgentDocs,
    memory: &MemoryIndex,
    commands: &[Command],
    skills: &[Skill],
    persona: Option<&str>,
    delegated: bool,
    sandbox: &hrdr_tools::SandboxPolicy,
    limits: prompt::SubagentLimits,
    gate: &hrdr_tools::Gate,
    unix_style_paths: bool,
) -> Result<(String, Option<usize>)> {
    let p = build_system_prompt_sections(
        tools,
        cwd,
        docs,
        memory,
        commands,
        skills,
        persona,
        delegated,
        sandbox,
        limits,
        gate,
        unix_style_paths,
    )?;
    let split = p.prefix_len_before(prompt::SECTION_ENVIRONMENT);
    Ok((p.render(), split))
}

#[cfg(test)]
mod tests {
    /// The assembly order IS the cache strategy: least-volatile first, so a new
    /// session in an unchanged project reuses every byte up to the environment
    /// block. Pinned positionally because a well-meaning reorder is exactly how
    /// this regresses, and nothing else would fail.
    ///
    /// The sandbox section is the one thing below environment: its roots name the
    /// agent's cwd, which a sub-agent's `task` can narrow, and the cache split is
    /// taken *before* environment, so appending it there costs the shared prefix
    /// nothing.
    #[test]
    fn system_prompt_is_ordered_least_volatile_first() {
        use super::prompt::{
            SECTION_BASE,
            SECTION_COMMANDS,
            SECTION_ENVIRONMENT,
            SECTION_GATE,
            SECTION_GLOBAL_AGENTS_MD,
            SECTION_GLOBAL_MEMORY,
            SECTION_GOAL,
            SECTION_PERSONA,
            SECTION_PROJECT_AGENTS_MD,
            SECTION_PROJECT_MEMORY,
            SECTION_SANDBOX,
            SECTION_SKILLS,
            SECTION_TODO,
        };
        let mut tools = hrdr_tools::ToolRegistry::with_defaults();
        // The `command` and `skill` tools are registered by `Agent::new`, not by the
        // defaults, and each listing section is gated on its tool — so the order
        // assertion below only sees `SECTION_COMMANDS` / `SECTION_SKILLS` with them
        // present.
        tools.register(std::sync::Arc::new(super::commands::CommandTool {
            commands: std::sync::Arc::new(std::sync::Mutex::new(
                crate::commands::DiscoveredCommands {
                    commands: super::builtin_commands(),
                    ..Default::default()
                },
            )),
        }));
        tools.register(std::sync::Arc::new(super::skills::SkillTool {
            skills: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
            available_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }));
        let messaging_live = super::AgentRegistry::new();
        tools.register(std::sync::Arc::new(super::session_tools::SessionListTool {
            live: messaging_live.clone(),
            caller: super::session_tools::CallerRole::Main,
        }));
        tools.register(std::sync::Arc::new(
            super::session_tools::SessionMessageTool {
                live: messaging_live,
                caller: super::session_tools::CallerRole::Main,
                max_attachment_bytes: None,
            },
        ));
        let skills = vec![super::Skill {
            name: "pdf-fill".to_string(),
            description: "fill in a PDF form".to_string(),
            body: "Body.".to_string(),
            source: "test".to_string(),
            source_path: None,
            base_dir: std::path::PathBuf::from("/tmp/skills/pdf-fill"),
            license: None,
            compatibility: None,
            metadata: Default::default(),
        }];
        // A non-empty gate, so its section is present and its POSITION is what
        // this test pins. An empty one would let the section move anywhere.
        let gate = hrdr_tools::Gate {
            checks: vec![hrdr_tools::GateCheck {
                kind: hrdr_tools::CheckKind::Test,
                command: "cargo test --workspace".to_string(),
                oses: Vec::new(),
            }],
            source: Some(hrdr_tools::GateSource::Ci),
            origins: vec![".github/workflows/ci.yml".to_string()],
        };
        let sections = |sandbox: &hrdr_tools::SandboxPolicy| {
            super::build_system_prompt_sections(
                &tools,
                std::path::Path::new("/tmp/proj"),
                &super::prompt::AgentDocs {
                    global: Some("global docs".to_string()),
                    project: Some("project docs".to_string()),
                    ..Default::default()
                },
                &super::MemoryIndex {
                    global: Some("global memory".to_string()),
                    project: Some("project memory".to_string()),
                },
                &super::builtin_commands(),
                &skills,
                Some("the persona"),
                false,
                sandbox,
                super::prompt::SubagentLimits {
                    read_only: None,
                    write: None,
                },
                &gate,
                true,
            )
            .unwrap()
        };
        let confined = hrdr_tools::SandboxPolicy::for_agent(
            hrdr_tools::SandboxMode::Write,
            std::path::Path::new("/tmp/proj"),
            &[],
        );
        let p = sections(&confined);

        // The capability group is shell-dependent: a POSIX `sh` host gets the
        // avoid-bashisms caveat as its own section. Built rather than hardcoded, so
        // this test asserts the ORDER (which is the cache strategy) on every host
        // instead of only on one with bash — it failed on the Windows runner for
        // exactly that reason.
        let mut expected: Vec<&str> = vec![
            SECTION_BASE,
            SECTION_GLOBAL_AGENTS_MD,
            SECTION_GLOBAL_MEMORY,
            SECTION_PROJECT_AGENTS_MD,
            SECTION_PROJECT_MEMORY,
            // the capability group: differs by tool set / main-vs-sub
            SECTION_TODO,
            SECTION_GOAL,
            "write",
            "shell",
        ];
        if tools.shells().iter().any(|s| s.needs_posix_caveat()) {
            expected.push("shell_posix");
        }
        if tools.shells().iter().any(|s| s.is_powershell()) {
            expected.push("shell_powershell");
        }
        expected.extend([
            "committing",
            // git mechanics + the release workflow, main-only: a sub-agent is
            // told not to commit, branch or touch history, so it carried ~9 KB
            // describing how to do exactly those
            "write_main",
            "committing_main",
            // the main-only AGENTS.md rule (edit or report form)
            "agents_md",
            // the message seam: trust tiers, role targets and proactive coordination
            "messaging",
            // names + one-liners of what `command` can load: project-scoped, so
            // above the persona and out of the volatile tail
            SECTION_COMMANDS,
            // the same, for what `skill` can load
            SECTION_SKILLS,
            SECTION_PERSONA,
            SECTION_ENVIRONMENT,
            // what "done" means here, in commands — a requirement, so it gets
            // its own section rather than another environment bullet
            SECTION_GATE,
            SECTION_SANDBOX,
        ]);
        assert_eq!(
            p.names(),
            expected.as_slice(),
            "assembly order is the cache strategy: least-volatile first, so a new session \
             in an unchanged project reuses every byte up to the environment block"
        );
        // Unconfined: the section body is empty, so `push` drops it and the
        // environment block is the tail again.
        let unconfined = sections(&hrdr_tools::SandboxPolicy::unconfined());
        assert!(!unconfined.names().contains(&SECTION_SANDBOX));
        assert_eq!(unconfined.names().last(), Some(&SECTION_GATE));
    }

    /// An agent with no persona and no memory simply has fewer sections — the
    /// prompt must not carry an empty `# Memory` header, and the order of what
    /// remains is unchanged.
    #[test]
    fn absent_sections_are_dropped_not_left_empty() {
        use super::prompt::{
            SECTION_BASE,
            SECTION_ENVIRONMENT,
        };
        let tools = hrdr_tools::ToolRegistry::with_defaults();
        let p = super::build_system_prompt_sections(
            &tools,
            std::path::Path::new("/tmp/proj"),
            &super::prompt::AgentDocs::default(),
            &super::MemoryIndex::default(),
            &[],
            &[],
            None,
            false,
            &hrdr_tools::SandboxPolicy::unconfined(),
            super::prompt::SubagentLimits {
                read_only: None,
                write: None,
            },
            &hrdr_tools::Gate::default(),
            true,
        )
        .unwrap();

        // No persona and no memory -> those sections are simply absent; the
        // capability group still applies (this is a write agent).
        assert!(!p.names().contains(&"memory"));
        assert!(!p.names().contains(&"persona"));
        assert!(!p.names().contains(&"project_agents_md"));
        assert_eq!(p.names().first(), Some(&SECTION_BASE));
        assert_eq!(p.names().last(), Some(&SECTION_ENVIRONMENT));
        assert!(!p.render().contains("# Memory"));
        assert!(!p.render().contains("# Your role"));
    }

    /// The cache boundary is a fold over section lengths, not a substring search:
    /// everything before the environment block is the stable prefix.
    #[test]
    fn stable_prefix_ends_where_the_environment_begins() {
        use super::prompt::SECTION_ENVIRONMENT;
        let tools = hrdr_tools::ToolRegistry::with_defaults();
        let p = super::build_system_prompt_sections(
            &tools,
            std::path::Path::new("/tmp/proj"),
            &super::prompt::AgentDocs::default(),
            &super::MemoryIndex::default(),
            &[],
            &[],
            None,
            false,
            &hrdr_tools::SandboxPolicy::unconfined(),
            super::prompt::SubagentLimits {
                read_only: None,
                write: None,
            },
            &hrdr_tools::Gate::default(),
            true,
        )
        .unwrap();

        let rendered = p.render();
        let len = p
            .prefix_len_before(SECTION_ENVIRONMENT)
            .expect("the environment section is always present");
        assert!(
            !rendered[..len].contains("/tmp/proj"),
            "the stable prefix must not contain the working directory"
        );
        assert!(
            rendered[len..].contains("/tmp/proj"),
            "…which lives in the volatile tail"
        );
    }

    #[test]
    fn generated_prompt_memory_paths_preserve_index_bodies() {
        use super::{
            MEMORY_INDEX_MAX_LINES,
            gather_memory,
            read_memory_index,
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(if cfg!(windows) {
            "mixed"
        } else {
            r"literal\name"
        });
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("MEMORY.md");
        let body = r"Keep C:\raw/mixed\body unchanged.";
        for text in [
            body.to_string(),
            format!("{body}\n").repeat(MEMORY_INDEX_MAX_LINES + 1),
        ] {
            std::fs::write(&file, &text).unwrap();
            for style in [false, true] {
                let label = hrdr_tools::display_path(&file, style);
                let (raw_path, content) = read_memory_index(&root, style).unwrap();
                assert_eq!(raw_path.as_deref(), Some(file.as_path()));
                let expected = if text.lines().count() > MEMORY_INDEX_MAX_LINES {
                    format!(
                        "{}… (truncated — read the full index at {label})",
                        format!("{body}\n").repeat(MEMORY_INDEX_MAX_LINES)
                    )
                } else {
                    text.clone()
                };
                assert_eq!(content, expected);
                let memory = gather_memory(&root, &root, style);
                assert_eq!(
                    memory.project.as_deref(),
                    Some(format!("## {label}\n\n{expected}").as_str())
                );
                assert_eq!(memory.global, memory.project);
                assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            }
        }
    }

    /// An OKF store (`index.md` + topic files, no `MEMORY.md`) keeps its own
    /// index: the derived text the prompt shows is in no file, so the section is
    /// unheaded rather than headed by an `index.md` that holds other lines — and
    /// a truncated derived index points at no file either.
    #[test]
    fn an_okf_store_index_is_not_named_for_the_derived_text() {
        use super::{
            gather_memory,
            read_memory_index,
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("okf");
        std::fs::create_dir_all(&root).unwrap();
        let own_lines = "# Index\n\n- the author's own lines\n";
        std::fs::write(root.join("index.md"), own_lines).unwrap();
        std::fs::write(
            root.join("tabs.md"),
            "---\nname: tabs\ndescription: this project pins hjkl 0.33.6\ntype: project\n---\n\nbody\n",
        )
        .unwrap();

        let (file, content) = read_memory_index(&root, true).unwrap();
        assert_eq!(file, None, "no file holds the derived index: {content}");
        assert!(
            content.contains("- [tabs](tabs.md) — this project pins hjkl 0.33.6"),
            "{content}"
        );
        assert!(!content.contains("the author's own lines"), "{content}");

        let memory = gather_memory(&root, &root, true);
        let section = memory.project.expect("the derived index is injected");
        assert!(
            !section.starts_with("## "),
            "the section must be unheaded: {section}"
        );
        assert!(
            section.contains("- [tabs](tabs.md) — this project pins hjkl 0.33.6"),
            "{section}"
        );
        // The author's own index file is untouched by the load.
        assert_eq!(
            std::fs::read_to_string(root.join("index.md")).unwrap(),
            own_lines
        );
    }

    /// A legacy project-memory folder (`<flatten>-<16 hex>`) is adopted when
    /// the cwd resolves: its memories show up in the prompt index and the
    /// `cwd` marker never lists as one.
    #[test]
    fn a_legacy_memory_folder_is_adopted_and_its_memories_list() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("memory");
        let legacy = base.join("projects").join("home-me-proj-0123456789abcdef");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            legacy.join("note.md"),
            "---\nname: note\ndescription: an older memory\ntype: project\n---\n\nbody\n",
        )
        .unwrap();
        let global = base.join("global");
        std::fs::create_dir_all(&global).unwrap();

        let roots = super::memory_dirs(std::path::Path::new("/home/me/proj"), Some(&base))
            .expect("memory roots resolve");
        assert_eq!(roots.project, base.join("projects").join("-home-me-proj"));
        assert!(roots.legacy.is_empty());
        assert!(!legacy.exists(), "the old folder moved into the plain one");
        assert!(roots.project.join("note.md").is_file());
        assert_eq!(
            std::fs::read_to_string(roots.project.join(hrdr_tools::CWD_MARKER_FILE)).unwrap(),
            "/home/me/proj"
        );
        let mem = super::gather_memory(&roots.project, &roots.global, true);
        let project = mem.project.expect("the adopted memory is in the index");
        assert!(
            project.contains("- [note](note.md) — an older memory"),
            "{project}"
        );
        assert!(!project.contains(hrdr_tools::CWD_MARKER_FILE), "{project}");
    }

    #[test]
    fn gather_memory_reads_bounded_index_per_scope() {
        use super::{
            gather_memory,
            read_memory_index,
        };
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("project");
        let glob = dir.path().join("global");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&glob).unwrap();
        // Both empty → nothing injected.
        assert!(gather_memory(&proj, &glob, false).is_empty());
        std::fs::write(proj.join("MEMORY.md"), "- project fact").unwrap();
        std::fs::write(glob.join("MEMORY.md"), "- global fact").unwrap();
        let mem = gather_memory(&proj, &glob, false);
        // Each scope is its own field now, so it can be its own prompt section —
        // global stays cached when the project index differs.
        assert!(mem.global.as_deref().unwrap().contains("global fact"));
        assert!(mem.project.as_deref().unwrap().contains("project fact"));
        // A huge index is bounded, with a pointer to read the rest.
        std::fs::write(proj.join("MEMORY.md"), "line\n".repeat(10_000)).unwrap();
        assert!(
            read_memory_index(&proj, false)
                .unwrap()
                .1
                .contains("truncated")
        );
        // A base override relocates both scopes under it (still scope subdirs).
        let over = dir.path().join("elsewhere");
        let roots = super::memory_dirs(std::path::Path::new("/home/x/proj"), Some(&over)).unwrap();
        let expected_parent = over.join("projects");
        assert_eq!(
            roots.project.parent(),
            Some(expected_parent.as_path()),
            "parent should be projects/"
        );
        assert_eq!(
            roots.project.file_name().and_then(|n| n.to_str()),
            Some("-home-x-proj"),
            "the plain slug names the project folder"
        );
        assert_eq!(roots.global, over.join("global"));
        // OKF-style `index.md` is recognized too (copy from either ecosystem).
        std::fs::remove_file(proj.join("MEMORY.md")).unwrap();
        std::fs::remove_file(glob.join("MEMORY.md")).unwrap();
        std::fs::write(glob.join("index.md"), "- okf global fact").unwrap();
        std::fs::write(proj.join("index.md"), "- okf project fact").unwrap();
        let mem = gather_memory(&proj, &glob, false);
        assert!(mem.global.as_deref().unwrap().contains("okf global fact"));
        assert!(mem.project.as_deref().unwrap().contains("okf project fact"));
    }

    /// A tool context shaped like a main agent's: the claimer is the closure
    /// `memory_dirs` builds, which the memory tools call on every access.
    fn claimed_context(dirs: &super::MemoryDirs, cwd: &str) -> hrdr_tools::ToolContext {
        let mut ctx = hrdr_tools::ToolContext::new(cwd);
        ctx.memory_project = Some(dirs.project.clone());
        ctx.memory_global = Some(dirs.global.clone());
        ctx.memory_project_marker = dirs.marker.clone();
        ctx.memory_project_legacy = dirs.legacy.clone();
        ctx.memory_project_claim = dirs.claim.clone();
        ctx
    }

    /// An empty `.cwd` marker in the plain project folder is repaired in place,
    /// not read as another cwd's: through the main agent's claimer, `memory_view`
    /// still sees the plain folder's memory and `memory_write` keeps it there.
    #[tokio::test]
    async fn an_empty_marker_is_repaired_through_the_claim_closure() {
        use hrdr_tools::Tool as _;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("memory");
        let projects = base.join("projects");
        let cwd = "/home/me/proj";
        let plain = projects.join("-home-me-proj");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join(hrdr_tools::CWD_MARKER_FILE), "").unwrap();
        std::fs::write(
            plain.join("note.md"),
            "---\nname: note\ndescription: an earlier memory\ntype: project\n---\n\nbody\n",
        )
        .unwrap();

        let roots = super::memory_dirs(std::path::Path::new(cwd), Some(&base)).unwrap();
        assert_eq!(roots.project, plain, "an empty marker counts as unclaimed");
        assert!(
            roots.claim.is_some(),
            "the main-agent context has a claimer"
        );
        let ctx = claimed_context(&roots, cwd);

        let view = hrdr_tools::MemoryViewTool
            .execute(serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert!(
            view.contains("- [note](note.md) — an earlier memory"),
            "{view}"
        );
        assert_eq!(
            std::fs::read_to_string(plain.join(hrdr_tools::CWD_MARKER_FILE)).unwrap(),
            "",
            "a read leaves the marker as it found it"
        );

        hrdr_tools::MemoryWriteTool
            .execute(
                serde_json::json!({"name": "second", "description": "d", "body": "b"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            plain.join("second.md").is_file(),
            "the write stays in the plain folder"
        );
        assert_eq!(
            std::fs::read_to_string(plain.join(hrdr_tools::CWD_MARKER_FILE)).unwrap(),
            cwd,
            "the write claims the plain folder and repairs its empty marker"
        );
        let hashed = plain.with_file_name(format!(
            "-home-me-proj-{}",
            &hrdr_llm::sha256_hex(cwd.as_bytes())[..16]
        ));
        assert!(!hashed.exists(), "no hash-suffixed sibling was created");
    }

    /// A colliding cwd that claims the plain folder after the context was built
    /// sends the memory tools to this cwd's hash-suffixed sibling: a read sees
    /// the sibling's empty scope (not the other cwd's memories) and a write
    /// lands there under this cwd's marker.
    #[tokio::test]
    async fn a_colliding_cwd_claim_moves_memory_tools_to_the_hashed_sibling() {
        use hrdr_tools::Tool as _;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("memory");
        let projects = base.join("projects");
        let cwd = "/home/me/proj";
        let other = "/home/me-proj";
        let plain = projects.join("-home-me-proj");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(
            plain.join("theirs.md"),
            "---\nname: theirs\ndescription: the other cwd's memory\ntype: project\n---\n\nbody\n",
        )
        .unwrap();

        let roots = super::memory_dirs(std::path::Path::new(cwd), Some(&base)).unwrap();
        assert_eq!(roots.project, plain);
        let ctx = claimed_context(&roots, cwd);
        // Between context creation and the tool calls, the colliding cwd claims
        // the plain folder.
        let claimed = crate::claim_project_dir_with(&projects, other, cfg!(windows)).unwrap();
        assert_eq!(claimed.path, plain);

        let view = hrdr_tools::MemoryViewTool
            .execute(serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert!(view.starts_with("(no project memory yet"), "{view}");
        assert!(
            !view.contains("theirs"),
            "the other cwd's memory is not this cwd's: {view}"
        );

        hrdr_tools::MemoryWriteTool
            .execute(
                serde_json::json!({"name": "mine", "description": "d", "body": "b"}),
                &ctx,
            )
            .await
            .unwrap();
        let hashed = plain.with_file_name(format!(
            "-home-me-proj-{}",
            &hrdr_llm::sha256_hex(cwd.as_bytes())[..16]
        ));
        assert!(
            hashed.join("mine.md").is_file(),
            "the write lands in the hashed sibling"
        );
        assert_eq!(
            std::fs::read_to_string(hashed.join(hrdr_tools::CWD_MARKER_FILE)).unwrap(),
            cwd
        );
        assert!(
            !plain.join("mine.md").exists(),
            "the other cwd's folder is untouched"
        );
        assert_eq!(
            std::fs::read_to_string(plain.join(hrdr_tools::CWD_MARKER_FILE)).unwrap(),
            other
        );
    }
}
