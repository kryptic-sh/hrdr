//! Rebuilding persisted sub-agent runs into live, steerable ones, and
//! pruning those another session left behind.

use super::*;

/// A record's stem must be the one-file name the writer mints (`NNN-<slug>`)
/// before any path is built from it.
fn check_stem(record: &crate::PersistedSubagentRun) -> std::result::Result<(), String> {
    if record.transcript_stem.trim().is_empty() {
        return Err("missing transcript stem".to_string());
    }
    if !record.has_valid_stem() {
        return Err(format!(
            "invalid transcript stem '{}'",
            record.transcript_stem
        ));
    }
    Ok(())
}

/// Reconstruct a live [`Agent`] from a persisted sub-agent run record and its
/// settled snapshot, failing closed (`Err(reason)`) whenever the scope the
/// active `parent_cfg` requires cannot be verified. `parent_resolved` is the
/// session's stored folder, compared as given; `session_cwd` is the owning
/// session's working directory (what the record's relative `cwd` resolves
/// against) and `session_dir` its on-disk directory (what `transcript_dir`
/// resolves against).
pub fn rebuild_restored_agent(
    parent_cfg: &AgentConfig,
    parent_resolved: &std::path::Path,
    session_cwd: &std::path::Path,
    session_dir: &std::path::Path,
    record: &crate::PersistedSubagentRun,
    saved: &crate::Session,
) -> std::result::Result<Agent, String> {
    check_stem(record)?;
    if record.resolve_transcript(session_dir).is_none() {
        return Err("no settled state snapshot (.json) on disk".to_string());
    }
    if saved.state.messages.is_empty() {
        return Err("saved state snapshot has no message history".to_string());
    }
    let record_cwd = record.resolve_cwd(session_cwd);
    if !record_cwd.is_dir() {
        return Err(format!(
            "working directory '{}' does not exist or is not a directory",
            record_cwd.display()
        ));
    }
    // A recorded folder is stored canonical. When it no longer resolves to
    // itself — a link was put in its place, or an older record kept an
    // uncanonical spell — it is accepted only when that canonical form lies
    // inside the session's stored folder. The canonical form is the one the
    // policy roots at, passed through without resolving the path again.
    let record_canonical = hrdr_tools::canonicalize_nearest(&record_cwd);
    let record_plain = hrdr_tools::plain_spelling(&record_canonical);
    let resolved_cwd = if record_plain == record_cwd {
        record_cwd
    } else if record_canonical.starts_with(parent_resolved) {
        record_plain
    } else {
        return Err(format!(
            "recorded working directory '{}' resolves to {} outside parent {}",
            record_cwd.display(),
            record_plain.display(),
            hrdr_tools::plain_spelling(parent_resolved).display()
        ));
    };
    let resolved_cwd_canonical = record_canonical;
    if record.base_url.trim().is_empty() {
        return Err("recorded endpoint base_url is empty".to_string());
    }
    let parent_effective =
        crate::config::effective_sandbox(parent_cfg.sandbox, parent_cfg.read_only);
    let parent_read_only = parent_cfg.is_read_only();

    // A jailed parent ignores a non-jail flag: the flag must never loosen a
    // forced jail, and a jailed session starts only jailed sub-agents.
    let parent_jailed = parent_effective == hrdr_tools::SandboxMode::Jail;
    let flag = parent_cfg
        .sandbox_flag
        .filter(|&f| !parent_jailed || f == hrdr_tools::SandboxMode::Jail);
    // No flag lets a read-only or jailed parent rebuild a write-capable run,
    // just as it cannot delegate one.
    if parent_read_only && !record.read_only {
        if parent_jailed {
            return Err(format!(
                "recorded sandbox {:?} is write-capable under a jailed parent — a jailed \
                 session starts only jailed read-only sub-agents",
                record.sandbox
            ));
        }
        return Err(
            "cannot rebuild a write-capable sub-agent under a read-only parent".to_string(),
        );
    }
    let read_only = record.read_only || record.sandbox == hrdr_tools::SandboxMode::Jail;
    // A jailed record without the field may be the built-in prisoner's, so it
    // counts as one.
    let keeps_prisoner_jail =
        record.sandbox == hrdr_tools::SandboxMode::Jail && record.builtin_prisoner.unwrap_or(true);
    let (chosen, flag_governs) = if keeps_prisoner_jail {
        (hrdr_tools::SandboxMode::Jail, true)
    } else if let Some(flag) = flag {
        (flag, true)
    } else {
        (record.sandbox, false)
    };
    let expected = crate::config::effective_sandbox(chosen, read_only);

    if !flag_governs {
        let parent_rank = parent_cfg
            .sandbox
            .confinement_rank()
            .max(parent_effective.confinement_rank());
        if record.sandbox.confinement_rank() < parent_rank {
            return Err(format!(
                "recorded sandbox {:?} is weaker than parent sandbox {:?}",
                record.sandbox, parent_cfg.sandbox
            ));
        }
        if expected != record.sandbox {
            return Err(format!(
                "recorded sandbox {:?} cannot be reconstructed with read_only={read_only}",
                record.sandbox
            ));
        }
    }

    let mut cfg = parent_cfg.clone();
    cfg.subagents = false;
    cfg.delegated = true;
    cfg.mcp = Vec::new();
    cfg.lsp = LspMode::Off;
    cfg.child_transcript_dir = None;
    cfg.agent_prompt = None;

    let pname = record.model.provider().as_str();
    // The record holds the display form of its endpoint, so the one requests
    // go to comes from the config.
    let recorded = hrdr_llm::display_endpoint(&record.base_url);
    let parent_shown = hrdr_llm::display_endpoint(&parent_cfg.base_url);
    let base_url;
    // Two providers can differ in what the display form leaves out, or only in
    // their keys, so the parent's endpoint and key stand for the record's only
    // under the parent's own provider. Any other resolves its own, and takes
    // the parent's key only at the parent's exact URL when it has none.
    if recorded == parent_shown && parent_cfg.model.provider() == record.model.provider() {
        base_url = parent_cfg.base_url.clone();
        cfg.api_key = parent_cfg.api_key.clone();
        cfg.api_version = parent_cfg.api_version.clone();
        cfg.headers = parent_cfg.headers.clone();
        cfg.context_window = child_context_window(
            parent_cfg.context_window,
            Some(pname),
            &base_url,
            record.model.model(),
        );
    } else {
        let Some(provider) = parent_cfg.resolve_provider(pname) else {
            return Err(format!(
                "provider '{pname}' is not configured for endpoint '{recorded}'"
            ));
        };
        let auth_state = provider_auth_state(
            pname,
            &provider,
            parent_cfg.api_key.as_deref(),
            Some(parent_cfg.base_url.as_str()),
        );
        if matches!(
            auth_state,
            ProviderAuthState::Missing | ProviderAuthState::PlanUseOff
        ) {
            return Err(format!(
                "no credentials available for provider '{pname}' ({recorded})"
            ));
        }
        let parent_ctx = AuthContext {
            api_key: parent_cfg.api_key.as_deref(),
            base_url: parent_cfg.base_url.as_str(),
        };
        let resolved = oauth_derived(
            resolve(&record.model, parent_cfg, Some(&parent_ctx))
                .map_err(|e| format!("failed to resolve provider '{pname}': {e:#}"))?,
        );
        let resolved_shown = hrdr_llm::display_endpoint(resolved.base_url());
        if resolved_shown != recorded {
            return Err(format!(
                "recorded endpoint '{recorded}' does not match provider '{pname}' endpoint \
                 '{resolved_shown}'; the run can be read but not continued, so start a new \
                 sub-agent with the `{}` tool for what is left",
                super::task_tool::SubagentTool::NAME
            ));
        }
        base_url = resolved.base_url().to_string();
        cfg.api_key = resolved.api_key().map(str::to_string);
        cfg.api_version = resolved.api_version().map(str::to_string);
        cfg.headers = resolved.headers().to_vec();
        cfg.context_window = provider
            .context_window
            .or_else(|| child_context_window(None, Some(pname), &base_url, record.model.model()));
    }

    cfg.model = record.model.clone();
    cfg.base_url = base_url;
    if let Some(window) = chatgpt_plan_window(&cfg) {
        cfg.context_window = window;
    }
    cfg.cwd = resolved_cwd;
    cfg.resolved_cwd = Some(resolved_cwd_canonical);
    cfg.unix_style_paths = record.unix_style_paths;
    cfg.read_only = read_only;
    cfg.allowed_tools = record.allowed_tools.clone();
    cfg.sandbox = chosen;
    cfg.session_sandbox = chosen;
    cfg.declared_sandbox = None;
    // The mode is settled; the flag that chose it has no further say.
    cfg.sandbox_flag = None;

    let mut agent =
        Agent::new(cfg).map_err(|e| format!("failed to construct restored sub-agent: {e:#}"))?;

    if agent.sandbox_mode != expected {
        return Err(format!(
            "rebuilt sandbox {:?} does not match expected sandbox {:?}",
            agent.sandbox_mode, expected
        ));
    }
    if expected == record.sandbox
        && let Some(allow) = &record.allowed_tools
    {
        for name in allow {
            if agent.tools.get(name).is_none() {
                return Err(format!(
                    "recorded allowed tool '{name}' is not available in the rebuilt tool set"
                ));
            }
        }
    }

    agent.set_messages(saved.state.messages.clone());
    agent.last_prompt_tokens = saved.state.usage.last_prompt_tokens;
    if agent.context_window.is_none() {
        agent.context_window = saved.state.usage.context_window;
    }
    Ok(agent)
}

