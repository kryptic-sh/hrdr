//! The system prompt and project docs of a running agent: reading them, and
//! rebuilding the prompt with memory, commands and skills re-read, also on a
//! working-directory change.

use super::*;

impl Agent {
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
    /// Re-reads through the context's claimer, so a project folder another
    /// colliding cwd claimed since session start re-resolves to the
    /// hash-suffixed sibling; a resolution error falls back to the stored root.
    pub(crate) fn refresh_system_prompt_in_place(&mut self) {
        let project = hrdr_tools::memory::project_root(&self.ctx, false)
            .ok()
            .flatten()
            .or_else(|| self.ctx.memory_project.clone());
        let memory = match (&project, &self.ctx.memory_global) {
            (Some(proj), Some(glob)) if self.memory_enabled => {
                gather_memory(proj, glob, self.ctx.unix_style_paths)
            }
            _ => MemoryIndex::default(),
        };
        // Tool registration can change whether a built-in skill's required tools
        // are present; keep the skill tool's gate and the prompt listing on the
        // same filtered set before rendering.
        skills::gate_skills_for_tools(
            &mut self
                .skills
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            &self.skill_tools,
            &self.tools,
        );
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
            .commands
            .clone()
    }

    /// A copy of the shared skill set, for a prompt rebuild.
    pub(crate) fn skills_snapshot(&self) -> Vec<Skill> {
        self.skills
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .skills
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
        let roots = match self.memory_roots.clone() {
            Some((project, global)) => Some(MemoryDirs {
                project,
                global,
                marker: self.ctx.memory_project_marker.clone(),
                legacy: self.ctx.memory_project_legacy.clone(),
                claim: self.ctx.memory_project_claim.clone(),
            }),
            None => memory_dirs(&self.ctx.cwd, self.memory_dir.as_deref()),
        };
        let memory = if self.memory_enabled {
            if let Some(dirs) = roots {
                let mem = gather_memory(&dirs.project, &dirs.global, self.ctx.unix_style_paths);
                self.ctx.memory_project = Some(dirs.project);
                self.ctx.memory_global = Some(dirs.global);
                self.ctx.memory_project_marker = dirs.marker;
                self.ctx.memory_project_legacy = dirs.legacy;
                self.ctx.memory_project_claim = dirs.claim;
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
        let style = self.ctx.unix_style_paths;
        // The previous refusal notices, before the cells are overwritten: a project
        // entry that is no longer refused (fixed, renamed, or left behind a cwd
        // move) is forgotten below, like a skipped instruction file.
        let previous_refused = {
            let old_commands = self
                .commands
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let old_skills = self
                .skills
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut notices = crate::commands::refusal_notices(&old_commands.refused, style);
            notices.extend(crate::commands::refusal_notices(&old_skills.refused, style));
            notices
        };
        let commands = discover_commands(&self.ctx.cwd, self.project_instructions);
        *self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = commands.clone();
        // Skills likewise, through their own cell — a project switch that changes
        // the listing must change what the `skill` tool serves in the same step.
        // Filter built-in skills by the current tool set before publishing the
        // cell, so prompt, listing and tool share one gated answer.
        let mut skills = discover_skills(&self.ctx.resolved_cwd, self.project_instructions);
        skills::gate_skills_for_tools(&mut skills, &self.skill_tools, &self.tools);
        *self
            .skills
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = skills.clone();
        let mut refused = crate::commands::refusal_notices(&commands.refused, style);
        refused.extend(crate::commands::refusal_notices(&skills.refused, style));
        for notice in &previous_refused {
            if !refused.contains(notice) {
                self.announced_notices.remove(notice);
                self.pending_notices.retain(|queued| queued != notice);
            }
        }
        for notice in refused {
            self.announce(notice);
        }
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
            &commands.commands,
            &skills.skills,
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

    /// Change the tools' working directory. Reloads `AGENTS.md` for the new
    /// directory and refreshes the system prompt in place. Moving to another
    /// folder forgets the old one's skipped-document notices through
    /// `refresh_system`, so returning to it announces them again.
    pub fn set_cwd(&mut self, cwd: std::path::PathBuf) {
        if self.ctx.cwd != cwd {
            self.pending_acp_resume = None;
        }
        if self.acp_session.as_ref().is_some_and(|s| s.cwd != cwd) {
            self.set_acp_session(None);
        }
        let mode = self.ctx.sandbox.mode;
        self.ctx.set_cwd(cwd);
        // Rebuild the policy for the new folder in EVERY mode: leaving it rooted at
        // the old folder would leave `write`/`read` confinement behind the agent's
        // actual cwd and jail reading a folder the agent no longer works in.
        self.rebuild_sandbox_policy(mode);
        self.refresh_system();
    }

    /// Root the sandbox policy at the agent's folder and its own scratch and
    /// tool-output directories.
    pub(super) fn rebuild_sandbox_policy(&mut self, mode: hrdr_tools::SandboxMode) {
        let (scratch, output) = match &self.isolated_dirs {
            Some((scratch, output)) => (scratch.clone(), output.clone()),
            None => (
                hrdr_tools::session_scratch_dir().to_path_buf(),
                hrdr_tools::tool_output_dir(),
            ),
        };
        let mut sandbox = hrdr_tools::SandboxPolicy::for_agent_with_dirs_resolved(
            mode,
            &self.ctx.resolved_cwd,
            &self.sandbox_extras,
            &scratch,
            &output,
        );
        sandbox.wrap_tool_results =
            mode == hrdr_tools::SandboxMode::Jail || self.wrap_tool_results_config;
        sandbox.allow_read(skills::skill_dirs(
            &self.ctx.resolved_cwd,
            self.project_instructions,
        ));
        self.ctx.sandbox = Arc::new(sandbox);
    }

    /// The rendered system prompt currently in effect (message 0).
    pub fn system_prompt(&self) -> Option<String> {
        self.messages
            .first()
            .filter(|m| m.role == Role::System)
            .and_then(|m| m.content.clone())
    }
}
