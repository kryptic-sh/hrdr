//! `Agent::new`: the tool set, sandbox, hooks, guardrails, client and first
//! system prompt of a new agent.

use super::model::{
    apply_chatgpt_model_capabilities,
    preflight_unnamed_model,
};
use super::notices::queue_notice_once;
use super::*;

/// The registered shell tool's name, if this build has one at all.
///
/// Presence-gated at registration (`bash`, then POSIX `sh`; on Windows only WSL
/// or Git Bash), so a machine with no usable shell registers none and a
/// read-only agent simply keeps the read tools. Asked of the registry rather
/// than hardcoded, so the two cannot disagree about what the tool is called.
fn shell_tool_names(tools: &ToolRegistry) -> Vec<String> {
    tools
        .defs()
        .into_iter()
        .map(|d| d.function.name)
        .filter(|n| tools.is_shell(n))
        .collect()
}

impl Agent {
    /// Construct an agent, seeding the system prompt for the default tool set.
    pub fn new(config: AgentConfig) -> Result<Self> {
        if let Some(cap) = config.max_cost
            && !crate::valid_max_cost(cap)
        {
            bail!("max_cost must be finite and non-negative");
        }
        // Filesystem confinement, derived once here for every agent — main, sub,
        // and revived alike all come through this constructor, so there is no
        // second place a mode could be decided (see `effective_sandbox`). Resolved
        // before the tool set is built so a jailed agent's registry probes for no
        // shell at all (`ToolRegistry::with_defaults_for`), and used below for the
        // tool set, the working tree's own instruction files, hooks, and whether
        // anything that spawns outside the sandbox (LSP, MCP) is allowed.
        let sandbox_mode = crate::config::effective_sandbox(config.sandbox, config.read_only);
        // Jail is a read-only posture for every agent, whatever its profile said:
        // one condition (`sandbox_mode`) decides every jailed gate below.
        let read_only = config.is_read_only();
        let mut tools = ToolRegistry::with_defaults_for(sandbox_mode);
        // The identity's endpoint is ADOPTED from the config, not re-derived: those
        // fields are what an earlier `resolve()` produced for this identity — at the
        // CLI edge, in a `task` override, in a sub-agent's inherited live endpoint —
        // possibly against a `[providers.*]` table this agent's config no longer
        // carries. Adopting keeps the agent talking to the endpoint it was handed;
        // it can no longer be a *different* provider's, because nothing but a
        // provider definition can name an endpoint.
        // The auth-derived endpoint switch is applied HERE, at the layer that can
        // read the stored OAuth credentials (`resolve`/`from_config` are pure and
        // cannot): a built-in `openai` with no resolved key but a stored OpenAI
        // OAuth credential becomes the ChatGPT/Codex endpoint (base_url + kind).
        // The client below is configured from this resolved value, not the raw
        // config fields, so it and `self.resolved` can never disagree.
        let resolved = oauth_derived(ResolvedModel::from_config(&config));
        preflight_unnamed_model(&resolved)?;
        let delegation_runtime = new_delegation_runtime(&config, &resolved);
        let registry = AgentRegistry::new();
        // This registry decides when a finished delegated run stops being
        // addressable and when its task stops waiting for one more prompt, so it
        // carries the config's sub-agent retention window from the start — the
        // same value the transcript sweep reads.
        registry.set_retention_window(config.subagent_retention_window());
        // A finished command's row is kept for `/background`, and for how long is
        // configuration too (`retention_command_purge_after`): the registry
        // carries it so a frontend reload can move it without re-building this
        // agent, and `drain_background` reads it from there.
        registry.set_command_retention_window(config.command_retention_window());
        tools.register(Arc::new(ModelsTool {
            runtime: Arc::clone(&delegation_runtime),
            available: available_models(&config, Some(config.model.provider().as_str())),
        }));
        tools.register(Arc::new(usage_report::AgentUsageTool {
            cache: config.provider_usage_cache.clone(),
        }));
        // Expose the `task` delegation tool unless disabled (or this *is* a
        // sub-agent). Registered before the system prompt is rendered so it's
        // listed for the model. The profile set (built-ins + discovered files +
        // config) is resolved by [`resolve_agent_profiles`].
        let mut agent_names: Vec<String> = Vec::new();
        let bg_handles: BgHandles = bg_handles();
        let subagent_slots: Arc<SubagentSlots> = Arc::new(SubagentSlots::default());
        // The session's spend lives on the registry a frontend reads, so the
        // figure it shows moves with every sub-agent's call, not only this
        // agent's. Only the session's agent accounts against its own
        // registry's pair: a delegated agent is handed its parent's, and the
        // pair on its own (unread) registry stays unused.
        let (cost_total, cost_partial) = registry.session_spend();
        // Post-edit diagnostics: the session's language servers. Custom
        // `[[lsp.servers]]` are consulted before the built-ins so they win for
        // their extensions. Built before the `task` tool so sub-agents share
        // the same warm set instead of spawning their own. `mode = "auto"`
        // hands the registry an idle window (it starts servers on first use and
        // stops them again); `mode = "on"` hands it none, so its pre-warmed
        // servers stay up. A jailed agent builds no registry at all: language
        // servers run outside the in-process guard (rust-analyzer executes build
        // scripts and proc macros), and no read-only tool could start one in
        // `auto` anyway.
        let lsp: Option<Arc<hrdr_tools::LspRegistry>> =
            (sandbox_mode != hrdr_tools::SandboxMode::Jail && config.lsp.is_enabled()).then(|| {
                let mut servers: Vec<hrdr_tools::LspServerConfig> = config
                    .lsp_servers
                    .iter()
                    .map(|s| hrdr_tools::LspServerConfig {
                        command: s.command.clone(),
                        args: s.args.clone(),
                        extensions: s.extensions.iter().map(|e| e.to_lowercase()).collect(),
                        initialization_options: s.initialization_options.clone(),
                    })
                    .collect();
                servers.extend(hrdr_tools::default_lsp_servers());
                Arc::new(hrdr_tools::LspRegistry::new(
                    config.cwd.clone(),
                    servers,
                    config.lsp_wait_secs,
                    config.lsp_idle_stop(),
                ))
            });
        // Pre-warm the project's language server(s) in the background so
        // indexing-heavy servers (rust-analyzer) overlap their warm-up with
        // the first prompt instead of missing the first edit's diagnostics.
        // Only `mode = "on"` does this: `auto` deliberately starts nothing
        // until an edit needs it. `try_current` keeps this a no-op outside a
        // runtime (sync tests). A jailed agent has no registry (`lsp` is
        // `None`), so nothing is pre-warmed or spawned for it.
        if config.lsp == LspMode::On
            && let Some(lsp) = &lsp
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let exts = project_lsp_extensions(&config.cwd);
            if !exts.is_empty() {
                let lsp = Arc::clone(lsp);
                handle.spawn(async move { lsp.pre_warm(&exts).await });
            }
        }
        // Warm the models.dev catalog so the `/model` selector has something to
        // list. It reads the cache synchronously (it builds its list on a
        // keypress) and never fetches, and every other consumer fetches only as a
        // side effect of needing one model's window — so on a fresh install the
        // cache could stay empty forever and the selector offer nothing but the
        // configured model. Session agent only (a delegated one shares the same
        // cache), backgrounded so it never delays first paint, and skipped without
        // a runtime (sync tests) so it never races the sync test suite.
        //
        // The same pass refreshes what each provider actually SERVES
        // (`provider_catalog`) — for every provider this machine is set up for,
        // not just the one in use, since `/model` offers them all. models.dev is
        // warmed unconditionally: it needs no credential, so it is the one list
        // that must land even for a user logged in to nothing.
        if !config.delegated && tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(provider_catalog::refresh_all(config.clone()));
        }
        if config.subagents {
            let profiles = resolve_agent_profiles(&config)?;
            agent_names = profiles.iter().map(|p| p.name.clone()).collect();
            let subagent_tool = SubagentTool::new_with_slots(
                subagent_base_config(&config),
                Arc::clone(&delegation_runtime),
                profiles,
                Arc::clone(&bg_handles),
                Arc::clone(&subagent_slots),
                Arc::clone(&cost_total),
                Arc::clone(&cost_partial),
                lsp.clone(),
                config.child_transcript_dir.clone(),
                registry.clone(),
            );
            tools.register(Arc::new(subagent_tool));
            // Background management tools: `agent_cancel` stops a running
            // sub-agent, `agent_release` drops a finished one's live state once
            // follow-up work is done, and `agent_peer_access` grants sibling
            // messaging. Instructions to a running or retained own sub-agent go
            // through the shared `session_message` tool (`target`:
            // `task#<id>`), not a separate steer tool; `@agent` is the *user*
            // steering — a different actor, not a replacement.
            //
            // What used to be here answered questions nobody asked. `task_list` and
            // `task_output`: the user watches each sub-agent's own pane live, and the
            // model gets results delivered automatically — `task_output`'s own
            // description said "you never need to poll". `task_transcript`: a finished
            // task reports back and its changes are in the tree, so the report says
            // what it claims and `git diff` says what it did; the delta between those
            // two IS the diagnosis signal. `task_revive`: a run that went wrong is
            // exactly a run whose context holds the wrong reasoning, and models anchor
            // on their own prior output — starting fresh with a better brief is
            // cheaper to reason about and likelier to work.
            // Main-to-own-sub-agent instructions go through `session_message`
            // (`target`: `task#<id>`), sharing the message tools both roles use.
            tools.register(Arc::new(TaskCancelTool {
                bg_handles: Arc::clone(&bg_handles),
                live: registry.clone(),
            }));
            tools.register(Arc::new(TaskReleaseTool {
                bg_handles: Arc::clone(&bg_handles),
                live: registry.clone(),
            }));
            if !config.narrowing.no_messaging {
                tools.register(Arc::new(TaskPeerAccessTool {
                    live: registry.clone(),
                }));
            }
        }
        // Memory: expose the memory tools (registered before scoping so a
        // read-only sub-agent drops the writers) and resolve their storage roots
        // (used for the `ctx` below and the auto-loaded index).
        // Prefer explicit roots (a delegated sub-agent inherits the parent's, so
        // it shares the repo's project memory instead of keying by its own,
        // possibly narrower, cwd); otherwise derive from cwd (the main agent's
        // path).
        let mem_dirs: Option<MemoryDirs> = (config.memory
            && sandbox_mode != hrdr_tools::SandboxMode::Jail)
            .then(|| match config.memory_roots.clone() {
                Some((project, global)) => Some(MemoryDirs {
                    project,
                    global,
                    marker: config.memory_project_marker.clone(),
                    legacy: config.memory_legacy.clone(),
                    claim: None,
                }),
                None => memory_dirs(&config.cwd, config.memory_dir.as_deref()),
            })
            .flatten();
        // Any agent may keep memories — a sub-agent is still an agent. What it
        // may *do* is bounded by its type and permissions, not by whether it
        // was delegated: `memory_write`, `memory_edit` and `memory_delete` are
        // write tools, so the read-only scoping below withholds them from a
        // read-only agent, which keeps the read-only `memory_view` and
        // `memory_search`.
        // The memory tools reach outside the sandbox by design, so in jail they
        // are not registered and the prompt carries no memory index.
        if config.memory && sandbox_mode != hrdr_tools::SandboxMode::Jail {
            tools.register(Arc::new(hrdr_tools::MemoryViewTool));
            tools.register(Arc::new(hrdr_tools::MemoryWriteTool));
            tools.register(Arc::new(hrdr_tools::MemoryEditTool));
            tools.register(Arc::new(hrdr_tools::MemoryDeleteTool));
            tools.register(Arc::new(hrdr_tools::MemorySearchTool));
        }
        if config.ask_user && !config.delegated {
            tools.register(Arc::new(hrdr_tools::AskTool::new(config.max_ask_options)));
        }
        // Interactive TUI only: the tool asks the frontend to restart the
        // session in place, so headless run/mcp/acp (which never set `rebirth`)
        // and sub-agents never register it.
        if config.rebirth && !config.delegated {
            tools.register(Arc::new(hrdr_tools::RebirthTool));
        }
        // Main agents get the role-aware message tools even without a frontend
        // starting cross-session messaging: they can always reach their own
        // sub-agents, and other sessions when the runtime is attached later.
        // Jailed agents get no message tools; sub-agents get theirs registered
        // when they are spawned, with the caller's registry key.
        if !config.delegated
            && sandbox_mode != hrdr_tools::SandboxMode::Jail
            && !config.narrowing.no_messaging
        {
            tools.register(Arc::new(crate::session_tools::SessionListTool {
                live: registry.clone(),
                caller: crate::session_tools::CallerRole::Main,
            }));
            tools.register(Arc::new(crate::session_tools::SessionMessageTool {
                live: registry.clone(),
                caller: crate::session_tools::CallerRole::Main,
                max_attachment_bytes: config.max_attachment_bytes,
            }));
        }
        // Nurture: session-scoped GitHub watch tools. A jailed agent gets none
        // (they reach the network through `gh` and persist state outside the
        // project), and a delegated sub-agent has no session watches of its
        // own.
        if !config.delegated && sandbox_mode != hrdr_tools::SandboxMode::Jail {
            tools.register(Arc::new(crate::nurture::NurtureArmTool::new()));
            tools.register(Arc::new(crate::nurture::NurturePollTool::new()));
            tools.register(Arc::new(crate::nurture::NurtureStatusTool));
            tools.register(Arc::new(crate::nurture::NurtureAckTool));
        }
        // **A jailed agent loads no instruction from the working tree.** Built-ins
        // plus the operator's own global config, nothing else. The trade that keeps
        // `AGENTS.md` loadable everywhere else — a project legitimately carries
        // instructions in it — evaporates here: jail's premise is that the repo's
        // authors are not trusted, so loading a file they wrote into the system
        // prompt hands the adversary the system prompt, and there is no second use
        // left to protect.
        //
        // Kept on the agent, because `refresh_system` re-runs both discoveries on
        // `/clear` and `set_cwd` — gate this in the constructor alone and a `set_cwd`
        // re-seeds exactly what construction excluded.
        let project_instructions = if sandbox_mode == hrdr_tools::SandboxMode::Jail {
            prompt::ProjectInstructions::Skip
        } else {
            prompt::ProjectInstructions::Load
        };
        let mut ctx = ToolContext::new(config.cwd.clone());
        ctx.narrowing = config.narrowing;
        ctx.nurture = config.nurture.clone();
        ctx.nurture_state_dir = crate::nurture::default_state_dir();
        if let Some(resolved) = &config.resolved_cwd {
            ctx.resolved_cwd = resolved.clone();
        }
        // Ids minted by this agent's tools come from its registry's counter —
        // the session's, for the agent a frontend or a headless run owns. A
        // delegated agent is re-pointed at its parent session's in
        // `attach_live`.
        ctx.ids = registry.ids();
        ctx.background_gate = registry.background_gate();
        ctx.unix_style_paths = config.unix_style_paths;
        ctx.lsp = lsp;
        let own_lsp = ctx.lsp.clone();
        // Commands: discovered here so the model can load one itself. The cell is
        // shared with the tool, so a `set_cwd` that finds a different project's
        // commands updates both the listing in the prompt and what the tool serves.
        // Registered before the read-only scoping below — `command` is read-only, so
        // an explorer keeps it; a profile with an explicit `tools:` allow-list that
        // omits it loses both the tool and the prompt section together.
        let discovered_commands = discover_commands(&config.cwd, project_instructions);
        let refused_command_notices =
            commands::refusal_notices(&discovered_commands.refused, config.unix_style_paths);
        let commands: commands::SharedCommands = Arc::new(Mutex::new(discovered_commands));
        tools.register(Arc::new(commands::CommandTool {
            commands: Arc::clone(&commands),
        }));
        // Skills: the same arrangement for the `SKILL.md` bundles — one shared cell
        // behind both the prompt listing and the `skill` tool, and read-only, so a
        // read-only explorer keeps it. The invalid bundles discovery reports are for
        // the frontends' picker; the agent carries only what it can actually load.
        // Discovered under `ctx.resolved_cwd`, the same root `refresh_system`
        // re-discovers from: a raw spelling that resolves differently (macOS
        // `/var`→`/private/var`, Windows `\\?\`) would make the refusal notices
        // differ from refresh's, and the first refresh would re-announce them.
        let discovered_skills = skills::discover_skills(&ctx.resolved_cwd, project_instructions);
        let refused_skill_notices =
            commands::refusal_notices(&discovered_skills.refused, config.unix_style_paths);
        let skills: skills::SharedSkills = Arc::new(Mutex::new(discovered_skills));
        let skill_tools: skills::SharedToolNames = Arc::new(Mutex::new(Vec::new()));
        tools.register(Arc::new(skills::SkillTool {
            skills: Arc::clone(&skills),
            available_tools: Arc::clone(&skill_tools),
        }));
        // Scope the tool set for a restricted sub-agent: an explicit allow-list
        // wins; else, for a read-only agent, the plain read-only set.
        if let Some(allow) = &config.allowed_tools {
            // A read-only agent's allow-list can only narrow its read-only set,
            // never add a write tool to it: `memory_write` writes outside every
            // sandbox root by design, so naming it on a read-only profile would
            // have been a write the "read-only" promise does not allow.
            let allow: Vec<String> = if read_only {
                let mut permitted = tools.read_only_names();
                permitted.extend(shell_tool_names(&tools));
                allow
                    .iter()
                    .filter(|name| permitted.contains(name))
                    .cloned()
                    .collect()
            } else {
                allow.clone()
            };
            tools.retain_only(&allow);
        } else if read_only {
            let mut keep = tools.read_only_names();
            // …plus a SHELL. A read-only agent is confined by
            // `effective_sandbox` (`SandboxMode::Read`), not by the absence of a
            // shell, and without one an `explorer` or `reviewer` agent cannot run
            // the one thing reviewing a change is mostly made of — `git log`,
            // `git blame`, `git diff` — nor a test, a linter, or any other
            // read-only command. It read whole files where a diff would have
            // done.
            //
            // The trade this makes, stated plainly because it is real: the
            // read-only guarantee now rests on the OS sandbox rather than on the
            // tool set. Where no OS sandbox is available — Windows, a macOS
            // without `sandbox-exec`, a Linux kernel without Landlock —
            // `NO_OS_SANDBOX_NOTICE` already says shell commands are not
            // confined, and on Landlock a read-mode agent degrades to
            // write-confinement. On those systems a read-only agent's shell can
            // write. The notices fire; nothing here silences them.
            keep.extend(shell_tool_names(&tools));
            tools.retain_only(&keep);
        }
        // …and `jail` caps whatever the above produced, LAST, because it is a
        // boundary rather than a preference: a profile's `tools:` list, a persona,
        // any future knob can narrow the set but none of them may widen it back.
        // The tools it removes are the ones that would make the confinement a
        // fiction — `web_fetch`/`web_search`/MCP run outside the sandbox entirely,
        // `task` launders work through a laxer child, `shell` spawns children the
        // in-process read guard cannot see into. See `JAIL_TOOLS`.
        if sandbox_mode == hrdr_tools::SandboxMode::Jail {
            tools.cap_to_jail_set();
        } else {
            // …and every other mode drops the tools that exist only for jail. They
            // are `shell`'s job everywhere a shell exists, and one call to it does
            // all of them better; carrying them costs a decision on every turn.
            tools.drop_jail_only_tools();
        }
        // Gate built-in skills on the tool set that survived scoping. The
        // required-tool metadata lives beside the embedded bundle, not in its
        // editable `SKILL.md`, so a jailed, restricted or allow-listed profile
        // never sees a skill naming tools it does not hold — and a local edit to
        // the extracted copy cannot change that.
        skills::gate_skills_for_tools(
            &mut skills
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            &skill_tools,
            &tools,
        );
        let delegation_enabled = tools.defs().iter().any(|d| d.function.name == "agent");
        if let Ok(mut runtime) = delegation_runtime.lock() {
            runtime.public.delegation_enabled = delegation_enabled;
        }
        // Every jailed agent gets its own isolated scratch and tool-output roots,
        // so one jailed agent cannot read a parent's or sibling's saved output or
        // scratch. Outside jail the process-wide roots stay in use.
        let isolated_dirs = (sandbox_mode == hrdr_tools::SandboxMode::Jail).then(|| {
            (
                hrdr_tools::isolated_scratch_dir(),
                hrdr_tools::isolated_tool_output_dir(),
            )
        });
        let (scratch, output) = isolated_dirs.clone().unwrap_or_else(|| {
            (
                hrdr_tools::session_scratch_dir().to_path_buf(),
                hrdr_tools::tool_output_dir(),
            )
        });
        let mut sandbox = hrdr_tools::SandboxPolicy::for_agent_with_dirs_resolved(
            sandbox_mode,
            &ctx.resolved_cwd,
            &config.sandbox_writable_roots,
            &scratch,
            &output,
        );
        // Wrapping defaults on in every mode. Outside jail config can turn it
        // off (`wrap_tool_results = false`); inside jail it stays on no matter
        // what config says, so a config file cannot silently remove the marking
        // from the one mode whose whole premise is that the content is hostile.
        sandbox.wrap_tool_results =
            sandbox_mode == hrdr_tools::SandboxMode::Jail || config.wrap_tool_results;
        if let Some((own_scratch, own_output)) = &isolated_dirs {
            ctx.scratch_dir = Some(own_scratch.clone());
            ctx.output_dir = Some(own_output.clone());
        }
        // The skill roots stay readable in EVERY mode, jail included. Jail is the
        // only mode that confines reads, and there a listing the agent cannot open
        // is worse than no listing at all: it names procedures, then refuses them.
        // Exactly the roots `discover_skills` walks (one definition, so the grant
        // cannot drift from the discovery), and read access only — a bundled
        // `scripts/` gets no execution privilege from this.
        sandbox.allow_read(skills::skill_dirs(&ctx.resolved_cwd, project_instructions));
        // No git lock and no network confinement, for anybody. An agent working in
        // the user's project — main or delegated — is assumed to have authority
        // over that project: it commits, it pushes, it fetches dependencies. The
        // sandbox stops it reaching *outside* the project, and nothing else.
        //
        // The lock that used to sit here refused the *file tools* a write that
        // `shell` walked straight around, so it stopped the honest path only.
        // Coordination between concurrent writers is a prompt rule and the
        // one-writer-per-tree guard, not a mount.
        //
        // The network denial that used to sit here was never a boundary either: a
        // delegated agent reports to an agent that *does* have a network, so
        // injected text reaching a sub-agent propagates to the parent through its
        // report and the parent can curl. It bought one hop of latency, not
        // containment.
        ctx.sandbox = Arc::new(sandbox);
        ctx.max_output = config.tool_max_bytes;
        ctx.max_output_lines = config.tool_max_lines;
        if let Some(dirs) = &mem_dirs {
            ctx.memory_project = Some(dirs.project.clone());
            ctx.memory_global = Some(dirs.global.clone());
            ctx.memory_project_marker = dirs.marker.clone();
            ctx.memory_project_legacy = dirs.legacy.clone();
            ctx.memory_project_claim = dirs.claim.clone();
        }
        let mut event_hooks = Vec::new();
        let hooks_disabled_in_jail = crate::hooks_off_in_jail(sandbox_mode, &config.hooks);
        if !hooks_disabled_in_jail && !config.hooks.is_empty() {
            // Entries with an `event` are lifecycle hooks; the rest are
            // post-edit file hooks. Invalid globs and unknown event names are
            // skipped (lenient, like the rest of config). In jail neither family
            // is registered: hooks run outside the sandbox with the open folder
            // as their working directory, so an untrusted checkout's Makefile or
            // script would run.
            let mut file_hooks = Vec::new();
            for h in &config.hooks {
                if let Some(event) = &h.event {
                    if let Some(event) = hrdr_tools::HookEvent::parse(event) {
                        event_hooks.push(hrdr_tools::EventHook {
                            event,
                            on: h.on.clone(),
                            run: h.run.clone(),
                            timeout_secs: h
                                .timeout_secs
                                .unwrap_or(hrdr_tools::DEFAULT_HOOK_TIMEOUT_SECS),
                        });
                    }
                    continue;
                }
                let glob = match &h.glob {
                    Some(g) => match glob::Pattern::new(g) {
                        Ok(p) => Some(p),
                        Err(_) => continue,
                    },
                    None => None,
                };
                file_hooks.push(hrdr_tools::Hook {
                    on: h.on.clone(),
                    glob,
                    run: h.run.clone(),
                    timeout_secs: h
                        .timeout_secs
                        .unwrap_or(hrdr_tools::DEFAULT_HOOK_TIMEOUT_SECS),
                });
            }
            if !file_hooks.is_empty() {
                ctx.hooks = Arc::new(file_hooks);
            }
        }
        let event_hooks = Arc::new(event_hooks);
        // User guardrails layer on top of the built-in set. An invalid regex is
        // skipped rather than fatal (lenient, like the rest of config parsing) —
        // but never silently: a rule the user believes is enforcing something,
        // and which is not there, is worse than no rule at all. Each rejected
        // pattern is kept, queued below as a startup notice and listed by
        // `/guardrails` (see [`Agent::guardrail_specs`]) as not active.
        let mut invalid_guardrails: Vec<(String, String)> = Vec::new();
        if !config.guardrails.is_empty() {
            let mut rails = hrdr_tools::default_guardrails();
            for g in &config.guardrails {
                match hrdr_tools::Guardrail::new(&g.pattern, &g.message) {
                    Ok(rail) => rails.push(rail),
                    Err(e) => invalid_guardrails.push((
                        g.pattern.clone(),
                        // `regex::Error` renders as several lines with a caret
                        // under the offending byte; flattened it still names the
                        // pattern and the syntax problem, and fits a notice line.
                        e.to_string()
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" "),
                    )),
                }
            }
            ctx.guardrails = Arc::new(rails);
        }
        let project_docs = gather_agent_docs(&config.cwd, project_instructions);
        let project_docs_changed = false;
        let memory = mem_dirs
            .as_ref()
            .map(|dirs| gather_memory(&dirs.project, &dirs.global, config.unix_style_paths))
            .unwrap_or_default();
        let subagent_limits = prompt::SubagentLimits {
            read_only: config.max_readonly_subagents,
            write: config.max_write_subagents,
        };
        // Discover the project's gate once, here, and hand the same value to
        // both consumers: the prompt section that tells the model what to run,
        // and the ledger that notices when it did not. Two discoveries could
        // disagree, and a prompt naming one bar while the note measured another
        // would be worse than having neither.
        let gate = Arc::new(prompt::project_gate(&config.cwd, project_instructions));
        ctx.verification
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_gate((*gate).clone());
        let (system, system_cache_split) = build_system_prompt(
            &tools,
            &config.cwd,
            &project_docs,
            &memory,
            &commands
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .commands
                .clone(),
            &skills
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .skills
                .clone(),
            config.agent_prompt.as_deref(),
            config.delegated,
            &ctx.sandbox,
            subagent_limits,
            &gate,
            config.unix_style_paths,
        )?;

        // Configure the client from the (possibly auth-switched) resolved model,
        // not the raw config fields — so an OAuth `openai` talks to the Codex
        // endpoint, and the client's endpoint/headers match `self.resolved`.
        let cache_mode = resolve_cache_mode(config.prompt_cache.as_deref(), resolved.base_url());
        let provider_name = resolved.reference().provider().as_str().to_string();
        let mut client = Client::new(
            resolved.base_url().to_string(),
            resolved.api_key().map(str::to_string),
            resolved.reference().model().to_string(),
        )
        .with_cache(cache_mode);
        // The provider's shared admission gate: a policy from its
        // `[providers.<name>]` entry (or the hosted default), keyed per provider
        // so every agent on it — this one, its sub-agents, compaction — queues
        // through the one gate while a local provider is never throttled.
        client.set_provider_pacing(
            Some(provider_name.clone()),
            provider_gate_policy(&config.providers, &provider_name, resolved.base_url()),
        );
        // A ChatGPT OAuth access token is refreshed into a new key mid-session:
        // key its gate on the provider and endpoint, not the token, so a
        // refresh keeps the provider's cool-down and pacing.
        client.set_oauth_key_rotates(resolved.is_codex_oauth() || resolved.is_chatgpt_plan());
        client.set_chatgpt_plan(resolved.is_chatgpt_plan());
        if let Some(t) = config.temperature {
            client = client.with_temperature(t);
        }
        client.set_effort(config.effort.clone());
        client.set_params(hrdr_llm::RequestParams {
            max_tokens: config.max_tokens,
            top_p: config.top_p,
            seed: config.seed,
            stop: config.stop.clone(),
            include_usage: config.stream_usage,
        });
        client.set_headers(resolved.headers().to_vec());
        apply_chatgpt_model_capabilities(&mut client, &resolved);
        client.set_system_cache_split(system_cache_split);
        // The per-attachment ceiling belongs to the user, not to the identity:
        // it stays put across a `/model` switch (unlike the endpoint, key and
        // headers reset in `set_model_ref`), so it is set once, here.
        client.set_max_attachment_bytes(config.max_attachment_bytes);
        // One key for this agent's whole conversation — see the field docs and
        // `new_prompt_cache_key`. Set unconditionally: the client only puts it on
        // the wire for the two OpenAI-shaped backends, so there is nothing to gate
        // on here, and gating would just be another way to forget it.
        let prompt_cache_key = new_prompt_cache_key();
        client.set_prompt_cache_key(Some(prompt_cache_key.clone()));
        // One gateway session id per conversation, mirroring the prompt-cache
        // key just above: minted here so every agent — headless or delegated,
        // or a main agent before its frontend has reserved a durable session —
        // still sends `x-opencode-session` (OpenCode) and
        // `CommandCode-Session-Id` (Command Code), which both gateways require.
        // The frontend overwrites it with the durable id once one is reserved
        // (see `Agent::set_session_id`).
        let session_id = new_prompt_cache_key();
        client.set_session_id(Some(session_id.clone()));
        // The same id is what a memory written by this session carries as its
        // `origin`, so a file can be traced back to the session that created it.
        ctx.session_id = Some(session_id.clone());
        client.set_api_version(resolved.api_version().map(str::to_string));
        client.set_cache_ttl_1h(config.prompt_cache_ttl.as_deref().map(str::trim) == Some("1h"));
        client.set_timeout(
            config
                .request_timeout
                .filter(|seconds| *seconds > 0)
                .map(std::time::Duration::from_secs),
        );
        client.set_stream_timeouts(hrdr_llm::StreamTimeouts {
            ttfb: config
                .stream_ttfb_timeout_secs
                .filter(|seconds| *seconds > 0)
                .map(std::time::Duration::from_secs),
            idle: config
                .stream_idle_timeout_secs
                .filter(|seconds| *seconds > 0)
                .map(std::time::Duration::from_secs),
        });

        // Is the model we are about to run on even a model? Network-free, from the
        // catalogs already on disk — see `preflight_notices`. Queued rather than
        // printed: a line on stderr is invisible under a TUI, and a sub-agent has no
        // stderr anyone reads.
        let mut pending_notices = Vec::new();
        let mut announced_notices = HashSet::new();
        for notice in preflight_notices(&config.providers, &resolved) {
            queue_notice_once(&mut pending_notices, &mut announced_notices, notice);
        }
        // An `AGENTS.md` hrdr found and did not load is a user instruction silently
        // missing from the prompt — the same channel carries it, for the same reason.
        for skip in &project_docs.skipped {
            queue_notice_once(
                &mut pending_notices,
                &mut announced_notices,
                skip.notice(config.unix_style_paths),
            );
        }
        // A project command or skill refused for claiming a built-in's name is a
        // file the user wrote that hrdr will not offer — the same channel, for
        // the same reason: stderr is invisible under the TUI.
        for notice in refused_command_notices
            .into_iter()
            .chain(refused_skill_notices)
        {
            queue_notice_once(&mut pending_notices, &mut announced_notices, notice);
        }
        // A `[[guardrails]]` entry whose regex does not compile blocks nothing,
        // and from the outside that is indistinguishable from a rule that is
        // working — the same channel, for the same reason.
        for (pattern, err) in &invalid_guardrails {
            queue_notice_once(
                &mut pending_notices,
                &mut announced_notices,
                format!(
                    "guardrail: `{pattern}` is not a valid regex, so this `[[guardrails]]` rule is \
                     NOT in effect and the commands you meant it to block are allowed — {err}"
                ),
            );
        }
        // An agent whose profile declared a mode different from the session's
        // says what actually governs it, and a write-capable or read-only agent
        // says which step raised or lowered the mode after that — one pure
        // function picks the one notice, naming only steps that applied.
        if let Some(notice) = crate::config::sandbox_notice(
            config.session_sandbox,
            config.declared_sandbox,
            config.sandbox,
            read_only,
            config.delegated,
            sandbox_mode,
            config.sandbox_flag.is_some(),
        ) {
            queue_notice_once(&mut pending_notices, &mut announced_notices, notice);
        }
        // A delegated sub-agent never calls `connect_mcp` (the session's agent
        // does), so its own notice that configured hooks are off in jail is
        // queued with its other notices instead, and reaches its transcript.
        if config.delegated && hooks_disabled_in_jail {
            queue_notice_once(
                &mut pending_notices,
                &mut announced_notices,
                HOOKS_OFF_IN_JAIL_NOTICE.to_string(),
            );
        }

        // The window this agent works against, decided once, here: a configured
        // window wins, otherwise the one its identity derives — network-free, since
        // resolving the identity above already looked it up.
        //
        // Eager on purpose. It is published to this agent's registry entry the
        // moment a frontend attaches (`publish_chrome`), so every agent's context
        // gauge can draw before its first turn. Deriving it lazily meant the
        // delegation path had to compute a window of its own to fill a delegated
        // agent's gauge, while the session's own agent — whose frontend seeded the
        // entry with zeroed counters — showed a bare number until its first reply.
        let context_window = config.context_window.or_else(|| resolved.context_window());
        let shell_failure_note =
            crate::shell_failure_note::ShellFailureNote::for_agent(&tools, config.delegated);
        Ok(Self {
            client,
            prompt_cache_key,
            plan_account: Default::default(),
            #[cfg(test)]
            plan_sign_in_for_test: None,
            session_id,
            resolved,
            providers: config.providers,
            pending_notices,
            announced_notices,
            hooks_disabled_in_jail,
            invalid_guardrails,
            delegation_runtime,
            registry,
            stamp: Arc::new(StampSource::new()),
            live_home: None,
            delegated: config.delegated,
            read_only,
            allowed_tools: config.allowed_tools.clone(),
            sandbox_mode,
            sandbox_extras: config.sandbox_writable_roots,
            wrap_tool_results_config: config.wrap_tool_results,
            isolated_dirs,
            subagent_limits,
            gate,
            last_prompt_tokens: None,
            last_turn_end: TurnEndReason::Completed,
            shell_failure_note,
            last_request_at: None,
            cache_compacted_at: None,
            cache_ttl_override: None,
            prompt_cache: config.prompt_cache,
            tools,
            ctx,
            messages: Arc::new(vec![ChatMessage::system(system)]),
            max_steps: config.max_steps,
            goal_nudge_timeout_secs: config.goal_nudge_timeout_secs,
            memory_nudge_timeout_secs: config.memory_nudge_timeout_secs,
            retry_policy: config.retry,
            auto_compact: config.auto_compact,
            auto_compact_size: config.auto_compact_size,
            auto_compact_size_noted: None,
            compaction_reserved: config.compaction_reserved,
            context_window,
            // Answered already, unless the identity had nothing to say — in which
            // case a later `ensure_context_window` may still find something.
            context_window_probed: context_window.is_some(),
            self_compact_failed_at: None,
            compaction_memory_nudge: None,
            unsupported_params: Vec::new(),
            tool_syntax_warned: false,
            todo_turn: 0,
            todo_completed_at: HashMap::new(),
            todo_ttl: config.todo_ttl,
            lsp_mode: config.lsp,
            lsp_idle_secs: config.lsp_idle_secs,
            compaction_tail_turns: config.compaction_tail_turns,
            preserve_recent_tokens: config.preserve_recent_tokens,
            project_instructions,
            project_docs,
            project_docs_changed,
            mcp_configs: config.mcp,
            mcp_connected: false,
            servers: Default::default(),
            own_lsp,
            agent_prompt: config.agent_prompt,
            memory_enabled: config.memory && sandbox_mode != hrdr_tools::SandboxMode::Jail,
            memory_dir: config.memory_dir,
            memory_roots: config.memory_roots,
            agent_names,
            commands,
            skills,
            skill_tools,
            bg_handles,
            subagent_slots,
            cost_total,
            cost_partial,
            cost_rates: None,
            max_cost: config.max_cost,
            allow_unpriced: config.allow_unpriced,
            event_hooks,
            acp_session: None,
            acp_quota: Default::default(),
            pending_acp_resume: None,
            acp_client_override: None,
        })
    }
}
