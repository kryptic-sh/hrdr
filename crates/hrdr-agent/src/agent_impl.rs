use super::*;

/// Queue `notice` once per conversation: an exact text already announced is not
/// repeated, while a changed notice (another folder, another size) is new.
fn queue_notice_once(pending: &mut Vec<String>, announced: &mut HashSet<String>, notice: String) {
    if announced.insert(notice.clone()) {
        pending.push(notice);
    }
}

fn apply_chatgpt_model_capabilities(client: &mut Client, resolved: &ResolvedModel) {
    let metadata = resolved
        .is_codex_oauth()
        .then(|| chatgpt_models::cached_model(resolved.reference().model()))
        .flatten();
    apply_chatgpt_model_capabilities_from(client, resolved, metadata);
}

pub(crate) fn apply_chatgpt_model_capabilities_from(
    client: &mut Client,
    resolved: &ResolvedModel,
    metadata: Option<ChatGptModel>,
) {
    let metadata = resolved.is_codex_oauth().then(|| {
        metadata.or_else(|| chatgpt_models::builtin_protocol_metadata(resolved.reference().model()))
    });
    let metadata = metadata.flatten();
    client.set_responses_lite(
        metadata
            .as_ref()
            .is_some_and(|model| model.use_responses_lite),
    );
    client.set_input_modalities(
        metadata
            .as_ref()
            .map(|model| model.input_modalities.clone()),
    );
    client.set_ultra_effort_override(metadata.and_then(|model| model.multi_agent_reasoning_effort));
}