impl Agent {
    /// Abort and remove any live rebuilt restored sub-agents whose durable
    /// `(transcript_dir, transcript_stem)` is not in `incoming`.
    ///
    /// Called when adopting another session so restored runs from the session
    /// just left do not leak worker tasks, `BackgroundTask` rows, or registry
    /// entries into the newly adopted session, while preserving runs that
    /// belong to `incoming` (idempotent adopt).
    pub fn prune_stale_restored_runs(&self, incoming: &[crate::PersistedSubagentRun]) {
        self.background_stop().prune_stale_restored_runs(incoming);
    }

    /// Attempt to restore a persisted sub-agent run into a live, retained,
    /// steerable background sub-agent.
    ///
    /// Fails closed (`Err(reason)`) whenever the scope required by the active
    /// parent config (and its command-line sandbox flag, when one is in force)
    /// cannot be reconstructed, the snapshot is missing/empty, the transcript is
    /// compressed (`.jsonl.zst`), the retention window has already expired, or
    /// no async runtime is available to host the lingering worker task.
    ///
    /// `session_dir` is the owning session's on-disk directory: the record's
    /// relative `transcript_dir` and `cwd` resolve against it and the session's
    /// own working directory respectively.
    ///
    /// Returns `Ok(None)` when a live entry for `(record.transcript_dir,
    /// record.transcript_stem)` already exists in this agent's registry
    /// (idempotent adopt), or when the record was explicitly released
    /// ([`PersistedSubagentRun::released`]). Returns `Ok(Some((live_key, bg_id)))`
    /// when newly registered.
    pub fn restore_subagent_run(
        &self,
        parent_cfg: &AgentConfig,
        record: &crate::PersistedSubagentRun,
        saved: &crate::Session,
        target_transcript_dir: Option<&std::path::Path>,
        session_dir: &std::path::Path,
    ) -> std::result::Result<Option<(u64, u64)>, String> {
        if record.released {
            return Ok(None);
        }
        check_stem(record)?;
        let parent_now = hrdr_tools::canonicalize_nearest(&self.ctx.cwd);
        if parent_now != self.ctx.resolved_cwd {
            let parent_now_shown = hrdr_tools::plain_spelling(&parent_now);
            return Err(format!(
                "the session's working directory '{}' was replaced since the session opened — it \
                 now resolves to {}",
                self.ctx.cwd.display(),
                parent_now_shown.display()
            ));
        }
        let already_live = self.registry.with(|v| {
            v.iter().any(|e| {
                e.agent.is_some()
                    && e.transcript_dir.as_ref().map(ChildTranscriptDir::relative)
                        == Some(&record.transcript_dir)
                    && e.transcript_stem
                        .as_ref()
                        .is_some_and(|s| s.as_str() == record.transcript_stem)
            })
        });
        if already_live {
            return Ok(None);
        }

        let window = self.registry.retention_window();
        if record.finished_at.is_some()
            && crate::turn_state::retention_expired(
                record.finished_at,
                std::time::SystemTime::now(),
                window,
            )
        {
            return Err(format!(
                "retention window ({}) expired",
                crate::turn_loop::format_duration(window)
            ));
        }

        let Ok(rt_handle) = tokio::runtime::Handle::try_current() else {
            return Err("no async runtime available to host retained sub-agent".to_string());
        };

        // Overlay the parent agent's live resolved endpoint/credentials and
        // stricter sandbox onto `parent_cfg` so a `/model` switch before adopt
        // is reflected accurately.
        let mut effective_parent = parent_cfg.clone();
        effective_parent.model = self.resolved.reference().clone();
        effective_parent.base_url = self.resolved.base_url().to_string();
        effective_parent.api_key = self.resolved.api_key().map(str::to_string);
        effective_parent.api_version = self.resolved.api_version().map(str::to_string);
        effective_parent.headers = self.resolved.headers().to_vec();
        effective_parent.providers = self.providers.clone();
        effective_parent.read_only = effective_parent.read_only || self.read_only;
        if self.sandbox_mode.confinement_rank() > effective_parent.sandbox.confinement_rank() {
            effective_parent.sandbox = self.sandbox_mode;
        }
        // The fallback containment rule judges an uncanonical record against
        // the session's stored folder, which `/cwd` and resume move on the live
        // agent, not the config hrdr was launched with.
        let mut sub = rebuild_restored_agent(
            &effective_parent,
            &self.ctx.resolved_cwd,
            &self.ctx.cwd,
            session_dir,
            record,
            saved,
        )?;
        let restored_cwd = sub.ctx.cwd.clone();
        // The rebuilt agent's own capability, re-derived by `Agent::new` from
        // the active parent config, recorded sandbox and scope — never the bare
        // persisted flag.
        let read_only = sub.read_only();
        // The tree the restored run's slot counts against: the rebuilt agent's
        // resolved cwd is always set — `rebuild_restored_agent` roots it before
        // `Agent::new` — so there is no fallback spelling to reach for.
        let tree = slot_tree(&sub.ctx.resolved_cwd);
        sub.cost_total = Arc::clone(&self.cost_total);
        sub.cost_partial = Arc::clone(&self.cost_partial);
        // A restored jailed sub-agent gets no language servers either.
        if sub.sandbox_mode != hrdr_tools::SandboxMode::Jail {
            sub.ctx.lsp = self.ctx.lsp.clone();
        }

        let record_dir = record.transcript_dir_in(session_dir);
        let write_dir = target_transcript_dir
            .map(PathBuf::from)
            .or_else(|| (!record.transcript_dir.is_empty()).then(|| record_dir.clone()))
            .ok_or_else(|| "no sub-agent transcript directory available".to_string())?;
        let jsonl_path = write_dir.join(format!("{}.jsonl", record.transcript_stem));
        let record_jsonl_path = record_dir.join(format!("{}.jsonl", record.transcript_stem));
        if transcript_log::compressed_transcript_path(&jsonl_path).exists()
            || transcript_log::compressed_transcript_path(&record_jsonl_path).exists()
        {
            return Err("transcript is compressed (.jsonl.zst)".to_string());
        }
        let transcript = transcript_log::TranscriptLog::append(&jsonl_path)
            .map_err(|e| format!("could not open transcript for append: {e}"))?;
        if let Some(h) = transcript.highest_seq() {
            sub.stamp_source().seed_above(h);
        }
        let transcript = Arc::new(Mutex::new(transcript));

        // A fresh id from the session's counter. `record` comes from a session
        // file that `adopt_state_inner` seeded the counter from, so the id is
        // above `record.spawn_bg_id`, and the counter never repeats, so no newly
        // spawned task shares it. It is the run's registry key too.
        let actual_sandbox = sub.sandbox_policy().mode;
        let id = self.registry.next_id();
        let live_key = id;
        register_subagent_peer_tools(&mut sub, self.registry.clone(), live_key);
        let mailbox = Mailbox::new();
        let sub = AgentHandle::new(sub);
        let notify = Arc::new(tokio::sync::Notify::new());
        let settled_at = record
            .finished_at
            .unwrap_or_else(std::time::SystemTime::now);

        self.registry.register(AgentEntry {
            key: live_key,
            bg_id: Some(id),
            tool_id: None,
            label: record.label.clone(),
            profile: record.profile.clone(),
            model: record.model.model().to_string(),
            provider: Some(record.model.provider().to_string()),
            base_url: record.base_url.clone(),
            effort: None,
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: actual_sandbox,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage: saved.state.usage.clone(),
            events: registry::event_log(),
            stamp: sub.stamp_source(),
            chatgpt_plan: false,
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: TurnStats::default(),
            agent: Some(sub.clone()),
            mailbox: Arc::clone(&mailbox),
            running: false,
            compacting: false,
            done: true,
            delivered: true,
            pinned: false,
            transcript: Some(Arc::clone(&transcript)),
            transcript_dir: Some(ChildTranscriptDir::resolve(
                session_dir,
                record.transcript_dir.clone(),
            )),
            transcript_stem: Some(crate::SubagentId::new(record.transcript_stem.clone())),
            restored: Some(Arc::new(RestoredRun {
                record: record.clone(),
                history: saved.state.transcript.clone(),
                rebuild_error: None,
            })),
            retention: Retention {
                finished_at: Some(settled_at),
                cancelled: false,
                linger: Some(Arc::clone(&notify)),
                armed_window: None,
            },
            peer_access: false,
        });
        if let Some(mut g) = sub.try_lock() {
            g.attach_live(self.registry.clone(), live_key);
        }

        let header = format!("↳ task#{id} ({}): {}", record.model.model(), record.label);
        let Some(publication) = register_background_task(
            &self.ctx.background_tasks,
            &self.bg_handles,
            &self.ctx.background_gate,
            hrdr_tools::BackgroundTask {
                id,
                kind: hrdr_tools::BackgroundKind::Task,
                tool_id: None,
                label: record.label.clone(),
                log: header,
                done: true,
                result: None,
                delivered: true,
                cancelled: false,
                finished_at: Some(settled_at),
                ..Default::default()
            },
        ) else {
            self.registry.discard_spawned_run(id, None);
            return Err("the agent was replaced during the restore".to_string());
        };
        let snapshot = RunSnapshot {
            path: Some(write_dir.join(format!("{}.json", record.transcript_stem))),
            name: record.label.clone(),
            read_only,
            model: record.model.clone(),
            base_url: record.base_url.clone(),
            cwd: restored_cwd.display().to_string(),
            unix_style_paths: record.unix_style_paths,
        };
        let write_capable = !read_only;
        let cap = if write_capable {
            parent_cfg.max_write_subagents
        } else {
            parent_cfg.max_readonly_subagents
        };
        let slots = Arc::clone(&self.subagent_slots);
        let handle = spawn_retained_worker(
            &rt_handle,
            id,
            live_key,
            sub,
            mailbox,
            snapshot,
            Some(Arc::clone(&transcript)),
            Some(transcript),
            read_only,
            write_capable,
            slots,
            cap,
            tree,
            Arc::clone(&self.ctx.background_tasks),
            Arc::clone(&self.ctx.background_tasks),
            self.registry.clone(),
            self.registry.clone(),
            WorkerStart::Restored { notify },
        );
        publication.publish(id, handle);
        Ok(Some((live_key, id)))
    }
}