fn preflight_unnamed_model(resolved: &ResolvedModel) -> Result<()> {
    if resolved.reference().model() != UNNAMED_MODEL {
        return Ok(());
    }

    let backend = match Client::backend_for(resolved.base_url()) {
        Backend::Anthropic => "Anthropic Messages",
        Backend::Codex => "ChatGPT/Codex Responses",
        Backend::OpenAi => return Ok(()),
    };
    bail!(
        "provider `{}` uses the native {backend} backend; choose an explicit model instead of `{UNNAMED_MODEL}`",
        resolved.reference().provider()
    );
}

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
            && (!cap.is_finite() || cap < 0.0)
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
            tools.register(Arc::new(TaskPeerAccessTool {
                live: registry.clone(),
            }));
        }
        // Memory: expose the memory tools (registered before scoping so a
        // read-only sub-agent drops the writers) and resolve their storage roots
        // (used for the `ctx` below and the auto-loaded index).
        // Prefer explicit roots (a delegated sub-agent inherits the parent's, so
        // it shares the repo's project memory instead of keying by its own,
        // possibly narrower, cwd); otherwise derive from cwd (the main agent's
        // path).
        let mem_dirs = config
            .memory
            .then(|| {
                config
                    .memory_roots
                    .clone()
                    .or_else(|| memory_dirs(&config.cwd, config.memory_dir.as_deref()))
            })
            .flatten();
        // Any agent may keep memories — a sub-agent is still an agent. What it
        // may *do* is bounded by its type and permissions, not by whether it
        // was delegated: `memory_write`, `memory_edit` and `memory_delete` are
        // write tools, so the read-only scoping below withholds them from a
        // read-only agent, which keeps the read-only `memory_view` and
        // `memory_search`.
        if config.memory {
            tools.register(Arc::new(hrdr_tools::MemoryViewTool));
            tools.register(Arc::new(hrdr_tools::MemoryWriteTool));
            tools.register(Arc::new(hrdr_tools::MemoryEditTool));
            tools.register(Arc::new(hrdr_tools::MemoryDeleteTool));
            tools.register(Arc::new(hrdr_tools::MemorySearchTool));
        }
        if config.ask_user && !config.delegated {
            tools.register(Arc::new(hrdr_tools::AskTool::new(config.max_ask_options)));
        }
        // Main agents get the role-aware message tools even without a frontend
        // starting cross-session messaging: they can always reach their own
        // sub-agents, and other sessions when the runtime is attached later.
        // Jailed agents get no message tools; sub-agents get theirs registered
        // when they are spawned, with the caller's registry key.
        if !config.delegated && sandbox_mode != hrdr_tools::SandboxMode::Jail {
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
        // Commands: discovered here so the model can load one itself. The cell is
        // shared with the tool, so a `set_cwd` that finds a different project's
        // commands updates both the listing in the prompt and what the tool serves.
        // Registered before the read-only scoping below — `command` is read-only, so
        // an explorer keeps it; a profile with an explicit `tools:` allow-list that
        // omits it loses both the tool and the prompt section together.
        let commands: commands::SharedCommands = Arc::new(Mutex::new(discover_commands(
            &config.cwd,
            project_instructions,
        )));
        tools.register(Arc::new(commands::CommandTool {
            commands: Arc::clone(&commands),
        }));
        // Skills: the same arrangement for the `SKILL.md` bundles — one shared cell
        // behind both the prompt listing and the `skill` tool, and read-only, so a
        // read-only explorer keeps it. The invalid bundles discovery reports are for
        // the frontends' picker; the agent carries only what it can actually load.
        let skills: skills::SharedSkills = Arc::new(Mutex::new(
            skills::discover_skills(&config.cwd, project_instructions).skills,
        ));
        tools.register(Arc::new(skills::SkillTool {
            skills: Arc::clone(&skills),
        }));
        // Scope the tool set for a restricted sub-agent: an explicit allow-list
        // wins; else, for a read-only agent, the plain read-only set.
        if let Some(allow) = &config.allowed_tools {
            // A read-only agent's allow-list can only narrow its read-only set,
            // never add a write tool to it: `memory_write` writes outside every
            // sandbox root by design, so naming it on a read-only profile would
            // have been a write the "read-only" promise does not allow.
            let allow: Vec<String> = if config.read_only {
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
        } else if config.read_only {
            let mut keep = tools.read_only_names();
            // …plus a SHELL. A read-only agent is confined by
            // `effective_sandbox` (`SandboxMode::Read`), not by the absence of a
            // shell, and without one an `explore` or `review` agent cannot run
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
        let delegation_enabled = tools.defs().iter().any(|d| d.function.name == "agent");
        if let Ok(mut runtime) = delegation_runtime.lock() {
            runtime.public.delegation_enabled = delegation_enabled;
        }
        let mut ctx = ToolContext::new(config.cwd.clone());
        // Ids minted by this agent's tools come from its registry's counter —
        // the session's, for the agent a frontend or a headless run owns. A
        // delegated agent is re-pointed at its parent session's in
        // `attach_live`.
        ctx.ids = registry.ids();
        ctx.unix_style_paths = config.unix_style_paths;
        ctx.lsp = lsp;
        let mut sandbox = hrdr_tools::SandboxPolicy::for_agent(
            sandbox_mode,
            &config.cwd,
            &config.sandbox_writable_roots,
        );
        // Config can turn the untrusted-content envelope on outside jail, but never
        // off inside it: `for_agent` already set it for the mode, and this only ever
        // ORs. A knob that could switch it off in jail would let a config file
        // silently remove the marking from the one mode whose whole premise is that
        // the content is hostile.
        sandbox.wrap_tool_results |= config.wrap_tool_results;
        // The skill roots stay readable in EVERY mode, jail included. Jail is the
        // only mode that confines reads, and there a listing the agent cannot open
        // is worse than no listing at all: it names procedures, then refuses them.
        // Exactly the roots `discover_skills` walks (one definition, so the grant
        // cannot drift from the discovery), and read access only — a bundled
        // `scripts/` gets no execution privilege from this.
        sandbox.allow_read(skills::skill_dirs(&config.cwd, project_instructions));
        // No git lock and no network confinement, for anybody. An agent working in
        // the user's project — main or delegated — is assumed to have authority
        // over that project: it commits, it pushes, it fetches dependencies. The
        // sandbox stops it reaching *outside* the project, and nothing else.
        //
        // The lock that used to sit here refused the *file tools* a write that
        // `shell` walked straight around, so it stopped the honest path only.
        // Coordination between concurrent writers is a prompt rule (and the default
        // cap of one write sub-agent), not a mount.
        //
        // The network denial that used to sit here was never a boundary either: a
        // delegated agent reports to an agent that *does* have a network, so
        // injected text reaching a sub-agent propagates to the parent through its
        // report and the parent can curl. It bought one hop of latency, not
        // containment.
        ctx.sandbox = Arc::new(sandbox);
        ctx.max_output = config.tool_max_bytes;
        ctx.max_output_lines = config.tool_max_lines;
        if let Some((proj, glob)) = &mem_dirs {
            ctx.memory_project = Some(proj.clone());
            ctx.memory_global = Some(glob.clone());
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
            .map(|(p, g)| gather_memory(p, g, config.unix_style_paths))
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
            &commands.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            &skills.lock().unwrap_or_else(|p| p.into_inner()).clone(),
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
        let mut client = Client::new(
            resolved.base_url().to_string(),
            resolved.api_key().map(str::to_string),
            resolved.reference().model().to_string(),
        )
        .with_cache(cache_mode);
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
        client.set_api_version(resolved.api_version().map(str::to_string));
        client.set_cache_ttl_1h(config.prompt_cache_ttl.as_deref().map(str::trim) == Some("1h"));
        client.set_timeout(
            config
                .request_timeout
                .filter(|seconds| *seconds > 0)
                .map(std::time::Duration::from_secs),
        );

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
            config.read_only,
            config.delegated,
            sandbox_mode,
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
            session_id,
            resolved,
            providers: config.providers,
            pending_notices,
            announced_notices,
            hooks_disabled_in_jail,
            invalid_guardrails,
            delegation_runtime,
            registry,
            live_home: None,
            delegated: config.delegated,
            read_only: config.read_only,
            allowed_tools: config.allowed_tools.clone(),
            sandbox_mode,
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
            mcp_clients: Vec::new(),
            agent_prompt: config.agent_prompt,
            memory_enabled: config.memory,
            memory_dir: config.memory_dir,
            memory_roots: config.memory_roots,
            agent_names,
            commands,
            skills,
            bg_handles,
            subagent_slots,
            cost_total,
            cost_partial,
            cost_rates: None,
            max_cost: config.max_cost,
            allow_unpriced: config.allow_unpriced,
            event_hooks,
            acp_session: None,
            pending_acp_resume: None,
            acp_client_override: None,
        })
    }

    /// Names of the sub-agents this agent can delegate to (for `@name` mention
    /// routing in the frontend). Empty when delegation is disabled.
    pub fn agent_names(&self) -> &[String] {
        &self.agent_names
    }

    /// Connect to the configured `[[mcp]]` servers, registering each server's
    /// tools (namespaced `<name>_<tool>`) into the tool set and re-rendering the
    /// system prompt so they're listed. Resilient: a server that fails to start
    /// or handshake is skipped. Returns one human-readable status line per
    /// server (for the frontend to surface). In `jail` nothing is started or
    /// connected; it returns the jail notices — one when an enabled server is
    /// configured, and for the session's agent one when hooks are configured
    /// and turned off (a delegated agent queues that notice in its own
    /// `pending_notices`) — and nothing when neither applies. Call once, after
    /// [`Self::new`], before the first turn; a second call is a no-op (guarded
    /// by `mcp_connected`, while `mcp_configs` stays intact for ACP forwarding).
    pub async fn connect_mcp(&mut self) -> Vec<String> {
        if self.mcp_connected {
            return Vec::new();
        }
        self.mcp_connected = true;
        // A jailed agent runs no MCP server: stdio servers are child processes
        // outside the sandbox and `url` servers are remote, and their tools would
        // sit outside the jail set. Language servers run with the checkout as
        // their working directory; a stdio MCP server inherits hrdr's process
        // working directory and a `url` server has none. One notice says so when
        // an enabled server was configured; nothing at all when none was. The
        // hooks notice rides back with it (same jail startup channel) and is
        // produced from the same condition `Agent::new` used to decide hooks.
        if self.sandbox_mode == hrdr_tools::SandboxMode::Jail {
            let mut notices = Vec::new();
            if self.mcp_configs.iter().any(|c| !c.disabled) {
                notices.push(MCP_OFF_IN_JAIL_NOTICE.to_string());
            }
            if self.hooks_disabled_in_jail && !self.delegated {
                notices.push(HOOKS_OFF_IN_JAIL_NOTICE.to_string());
            }
            return notices;
        }
        let configs = self.mcp_configs.clone();
        let mut notices = Vec::new();
        for cfg in &configs {
            if cfg.disabled {
                continue;
            }
            let pairs = |m: &HashMap<String, String>| -> Vec<(String, String)> {
                m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            };
            // Transport: `url` → HTTP (Streamable, or legacy SSE when
            // `transport = "sse"`), else `command` → stdio.
            let connected = match (&cfg.url, &cfg.command) {
                (Some(url), _) if cfg.transport.as_deref() == Some("sse") => {
                    hrdr_tools::McpClient::connect_sse(&cfg.name, url, &pairs(&cfg.headers)).await
                }
                (Some(url), _) => {
                    hrdr_tools::McpClient::connect_http(&cfg.name, url, &pairs(&cfg.headers)).await
                }
                (None, Some(cmd)) => {
                    hrdr_tools::McpClient::connect_stdio(
                        &cfg.name,
                        cmd,
                        &cfg.args,
                        &pairs(&cfg.env),
                    )
                    .await
                }
                (None, None) => {
                    notices.push(format!("MCP '{}' skipped: no `command` or `url`", cfg.name));
                    continue;
                }
            };
            match connected {
                Ok((client, tools)) => {
                    // Exposed names are sanitized and namespaced, so two
                    // different tools can land on one (`fs/read` and `fs_read`,
                    // or server `a_b`'s `c` and server `a`'s `b_c`), or on a
                    // built-in. The first keeps the name; the rest are refused
                    // aloud rather than replacing it.
                    let mut n = 0;
                    let mut refused = Vec::new();
                    for t in tools {
                        let name = t.name();
                        if self.tools.register_new(t) {
                            n += 1;
                        } else {
                            refused.push(format!("`{name}`"));
                        }
                    }
                    self.mcp_clients.push(client);
                    notices.push(format!(
                        "MCP '{}': connected ({n} tool{})",
                        cfg.name,
                        if n == 1 { "" } else { "s" }
                    ));
                    if !refused.is_empty() {
                        notices.push(format!(
                            "MCP '{}': skipped {} — the name is already taken by another tool",
                            cfg.name,
                            refused.join(", ")
                        ));
                    }
                }
                Err(e) => notices.push(format!("MCP '{}' failed: {e}", cfg.name)),
            }
        }
        // New tools changed the set the model is told about — rebuild the prompt.
        if !self.mcp_clients.is_empty() {
            self.refresh_system();
        }
        notices
    }

    /// The gathered `AGENTS.md` project instructions for the current cwd, if any.
    /// Whether the project docs re-read by the last [`Self::clear`] / [`Self::set_cwd`]
    /// differ from the ones that were in the prompt.
    ///
    /// A running conversation is not re-seeded with a changed `AGENTS.md` by a
    /// turn's own bookkeeping: the agent that edited the file already has the
    /// change in its context, and re-injecting it would say the same thing twice.
    /// Compaction re-seeds it (and deliberately does not raise this flag), as does
    /// a `/cwd` switch. A new conversation (`/new`) starts from whatever is on disk
    /// now, and this is how a frontend knows to mention it.
    pub fn project_docs_changed(&self) -> bool {
        self.project_docs_changed
    }

    pub fn project_docs(&self) -> Option<&str> {
        self.project_docs.project.as_deref()
    }

    /// **Whether this session may read project-scoped instruction files at all**
    /// — the single source of truth for that question, for the agent and for
    /// every frontend.
    ///
    /// Derived once in [`Self::new`] from the effective sandbox mode (a jailed
    /// session gets [`ProjectInstructions::Skip`]) and fixed for the agent's
    /// life, so it is safe to read once and keep. A frontend that discovers
    /// commands or skills for its own `:name` completion, picker or send path
    /// **must** pass this value to [`discover_commands`] / [`discover_skills`]
    /// rather than deciding for itself: re-deriving the rule is how the two
    /// answers drift, and the frontend's is the one the user types into.
    pub fn project_instructions(&self) -> prompt::ProjectInstructions {
        self.project_instructions
    }

    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Reset the conversation to a fresh state — as if the agent was just
    /// constructed for the current cwd. Drops all history and **re-reads
    /// `AGENTS.md`**, so an updated or removed project-instructions file is
    /// reflected (the old system prompt is not kept around).
    ///
    /// Also aborts any running background sub-agent tasks so stale results from
    /// a previous session don't land in the new conversation, and removes all
    /// background-registry / background live-subagent entries from the previous
    /// session.
    ///
    /// The new conversation starts having announced nothing: its announced
    /// notices are cleared, so a skipped file is announced to it again.
    pub fn clear(&mut self) {
        self.abort_background_tasks();
        Arc::make_mut(&mut self.messages).clear();
        self.reset_session_cost();
        self.announced_notices.clear();
        self.refresh_system();
        // A fresh conversation deserves a fresh chance at proactive compaction —
        // whatever made the summarizer fail belonged to the old history (or was
        // transient), not to this agent for the rest of the session.
        self.self_compact_failed_at = None;
        // A cleared conversation is a NEW conversation: it must not keep the
        // previous one's gateway session id (OpenCode / Command Code), or the
        // gateway would group two unrelated conversations together.
        self.session_id = new_prompt_cache_key();
        self.client.set_session_id(Some(self.session_id.clone()));
        self.acp_session = None;
        self.pending_acp_resume = None;
    }

    /// Rebuild `messages[0]` with a freshly-read memory index, leaving project
    /// docs as they are.
    ///
    /// Tool registration and path-style changes call this. A running conversation
    /// is not re-seeded from `AGENTS.md` — the agent that edited the file already
    /// has the change in its context, and the places that do re-seed it
    /// (compaction and a `/cwd` switch) go through [`Self::refresh_system`]
    /// instead — but the *memory index* is different: a note the agent saves this
    /// session exists for it only as a tool exchange in the history, and compaction
    /// summarizes that exchange away. Without re-reading, a rebuild would carry the
    /// old index forward:
    /// the note on disk, missing from the index, and no longer in the
    /// conversation — saved and then invisible.
    ///
    /// Re-reads from the memory roots already resolved for this cwd, so it does
    /// no path resolution and cannot change scope.
    pub(crate) fn refresh_system_prompt_in_place(&mut self) {
        let memory = match (&self.ctx.memory_project, &self.ctx.memory_global) {
            (Some(proj), Some(glob)) if self.memory_enabled => {
                gather_memory(proj, glob, self.ctx.unix_style_paths)
            }
            _ => MemoryIndex::default(),
        };
        let Ok((system, system_cache_split)) = build_system_prompt(
            &self.tools,
            &self.ctx.cwd,
            &self.project_docs,
            &memory,
            &self.commands_snapshot(),
            &self.skills_snapshot(),
            self.agent_prompt.as_deref(),
            self.delegated,
            &self.ctx.sandbox,
            self.subagent_limits,
            &self.gate,
            self.ctx.unix_style_paths,
        ) else {
            return;
        };
        // Keep the client's cache boundary in step with the prompt it describes;
        // a stale offset would close the breakpoint in the wrong place.
        self.client.set_system_cache_split(system_cache_split);
        if self.messages.first().map(|m| m.role == Role::System) == Some(true) {
            Arc::make_mut(&mut self.messages)[0] = ChatMessage::system(system);
        } else {
            Arc::make_mut(&mut self.messages).insert(0, ChatMessage::system(system));
        }
    }

    /// A copy of the shared command set, for a prompt rebuild.
    pub(crate) fn commands_snapshot(&self) -> Vec<Command> {
        self.commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// A copy of the shared skill set, for a prompt rebuild.
    fn skills_snapshot(&self) -> Vec<Skill> {
        self.skills
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Re-gather `AGENTS.md` for the current cwd and rebuild the system prompt
    /// in `messages[0]` (seeding it if the history is empty). Shared by
    /// [`Self::clear`], [`Self::set_cwd`], [`Self::set_messages`],
    /// [`Self::connect_mcp`] and [`Self::compact`], which calls it so that a
    /// session's first post-compaction prompt reflects the project files as they
    /// are now — compaction is a fresh session plus a summary.
    ///
    /// Announces the notices for instruction files that were found and not
    /// loaded, deduplicated against what this conversation has already
    /// announced: compaction, a server connect or a resume does not repeat a
    /// notice already shown. A changed notice — the same file now a different
    /// size, or another folder — is new and is announced again. A file that is
    /// no longer skipped is forgotten, so if it is skipped again it is announced
    /// again.
    pub(crate) fn refresh_system(&mut self) {
        // Whether the project docs on disk differ from the ones already in the
        // prompt. Content, not just mtime: a `touch` moves the timestamp without
        // changing a word, and re-announcing a reload that changed nothing is a lie.
        let docs = gather_agent_docs(&self.ctx.cwd, self.project_instructions);
        self.project_docs_changed = docs != self.project_docs;
        let previous_skipped: Vec<String> = self
            .project_docs
            .skipped
            .iter()
            .map(|skip| skip.notice(self.ctx.unix_style_paths))
            .collect();
        let skipped: Vec<String> = docs
            .skipped
            .iter()
            .map(|skip| skip.notice(self.ctx.unix_style_paths))
            .collect();
        // A file that is no longer skipped is forgotten, so fixing it and
        // breaking it again announces it again. Its stale queued line goes too,
        // so a notice about a file already fixed is not shown.
        for notice in &previous_skipped {
            if !skipped.contains(notice) {
                self.announced_notices.remove(notice);
                self.pending_notices.retain(|queued| queued != notice);
            }
        }
        for notice in skipped {
            self.announce(notice);
        }
        self.project_docs = docs;
        // Re-resolve memory roots for the (possibly changed) cwd and reload the
        // index, so `/clear` and `set_cwd` reflect saved notes for this project.
        // Roots that were set explicitly win, as they do at construction: a
        // delegated sub-agent inherits its parent's scope while its own cwd is
        // narrower, and deriving here would silently move its project memory.
        let roots = self
            .memory_roots
            .clone()
            .or_else(|| memory_dirs(&self.ctx.cwd, self.memory_dir.as_deref()));
        let memory = if self.memory_enabled {
            if let Some((proj, glob)) = roots {
                let mem = gather_memory(&proj, &glob, self.ctx.unix_style_paths);
                self.ctx.memory_project = Some(proj);
                self.ctx.memory_global = Some(glob);
                mem
            } else {
                MemoryIndex::default()
            }
        } else {
            MemoryIndex::default()
        };
        // Re-discover commands for the (possibly changed) cwd, through the cell the
        // `command` tool holds — so a project switch moves the listing and the tool's
        // answer together.
        let commands = discover_commands(&self.ctx.cwd, self.project_instructions);
        *self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = commands.clone();
        // Skills likewise, through their own cell — a project switch that changes
        // the listing must change what the `skill` tool serves in the same step.
        let skills = discover_skills(&self.ctx.cwd, self.project_instructions).skills;
        *self
            .skills
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = skills.clone();
        // A different project has a different gate, and the ledger must move with
        // the prompt — measuring a new project against the old project's CI is
        // exactly the kind of confident wrong answer the gate exists to remove.
        self.gate = Arc::new(prompt::project_gate(
            &self.ctx.cwd,
            self.project_instructions,
        ));
        self.ctx
            .verification
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_gate((*self.gate).clone());
        let Ok((system, system_cache_split)) = build_system_prompt(
            &self.tools,
            &self.ctx.cwd,
            &self.project_docs,
            &memory,
            &commands,
            &skills,
            self.agent_prompt.as_deref(),
            self.delegated,
            &self.ctx.sandbox,
            self.subagent_limits,
            &self.gate,
            self.ctx.unix_style_paths,
        ) else {
            return;
        };
        // Keep the client's cache boundary in step with the prompt it describes;
        // a stale offset would close the breakpoint in the wrong place.
        self.client.set_system_cache_split(system_cache_split);
        if self.messages.first().map(|m| m.role == Role::System) == Some(true) {
            Arc::make_mut(&mut self.messages)[0] = ChatMessage::system(system);
        } else {
            Arc::make_mut(&mut self.messages).insert(0, ChatMessage::system(system));
        }
    }

    /// A clone of the full message history (for saving a session).
    pub fn messages_owned(&self) -> Vec<ChatMessage> {
        (*self.messages).clone()
    }

    /// A clone of the current TODO list.
    pub fn todos_owned(&self) -> Vec<TodoItem> {
        self.todos().lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// Replace the message history (for resuming a session).
    ///
    /// **The saved `messages[0]` is not restored — the system prompt is rebuilt.**
    /// A resume is a new session in a new process, and the whole prompt is
    /// regenerated every session by design (the section ordering is what makes
    /// that cache-safe). The saved copy is stale by construction: yesterday's
    /// date, the memory index and `AGENTS.md` as they were when the session was
    /// written, and — the reason this is a bug and not just staleness — bytes
    /// that no longer match the cache split the client computed for the prompt
    /// built in [`Agent::new`]. Installing saved text under a fresh offset puts
    /// the Anthropic `cache_control` breakpoint at the wrong byte and silently
    /// costs the stable-prefix cache hit.
    ///
    /// Only `messages[0]` is rewritten; the conversation itself — including the
    /// signed Anthropic thinking blocks a pending `tool_use` needs — is installed
    /// verbatim.
    pub fn set_messages(&mut self, messages: Vec<ChatMessage>) {
        self.acp_session = None;
        self.messages = Arc::new(messages);
        // `refresh_system` re-gathers `AGENTS.md` and so recomputes
        // `project_docs_changed`. That flag means "a *new* conversation (`/new`)
        // picked up an edited file, tell the user" — a resume is not that event
        // and must not raise the notice, so restore whatever it was.
        let docs_changed = self.project_docs_changed;
        self.refresh_system();
        self.project_docs_changed = docs_changed;
    }

    /// Adopt this agent's entry in the registry a frontend reads, and publish its
    /// chrome into it.
    ///
    /// From here on, **the agent is the source of what it is running on**. Whatever
    /// the display shows for this agent — model, provider, endpoint — is what the
    /// agent published, so the two cannot disagree. A frontend that kept its own
    /// copy could adopt a session's model and provider label into the status bar
    /// while the agent went on talking to the endpoint it launched with, and the bar
    /// would confidently name a provider the request never went to.
    pub fn attach_live(&mut self, live: AgentRegistry, key: u64) {
        // Every id this agent's tools mint (a background command, a cron fire,
        // a detached call) comes from the session it now belongs to, so a
        // sub-agent's ids never collide with its parent's or a sibling's.
        self.ctx.ids = live.ids();
        // The agent's own TODO, goal and background-task lists, so a frontend
        // showing this agent (or aggregating session-wide background commands)
        // reads *its* live state rather than only the main agent's.
        let todos = Arc::clone(&self.ctx.todos);
        let goal = Arc::clone(&self.ctx.goal);
        let background_tasks = Arc::clone(&self.ctx.background_tasks);
        live.update(key, |e| {
            e.todos = todos;
            e.goal = goal;
            e.background_tasks = background_tasks;
        });
        self.live_home = Some((live, key));
        self.publish_delegation_runtime();
    }

    fn publish_delegation_runtime(&self) {
        {
            let mut runtime = self
                .delegation_runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // The whole resolved identity, in one assignment — a sub-agent spawned
            // after any switch inherits an endpoint that agrees with itself.
            runtime.public.reference = self.resolved.reference().clone();
            runtime.public.effort = self.client.effort().map(str::to_string);
            runtime.endpoint.resolved = self.resolved.clone();
            runtime.endpoint.effort = self.client.effort().map(str::to_string);
        }
        self.publish_chrome();
    }

    /// Push what this agent is running on into its registry entry — the thing a
    /// frontend renders. Called from every path that changes the model, the
    /// provider, or the endpoint, so a display copy can never go stale.
    pub(crate) fn publish_chrome(&self) {
        let Some((live, key)) = &self.live_home else {
            return; // headless / not displayed: nothing to publish to
        };
        let model = self.client.model.clone();
        let provider = Some(self.provider_name().to_string());
        let base_url = self.client.base_url().to_string();
        let effort = self.client.effort().map(str::to_string);
        let window = self.context_window;
        let (auto_compact, reserved) = (self.auto_compact, self.compaction_reserved);
        // The same policy the agent decides with (`maybe_self_compact`), so the
        // gauge's red line cannot drift from where compaction actually fires.
        let auto_compact_at = CompactionPolicy {
            enabled: auto_compact,
            size: self.auto_compact_size,
            window,
            reserved,
            floor: auto_compact_floor(self.preserve_recent_tokens),
        }
        .fire_at();
        live.update(*key, |e| {
            e.model = model;
            e.provider = provider;
            e.base_url = base_url;
            e.effort = effort;
            e.auto_compact = auto_compact;
            e.compaction_reserved = reserved;
            e.auto_compact_at = auto_compact_at;
            e.usage.context_window = window;
        });
    }

    /// **Switch what this agent is running on.** The one mutator.
    ///
    /// A [`ModelRef`] is a complete identity, and everything downstream of it moves
    /// with it, in one step: the endpoint, the API key, the api-version, the
    /// headers, the client's model, the prompt-cache mode (an endpoint fact), the
    /// trust kind (which gates OAuth injection), the price card, the context window
    /// (invalidated — the old figure described a different model), and the runtime
    /// projection sub-agents inherit.
    ///
    /// There is deliberately no way to move one of those without the others. The
    /// five setters this replaces (`set_model`, `set_provider`, `set_endpoint`,
    /// `apply_provider_switch`, `set_provider_identity`) each moved a subset, and
    /// every caller had to remember the rest — which is how a model got to outlive
    /// the provider it belongs to.
    ///
    /// Errors (leaving the agent untouched) when the identity names a provider that
    /// is neither a built-in nor a `[providers.<name>]`.
    ///
    /// The endpoint always comes back from [`resolve_in`] — the provider's own, and
    /// there is no other kind. Nothing carried over from the endpoint in force can
    /// survive a switch, because nothing but a provider definition ever named it.
    /// Switch what this agent is running on immediately, without compacting.
    ///
    /// This is the administrative/programmatic switch primitive. Interactive
    /// callers that must protect a smaller incoming context window use
    /// [`Self::switch_model_ref`] instead.
    pub fn set_model_ref(&mut self, reference: ModelRef) -> Result<()> {
        let resolved = oauth_derived(resolve_in(&self.providers, &reference, None)?);
        preflight_unnamed_model(&resolved)?;
        self.adopt_resolved(resolved, false);
        Ok(())
    }

    /// Switch interactively, compacting with the outgoing provider when the
    /// incoming model cannot hold the current request.
    ///
    /// `target_window` is a caller-known window and takes precedence over the
    /// candidate identity's derived window. The candidate is fully resolved,
    /// including OAuth-derived routing, before its token target is used for the
    /// estimate, but neither it nor its client settings are adopted until any
    /// required outgoing-model compaction succeeds and fits the target.
    pub async fn switch_model_ref<F: FnMut(AgentEvent)>(
        &mut self,
        reference: ModelRef,
        target_window: Option<u32>,
        on_event: &mut F,
    ) -> Result<Option<CompactionReport>> {
        let resolved = oauth_derived(resolve_in(&self.providers, &reference, None)?);
        preflight_unnamed_model(&resolved)?;
        let target_window = target_window.or_else(|| resolved.context_window());

        let mut candidate = self.client.clone();
        candidate.set_base_url(resolved.base_url().to_string());
        candidate.set_api_key(resolved.api_key().map(str::to_string));
        candidate.set_headers(resolved.headers().to_vec());
        candidate.set_api_version(resolved.api_version().map(str::to_string));
        candidate.set_model(resolved.reference().model());
        apply_chatgpt_model_capabilities(&mut candidate, &resolved);
        let target = candidate.token_target();

        let mut report = None;
        if self.auto_compact
            && resolved.reference() != self.resolved.reference()
            && let Some(window) = target_window
        {
            let trigger = compaction::compaction_trigger(window, self.compaction_reserved);
            let before = self.estimated_context_for(target);
            if before >= trigger {
                // Preparing an interactive switch is transactional conversation state.
                // Compaction may repair dangling tool calls before its request and, on
                // success, replaces history and clears prompt state. Keep the Arc
                // itself: every mutation goes through COW, so this snapshot remains
                // byte-for-byte the outgoing conversation without cloning its payload.
                let messages_before = Arc::clone(&self.messages);
                let last_prompt_tokens_before = self.last_prompt_tokens;
                let self_compact_failed_at_before = self.self_compact_failed_at;
                let system_cache_split_before = self.client.system_cache_split();
                let compacted = match self
                    .compact(CompactionReason::ModelSwitch, None, on_event)
                    .await
                {
                    Ok(compacted) => compacted,
                    Err(error) => {
                        self.messages = Arc::clone(&messages_before);
                        self.last_prompt_tokens = last_prompt_tokens_before;
                        self.self_compact_failed_at = self_compact_failed_at_before;
                        self.client
                            .set_system_cache_split(system_cache_split_before);
                        return Err(error);
                    }
                };
                let after = self.estimated_context_for(target);
                if after >= trigger {
                    self.messages = messages_before;
                    self.last_prompt_tokens = last_prompt_tokens_before;
                    self.self_compact_failed_at = self_compact_failed_at_before;
                    self.client
                        .set_system_cache_split(system_cache_split_before);
                    bail!(
                        "cannot switch to {reference}: compacted context is still {after} tokens, at or above the {trigger}-token trigger"
                    );
                }
                let mut compacted = compacted;
                compacted.context_after = after;
                report = Some(compacted);
            }
        }

        self.adopt_resolved(resolved, true);
        self.set_context_window(target_window);
        Ok(report)
    }

    /// Set this agent's gateway conversation id — the value its requests send
    /// as `x-opencode-session` to the OpenCode gateway and as
    /// `CommandCode-Session-Id` to Command Code. A frontend calls this with
    /// its durable on-disk session id once a session is reserved (and again on
    /// resume), so the id is stable across restarts; until then the id minted
    /// at construction stands (see the field docs).
    pub fn set_session_id(&mut self, id: String) {
        self.session_id = id;
        self.client.set_session_id(Some(self.session_id.clone()));
    }

    /// The gateway conversation id currently in force — the value sent as
    /// `x-opencode-session` (OpenCode) and `CommandCode-Session-Id` (Command
    /// Code). Exposed so a caller that mints or replaces it (or a test driving
    /// [`Self::clear`]) can assert what the agent and its client actually
    /// carry.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Would `reference` be a real identity on this agent's providers? — the
    /// network-free pass that runs BEFORE [`set_model_ref`](Self::set_model_ref)
    /// moves anything.
    ///
    /// `Err` only when the provider itself does not resolve. The *model* is never
    /// refused here: an unproven absence comes back as
    /// [`Identity::Unconfirmed`], which only
    /// [`confirm_identity`] — and its fresh fetch — may turn
    /// into a refusal.
    ///
    /// Resolves the candidate the same way `set_model_ref` will — same providers,
    /// same endpoint — so what is validated is what would be adopted, not an
    /// approximation of it.
    pub fn validate_ref(&self, reference: &ModelRef) -> Result<validate::Identity> {
        let resolved = resolve_in(&self.providers, reference, None)?;
        Ok(validate::validate_identity_in(&self.providers, &resolved))
    }

    /// Apply an already OAuth-derived identity to the client and runtime,
    /// atomically. The single writer of `self.resolved`.
    ///
    /// `reannounce_preflight` is set by an explicit interactive model switch: a
    /// switch back to a model announces its pre-flight notice again (A, B, A), as
    /// before the announced set existed. Resume and the administrative
    /// [`Self::set_model_ref`] deduplicate against what was already announced.
    fn adopt_resolved(&mut self, resolved: ResolvedModel, reannounce_preflight: bool) {
        // Pre-flight the identity actually being adopted (post auth-switch), here in
        // the single writer — so every path that changes what this agent runs on gets
        // the check, not just the ones that remembered to ask for it.
        for notice in preflight_notices(&self.providers, &resolved) {
            if reannounce_preflight {
                // An explicit switch re-announces its notice even after it was
                // shown (A, B, A); only the current queue dedupes it, as at HEAD.
                if !self.pending_notices.contains(&notice) {
                    self.announced_notices.insert(notice.clone());
                    self.pending_notices.push(notice);
                }
            } else {
                self.announce(notice);
            }
        }
        let cache = resolve_cache_mode(self.prompt_cache.as_deref(), resolved.base_url());
        self.client.set_base_url(resolved.base_url().to_string());
        self.client
            .set_api_key(resolved.api_key().map(str::to_string));
        self.client.set_cache(cache);
        self.client.set_headers(resolved.headers().to_vec());
        apply_chatgpt_model_capabilities(&mut self.client, &resolved);
        // Re-assert the prompt-cache key here, in the single writer, with the
        // SAME value: the conversation did not change, only what it runs on, and
        // the requests after the switch still share their prefix with the ones
        // before it. Re-set rather than left alone so no future rework of this
        // function (which already rebuilds endpoint, key, headers and api-version
        // from scratch) can silently leave the client without one — on GPT-5.6 an
        // absent key means the cache stops matching, and nothing errors.
        self.client
            .set_prompt_cache_key(Some(self.prompt_cache_key.clone()));
        // Same for the gateway session id (OpenCode / Command Code), for the
        // same reason: the conversation did not change, only what it runs on,
        // and the requests after the switch must still identify it to the
        // gateway.
        self.client.set_session_id(Some(self.session_id.clone()));
        self.client
            .set_api_version(resolved.api_version().map(str::to_string));
        self.client.set_model(resolved.reference().model());
        if self
            .acp_session
            .as_ref()
            .is_some_and(|s| Some(&s.spec) != resolved.acp())
        {
            self.acp_session = None;
        }
        if self.pending_acp_resume.as_ref().is_some_and(|saved| {
            resolved.acp().map(|s| s.name.as_str()) != Some(saved.provider.as_str())
        }) {
            self.pending_acp_resume = None;
        }
        self.resolved = resolved;
        self.cost_rates = None;
        // A different model has a different window; the old figure is not ours.
        self.invalidate_context_window();
        self.publish_delegation_runtime();
    }

    /// Take the notices queued outside a turn (see the `pending_notices` field).
    /// [`Agent::run`] drains this at the top of a turn into
    /// [`AgentEvent::Notice`]; a frontend that just applied a `/model` switch
    /// drains it there instead, so the notice lands with the switch rather than
    /// one turn later.
    pub fn take_pending_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_notices)
    }

    /// Queue `notice` unless this exact text is already queued or has already
    /// been announced in this conversation. The set survives draining the queue, so
    /// a re-gather after a server connect, a resume or a switch to another identity
    /// cannot repeat a notice the user has already read. It is emptied by
    /// [`Self::clear`], and entries for a skipped doc are forgotten when that doc
    /// is no longer skipped or the cwd moves, taking any stale queued line with
    /// them; an explicit model switch re-announces its pre-flight notices instead
    /// of going through here. A changed text is a new notice.
    fn announce(&mut self, notice: String) {
        let fresh = self.announced_notices.insert(notice.clone());
        if fresh && !self.pending_notices.contains(&notice) {
            self.pending_notices.push(notice);
        }
    }

    /// What this agent is running on: provider AND model, as one value.
    pub fn model_ref(&self) -> &ModelRef {
        self.resolved.reference()
    }

    /// The identity resolved against the config — endpoint, key, headers, trust
    /// kind, window. Derived state; the [`ModelRef`] is what is authoritative.
    pub fn resolved(&self) -> &ResolvedModel {
        &self.resolved
    }

    /// The current provider's trust identity — lets callers (health probe,
    /// `/doctor`) special-case trusted ChatGPT OAuth without re-resolving.
    pub fn provider_kind(&self) -> ResolvedProviderKind {
        self.resolved.kind()
    }

    /// The provider this agent is on. Always a name: an agent without a provider
    /// is not a thing that can exist any more.
    pub fn provider_name(&self) -> &str {
        self.resolved.reference().provider().as_str()
    }

    /// The model this agent will actually send to.
    pub fn model_name(&self) -> String {
        self.client.model.clone()
    }

    /// The endpoint this agent will actually talk to.
    pub fn endpoint_base_url(&self) -> String {
        self.client.base_url().to_string()
    }

    /// Whether this agent can authenticate to its endpoint at all: it holds a
    /// resolved API key, or it is on trusted ChatGPT OAuth (whose bearer is
    /// injected into the client at request time rather than stored here).
    ///
    /// Callers use this to avoid *making a call they know will fail* — an
    /// unauthenticated request to a provider that requires auth returns 401,
    /// which says nothing about the endpoint and everything about the missing
    /// credential.
    pub fn has_credential(&self) -> bool {
        if self.resolved.kind() == ResolvedProviderKind::ChatGptOAuth || self.resolved.is_acp() {
            return true;
        }
        self.resolved.api_key().is_some()
    }

    /// A clone of the model client (for out-of-band calls like the startup
    /// endpoint health check's `list_models`).
    pub fn client(&self) -> Client {
        self.client.clone()
    }

    /// Append a user-role note to the history without running a turn. The
    /// TUI's `!command` shell escape records the command + its output this
    /// way, so the next model call sees what the user ran.
    pub fn push_user_note(&mut self, text: impl Into<String>) {
        Arc::make_mut(&mut self.messages).push(ChatMessage::user(text));
    }

    /// Status of the post-edit LSP layer for `/doctor`: the mode, the per-edit
    /// wait, the `auto` idle window, and one row per configured server, or `None`
    /// when the agent has no registry: diagnostics are off, or the effective
    /// sandbox mode is `jail`, which builds none whatever `lsp_mode` says.
    pub async fn lsp_statuses(
        &self,
    ) -> Option<(LspMode, u64, u64, Vec<hrdr_tools::LspServerReport>)> {
        let reg = self.ctx.lsp.as_ref()?;
        Some((
            self.lsp_mode,
            reg.wait_secs(),
            self.lsp_idle_secs,
            reg.statuses().await,
        ))
    }

    pub async fn probe_context_window(&self) -> Option<u32> {
        if self.resolved.is_acp() {
            return None;
        }
        if let Some(n) = self.client.context_window().await {
            return Some(n);
        }
        // ChatGPT's `/v1/models` 401s (the client returned `None` above), so resolve
        // per-model from the account catalog cache — NOT models.dev, whose
        // cross-provider fallback would return the same-id API model's (different)
        // window. Mirrors `context_window_for`; keeps every probe path consistent.
        if self.client.base_url() == CHATGPT_CODEX_BASE_URL {
            return self.resolved.context_window();
        }
        hrdr_llm::catalog::context_window(
            catalog_provider_key(Some(self.provider_name())).as_deref(),
            &self.client.model,
        )
        .await
    }

    /// Tell the agent its context window — e.g. a frontend that probed the
    /// endpoint for its status bar can hand the figure over instead of making the
    /// agent probe again. The agent discovers it on its own if nobody does.
    pub fn set_context_window(&mut self, window: Option<u32>) {
        self.context_window = window;
        self.context_window_probed = window.is_some();
        self.publish_chrome();
    }

    /// The context window in force, if known.
    pub fn context_window(&self) -> Option<u32> {
        self.context_window
    }

    /// Working directory the tools operate in.
    pub fn cwd(&self) -> std::path::PathBuf {
        self.ctx.cwd.clone()
    }

    /// The resolved filesystem confinement this agent's tools are held to — the
    /// same `Arc` every tool call reads, so a frontend cannot be looking at a
    /// policy the tools do not have.
    pub fn sandbox_policy(&self) -> Arc<hrdr_tools::SandboxPolicy> {
        Arc::clone(&self.ctx.sandbox)
    }

    /// Whether this agent is read-only scoped — its registry was pruned to the
    /// read-only tool set, so it holds no writers.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Change the tools' working directory. Reloads `AGENTS.md` for the new
    /// directory and refreshes the system prompt in place. Moving to another
    /// folder forgets the old one's skipped-document notices through
    /// `refresh_system`, so returning to it announces them again.
    pub fn set_cwd(&mut self, cwd: std::path::PathBuf) {
        if self.ctx.cwd != cwd {
            self.pending_acp_resume = None;
        }
        if self.acp_session.as_ref().is_some_and(|s| s.cwd != cwd) {
            self.acp_session = None;
        }
        self.ctx.cwd = cwd;
        self.refresh_system();
    }

    /// The rendered system prompt currently in effect (message 0).
    pub fn system_prompt(&self) -> Option<String> {
        self.messages
            .first()
            .filter(|m| m.role == Role::System)
            .and_then(|m| m.content.clone())
    }

    /// Active shell guardrails as `(pattern, message)` pairs — built-ins plus
    /// any `[[guardrails]]` config extras (for `/guardrails`) — followed by any
    /// config entry whose regex did not compile, marked as not active. A rule
    /// that silently failed to load looks exactly like one that was never
    /// written; listing it is what tells the two apart.
    pub fn guardrail_specs(&self) -> Vec<(String, String)> {
        self.ctx
            .guardrails
            .iter()
            .map(|g| (g.pattern.as_str().to_string(), g.message.clone()))
            .chain(
                self.invalid_guardrails
                    .iter()
                    .map(|(pattern, err)| (pattern.clone(), format!("NOT ACTIVE — {err}"))),
            )
            .collect()
    }

    /// Register a frontend-owned tool only for the trusted interactive main agent.
    ///
    /// Construction-time scoping remains authoritative: this cannot widen an
    /// allow-list, a read-only agent, or a jail.
    pub fn register_tool(&mut self, tool: Arc<dyn hrdr_tools::Tool>) -> bool {
        if self.delegated
            || self.read_only
            || self.sandbox_mode == hrdr_tools::SandboxMode::Jail
            || self
                .allowed_tools
                .as_ref()
                .is_some_and(|allowed| !allowed.iter().any(|name| name == tool.name()))
        {
            return false;
        }
        self.tools.register(tool);
        self.refresh_system_prompt_in_place();
        true
    }

    /// Registered tools as `(name, description)` pairs.
    pub fn tools(&self) -> Vec<(String, String)> {
        self.tools
            .defs()
            .into_iter()
            .map(|d| (d.function.name, d.function.description))
            .collect()
    }

    /// Sampling temperature, if set.
    pub fn temperature(&self) -> Option<f32> {
        self.client.temperature
    }

    /// Whether prompt caching is active for the current endpoint (see
    /// [`resolve_cache_mode`]).
    pub fn prompt_cache_active(&self) -> bool {
        resolve_cache_mode(self.prompt_cache.as_deref(), self.client.base_url())
            == hrdr_llm::CacheMode::Ephemeral
    }

    /// Set (or clear) the sampling temperature.
    pub fn set_temperature(&mut self, t: Option<f32>) {
        self.client.temperature = t;
    }

    /// Set (or clear) the reasoning-effort label. Sent as `reasoning_effort` on
    /// each request when it names a known level; other labels are display-only.
    pub fn set_effort(&mut self, effort: Option<String>) {
        self.client.set_effort(effort);
        self.publish_delegation_runtime();
    }

    /// Whether tool-result path labels use Unix-style separators.
    pub fn unix_style_paths(&self) -> bool {
        self.ctx.unix_style_paths
    }

    /// Set path-label presentation for subsequent tool calls and the system prompt.
    pub fn set_unix_style_paths(&mut self, enabled: bool) {
        if self.ctx.unix_style_paths != enabled {
            self.ctx.unix_style_paths = enabled;
            self.refresh_system_prompt_in_place();
        }
    }

    /// Shared TODO list, mutated by `todo_create` and `todo_update`.
    pub fn todos(&self) -> Arc<Mutex<Vec<TodoItem>>> {
        self.ctx.todos.clone()
    }

    /// The session's one goal, set by the goal tools, read by the goal
    /// reminders.
    pub fn goal(&self) -> Arc<Mutex<Option<Goal>>> {
        self.ctx.goal.clone()
    }

    /// The goal when it drives the goal reminders — `pending`, not paused —
    /// cloned out of the shared slot.
    pub(crate) fn active_goal(&self) -> Option<Goal> {
        self.ctx
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(Goal::is_active)
    }

    /// Shared recurring-reminder list, mutated by `cron_create` and
    /// `cron_cancel`.
    pub fn crons(&self) -> Arc<Mutex<Vec<hrdr_tools::CronItem>>> {
        self.ctx.crons.clone()
    }

    /// The ids of crons whose scheduler tasks are armed — test-only observable
    /// for the resume/re-arm path (the field is `pub(crate)` in hrdr-tools).
    #[cfg(test)]
    pub fn cron_armed_for_test(&self) -> std::collections::HashSet<u64> {
        self.ctx
            .cron_armed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Spawn a scheduler task for every cron in the shared list (idempotent: a
    /// cron whose scheduler already runs is skipped). Called on session resume
    /// so restored crons keep firing, and after a `/clear` that wiped the list
    /// there is nothing to arm.
    pub fn arm_crons(&self) {
        hrdr_tools::arm_crons(&self.ctx);
    }

    /// Shared registry of detached background sub-agents (for the frontend's
    /// live panel). Mutated by the `task` tool's `background` mode.
    pub fn background_tasks(&self) -> Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>> {
        self.ctx.background_tasks.clone()
    }

    /// The shared switch that decides what an aborted turn does with its
    /// in-flight tool calls: [`hrdr_tools::ParkIntent::Kill`] (the default) or
    /// [`hrdr_tools::ParkIntent::Park`]. A frontend stores `Park` immediately
    /// before aborting a turn so the detachable calls it has running finish in
    /// the background instead of dying with it; the agent stores `Kill` again
    /// when the next turn starts, so a stale switch can never park a later
    /// abort.
    pub fn park_intent(&self) -> Arc<std::sync::atomic::AtomicU8> {
        Arc::clone(&self.ctx.park_intent)
    }

    /// The calls a `Park` abort is letting finish instead of killing — see
    /// [`hrdr_tools::ParkWaitOuts`]. The frontend that issued the abort awaits
    /// them before it starts the turn it interrupted for.
    pub fn park_waitouts(&self) -> Arc<hrdr_tools::ParkWaitOuts> {
        Arc::clone(&self.ctx.park_waitouts)
    }

    /// The sub-agents this agent is holding — the frontend steers, displays, and
    /// drives further turns on them through this handle. See [`AgentRegistry`].
    pub fn registry(&self) -> AgentRegistry {
        self.registry.clone()
    }

    /// Number of messages currently in history (including the system prompt).
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    /// Attach the frontend's interactive question queue so the `ask` tool can
    /// put blocking questions in front of the user. Headless runs leave this
    /// unset (`None`), causing `ask` to fail immediately with a "no interactive
    /// user" error.
    pub fn set_ask_queue(&mut self, queue: Option<hrdr_tools::AskQueue>) {
        self.ctx.ask = queue;
    }

    /// Inject a pre-connected [`acp::AcpClient`] (for example over an in-memory
    /// `tokio::io::duplex` transport) to be used when initializing the next ACP
    /// session instead of spawning an external binary.
    pub fn set_acp_client(&mut self, client: Arc<acp::AcpClient>) {
        self.acp_session = None;
        self.acp_client_override = Some(client);
    }

    /// Record a persisted remote ACP session binding (restored from a saved
    /// [`SessionState`]) to reattach on the next ACP turn. Clears any live ACP
    /// session so the next turn reconnects against the bound session.
    pub fn set_acp_session_binding(&mut self, binding: Option<PersistedAcpSession>) {
        self.acp_session = None;
        self.pending_acp_resume = binding;
    }

    /// Return the current remote ACP session binding for persistence: the live
    /// ACP session if one is open, otherwise any pending resumed binding that
    /// has not yet been reattached.
    pub fn acp_session_binding(&self) -> Option<PersistedAcpSession> {
        if let Some(session) = &self.acp_session {
            return Some(PersistedAcpSession {
                provider: session.spec.name.clone(),
                session_id: session.session_id.clone(),
                reported_cost: session.reported_cost(),
            });
        }
        self.pending_acp_resume.clone()
    }

    /// Whether this agent's active provider is an ACP server.
    pub fn is_acp(&self) -> bool {
        self.resolved.is_acp()
    }

    /// Return the active ACP session's advertised modes and current mode id, or
    /// `None` when no live ACP session is open or the server reported no modes.
    pub fn acp_modes(&self) -> Option<acp::SessionModeState> {
        self.acp_session.as_ref().and_then(|s| s.modes.clone())
    }

    /// The active ACP session's usage source — the plan/tier its `_meta`
    /// advertised (for example `_meta.antigravity.tier`) and its connection's
    /// quota snapshot — or `None` when no live ACP session is open. The returned
    /// handle reads and refreshes the quota without this agent's lock.
    pub fn acp_quota(&self) -> Option<acp::AcpQuota> {
        self.acp_session.as_ref().map(|s| {
            acp::AcpQuota::new(
                s.tier.clone(),
                Arc::clone(&s.client),
                s.spec.billing,
                s.reported_cost(),
            )
        })
    }

    /// Return the slash commands advertised by the active ACP session via
    /// `available_commands_update`.
    pub fn acp_available_commands(&self) -> Vec<acp::AcpCommandInfo> {
        self.acp_session
            .as_ref()
            .map(|s| s.available_commands.clone())
            .unwrap_or_default()
    }

    /// Switch the active ACP session's mode via `session/set_mode`.
    ///
    /// Returns an error if the agent is not on an ACP provider, no live ACP
    /// session has been started yet, or the requested mode is not in the
    /// server's advertised `available_modes` (when advertised).
    pub async fn set_acp_mode(&mut self, mode_id: &str) -> Result<()> {
        let mode_id = mode_id.trim();
        if mode_id.is_empty() {
            bail!("ACP mode id cannot be empty");
        }
        if !self.resolved.is_acp() {
            bail!("current provider is not an ACP provider");
        }
        let Some(session) = self.acp_session.as_mut() else {
            bail!("no active ACP session yet (send a message first to start the session)");
        };
        if let Some(modes) = &session.modes
            && !modes.available_modes.is_empty()
            && !modes.available_modes.iter().any(|m| m.id == mode_id)
        {
            let available: Vec<&str> = modes
                .available_modes
                .iter()
                .map(|m| m.id.as_str())
                .collect();
            bail!(
                "unknown ACP mode `{mode_id}` (available: {})",
                available.join(", ")
            );
        }
        session
            .client
            .session_set_mode(&session.session_id, mode_id)
            .await?;
        match &mut session.modes {
            Some(modes) => modes.current_mode_id = Some(mode_id.to_string()),
            None => {
                session.modes = Some(acp::SessionModeState {
                    current_mode_id: Some(mode_id.to_string()),
                    available_modes: Vec::new(),
                });
            }
        }
        Ok(())
    }

    /// Set how long a completed TODO lingers before ageing out (a frontend may
    /// carry the user's preference for this).
    pub fn set_todo_ttl(&mut self, ttl: u64) {
        self.todo_ttl = ttl;
    }

    /// Learn this agent's context window if the config did not supply one, using
    /// the **local model catalog only**.
    ///
    /// The agent has always been *able* to ask the endpoint
    /// ([`Agent::probe_context_window`]) but never did so for itself — only
    /// frontends probed, and they kept the answer in frontend state. So a headless
    /// run, and every delegated sub-agent, had `context_window: None` and could
    /// never work out that it was full.
    ///
    /// Deliberately no HTTP here: this runs inside a turn, and firing an
    /// out-of-band request at the endpoint mid-turn is a surprise nobody asked for
    /// (it also interleaves with the very stream we are about to open). Endpoint
    /// probing stays where it belongs — at the edges, in `Agent::new`'s caller and
    /// on a provider switch — and whoever does it hands the figure over with
    /// [`Agent::set_context_window`]. Consulted until it answers, once per model:
    /// a catalog that was not cached yet when the model was adopted (it is warmed
    /// in the background at startup) is picked up the next time this runs.
    pub(crate) fn ensure_context_window(&mut self) {
        if self.context_window_probed {
            return;
        }
        // The window the identity resolves to — `(endpoint, model)`, network-free.
        let Some(window) = self.resolved.context_window() else {
            return;
        };
        self.context_window = Some(window);
        self.context_window_probed = true;
        self.publish_chrome();
    }

    /// Test hook: run the network-free window derivation a turn runs before it
    /// judges whether to compact ([`Self::ensure_context_window`]), so an
    /// integration test can watch a catalog that lands later reach the agent.
    /// Production code never calls this.
    #[doc(hidden)]
    pub fn ensure_context_window_for_test(&mut self) {
        self.ensure_context_window();
    }

    /// Forget what we knew about the window — the model or endpoint changed, so
    /// the old figure describes a different model. It is re-learned on demand.
    fn invalidate_context_window(&mut self) {
        self.context_window = None;
        self.context_window_probed = false;
        self.self_compact_failed_at = None;
    }
}
