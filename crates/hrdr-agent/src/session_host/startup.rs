//! Starting a session host: applying config, model and trust, probing an
//! uncatalogued local endpoint, building the agent, installing the ask queue
//! and recording startup notices.

use std::path::{
    Path,
    PathBuf,
};
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use super::ask::AskBroker;
use super::events::HostEvents;
use super::host::{
    HostParts,
    LiveHosts,
    SessionHost,
};
use super::stream;
use super::types::{
    AskPolicy,
    PendingAsk,
    Persistence,
    SessionError,
    SessionId,
    SessionPolicy,
    SessionServiceConfig,
    SessionSpec,
    TrustMode,
};
use crate::{
    Agent,
    AgentConfig,
    AgentHandle,
    MAIN_KEY,
    ModelRef,
    SessionLock,
    SessionNaming,
    SessionState,
    SessionStore,
};

/// Process-local sequence that keeps minted session ids unique in a process.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(0);

/// Budget for the startup context-window probe of an uncatalogued local
/// endpoint.
const CONTEXT_WINDOW_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// A freshly minted session id, with the file guards a persisted session must
/// hold for its lifetime.
pub(super) struct MintedSession {
    pub(super) id: SessionId,
    pub(super) open_lock: Option<crate::SessionLock>,
    pub(super) reservation: Option<crate::Reservation>,
}

/// Mint a unique session id for a new session. Ephemeral sessions use the
/// headless `run-<pid>` form and write no session files; persisted sessions
/// mint their file id through the persisted-id convention
/// ([`crate::unique_session_id_in`]) and hold the session's open lock.
///
/// # Errors
///
/// [`SessionError::Busy`] when the minted id's open lock is already held by
/// another live instance.
pub(super) fn mint_session_id(
    store: &SessionStore,
    persistence: Persistence,
    cwd: &Path,
    name: Option<&str>,
) -> Result<MintedSession, SessionError> {
    match persistence {
        Persistence::Ephemeral => {
            let seq = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let id = if seq == 0 {
                format!("run-{pid}")
            } else {
                format!("run-{pid}-{seq}")
            };
            Ok(MintedSession {
                id: SessionId::new(id),
                open_lock: None,
                reservation: None,
            })
        }
        Persistence::Save => {
            let cwd = cwd.display().to_string();
            let name = name
                .filter(|name| !name.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| crate::default_session_name(&cwd));
            let (id, reservation) = crate::unique_session_id_in(store, &cwd, &name);
            let open_lock = crate::acquire_session_lock_in(store, &cwd, &id).map_err(|busy| {
                SessionError::Busy {
                    holder: (busy.pid != 0)
                        .then(|| format!("pid {} (started {})", busy.pid, busy.started)),
                }
            })?;
            Ok(MintedSession {
                id: SessionId::new(id),
                open_lock: Some(open_lock),
                reservation: Some(reservation),
            })
        }
    }
}

/// Apply the session's persistence policy to its agent config: an ephemeral
/// session writes no session files, but keeps a child transcript directory the
/// caller configured (so `hrdr run` still persists delegated sub-agent
/// transcripts); persisted sessions nest sub-agent transcripts under the
/// session's directory in `store`.
pub(super) fn apply_persistence(
    config: &mut AgentConfig,
    persistence: Persistence,
    id: &SessionId,
    store: &SessionStore,
) {
    match persistence {
        Persistence::Ephemeral => {}
        Persistence::Save => {
            let child_dir =
                store.child_transcript_dir(&config.cwd.display().to_string(), id.as_str());
            config.child_transcript_dir = Some(Arc::new(Mutex::new(Some(child_dir))));
        }
    }
}

/// Build and start one new session host.
pub(super) async fn start_session(
    service: &SessionServiceConfig,
    store: &SessionStore,
    spec: &SessionSpec,
    trust: TrustMode,
    minted: MintedSession,
    writer_start: Option<super::writers::WriterStartLock>,
    live_hosts: LiveHosts,
) -> Result<Arc<SessionHost>, SessionError> {
    let config = prepare_config(service, spec, trust)?;
    if config.narrowing.no_messaging {
        super::writers::check_writer_conflict(
            store,
            &spec.cwd,
            &minted.id,
            config.is_read_only(),
            &live_hosts,
        )?;
    }
    // The open lock (or reservation) is on disk and the conflict check has run;
    // release the writer-start serialisation before the expensive host build.
    drop(writer_start);
    let id = minted.id.clone();
    let stored_state = SessionState {
        name: spec.name.clone().unwrap_or_default(),
        named_by_user: spec
            .name
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty()),
        profile: spec.profile.clone().filter(|name| !name.trim().is_empty()),
        read_only: config.is_read_only(),
        model: config.model.clone(),
        cwd: spec.cwd.display().to_string(),
        ..Default::default()
    };
    build_host(BuildHostParams {
        cwd: spec.cwd.clone(),
        id,
        config,
        stored_state,
        restored: None,
        open_lock: minted.open_lock,
        session_id_reservation: minted.reservation,
        persistence: spec.persistence,
        wait_for_subagents: spec.wait_for_subagents,
        ask_policy: service.ask_policy,
        trusted: matches!(trust, TrustMode::Trusted),
        live_hosts,
        startup_notices: Vec::new(),
        sessions: store.clone(),
    })
    .await
}

/// Build and start a host from a saved session's state, taking ownership of the
/// open lock already acquired for it.
#[expect(
    clippy::too_many_arguments,
    reason = "threads the host-restore pieces plus the store they read and write"
)]
pub(super) async fn start_restored(
    service: &SessionServiceConfig,
    store: &SessionStore,
    state: SessionState,
    id: SessionId,
    open_lock: SessionLock,
    writer_start: super::writers::WriterStartLock,
    live_hosts: LiveHosts,
    options: &super::types::ResumeOptions,
) -> Result<Arc<SessionHost>, SessionError> {
    // Read before `restored()` clears `active_background_tasks`.
    let highest_persisted_id = state.highest_persisted_id();
    let mut state = state.restored();
    let cwd = if state.cwd.trim().is_empty() {
        return Err(SessionError::Config(
            "the saved session has no working directory".to_string(),
        ));
    } else {
        PathBuf::from(&state.cwd)
    };
    let trust = options.trust.unwrap_or(service.trust);
    let (config, notices) = prepare_restored_config(service, &cwd, &state, options)?;
    if config.narrowing.no_messaging {
        super::writers::check_writer_conflict(
            store,
            &cwd,
            &id,
            config.is_read_only(),
            &live_hosts,
        )?;
    }
    // The open lock is held and the conflict check has run; release the
    // writer-start serialisation before the expensive host build.
    drop(writer_start);
    let effective_read_only = config.is_read_only();
    let requested_profile = options
        .profile
        .clone()
        .filter(|name| !name.trim().is_empty());
    state.read_only = effective_read_only;
    if requested_profile.is_some() {
        state.profile = requested_profile;
    }
    let restored = RestoredSession {
        state: state.clone(),
        highest_persisted_id,
    };
    build_host(BuildHostParams {
        cwd,
        id,
        config,
        stored_state: state,
        restored: Some(restored),
        open_lock: Some(open_lock),
        session_id_reservation: None,
        persistence: Persistence::Save,
        wait_for_subagents: options.wait_for_subagents,
        ask_policy: service.ask_policy,
        trusted: matches!(trust, TrustMode::Trusted),
        live_hosts,
        startup_notices: notices,
        sessions: store.clone(),
    })
    .await
}

/// The pieces one host build needs.
struct BuildHostParams {
    cwd: PathBuf,
    id: SessionId,
    config: AgentConfig,
    stored_state: SessionState,
    restored: Option<RestoredSession>,
    open_lock: Option<SessionLock>,
    session_id_reservation: Option<crate::Reservation>,
    persistence: Persistence,
    wait_for_subagents: bool,
    ask_policy: AskPolicy,
    trusted: bool,
    live_hosts: LiveHosts,
    startup_notices: Vec<String>,
    sessions: SessionStore,
}

/// A saved session's restored state plus the id high-water mark read before
/// [`SessionState::restored`] dropped the dead background task ids.
struct RestoredSession {
    state: SessionState,
    highest_persisted_id: u64,
}

async fn build_host(mut params: BuildHostParams) -> Result<Arc<SessionHost>, SessionError> {
    apply_persistence(
        &mut params.config,
        params.persistence,
        &params.id,
        &params.sessions,
    );
    if params.config.narrowing.no_messaging {
        let mut kept = Vec::with_capacity(params.config.mcp.len());
        for cfg in params.config.mcp.drain(..) {
            if cfg.invokes_hrdr_mcp() {
                params.startup_notices.push(format!(
                    "MCP '{}' skipped: an MCP session cannot launch `hrdr mcp` or \
                     `hrdr __session serve`",
                    cfg.name
                ));
            } else {
                kept.push(cfg);
            }
        }
        params.config.mcp = kept;
    }
    let mut redaction_secrets = crate::secrets_from_config(&params.config);
    let idle_nudge_timeout_secs = params.config.idle_nudge_timeout_secs;
    let naming: SessionNaming = params.config.session_naming;
    let unix_style_paths = params.config.unix_style_paths;
    let profile = params.stored_state.profile.clone();
    if params.restored.is_none() {
        probe_context_window(&mut params.config).await;
    }
    let parent_cfg = params.restored.as_ref().map(|_| params.config.clone());
    let cwd = params.cwd.clone();
    let id = params.id.clone();
    let narrowing = params.config.narrowing;
    let max_cost_usd = params.config.max_cost;
    let mut agent =
        Agent::new(params.config).map_err(|error| SessionError::Config(format!("{error:#}")))?;
    if let Some(key) = agent.resolved().api_key() {
        crate::redact::push_secret(&mut redaction_secrets, key);
    }
    for (_, value) in agent.resolved().headers() {
        crate::redact::push_secret(&mut redaction_secrets, value);
    }
    let policy = SessionPolicy {
        sandbox: agent.sandbox_policy().mode,
        read_only: agent.read_only(),
        no_background: narrowing.no_background,
        no_watches: narrowing.no_watches,
        no_messaging: narrowing.no_messaging,
        profile: profile.clone(),
    };
    params.stored_state.read_only = policy.read_only;
    agent.set_session_id(id.as_str().to_string());
    if params.wait_for_subagents || matches!(params.persistence, Persistence::Ephemeral) {
        agent.set_after_turn_end(hrdr_tools::AfterTurnEnd::WaitedFor);
    }
    let registry = agent.registry();
    if let Some(restored) = &params.restored {
        restore_agent_state(
            &mut agent,
            &registry,
            parent_cfg
                .as_ref()
                .expect("parent config was cloned for a restore"),
            &params.sessions,
            &cwd,
            &id,
            restored,
        );
    }
    let events = Arc::new(HostEvents::new(redaction_secrets.clone()));
    let ask = match params.ask_policy {
        AskPolicy::FailClosed => AskBroker::start_fail_closed(),
        AskPolicy::Interactive => AskBroker::start_interactive(
            Arc::clone(&events),
            redaction_secrets.clone(),
            registry.ids(),
        ),
    };
    let ask_queue = ask.queue();
    agent.set_ask_queue(Some(ask_queue.clone()));
    registry.set_ask_queue(Some(ask_queue));
    // A queued question the previous run left open comes back into the queue,
    // announced on the event log so a client attaching to this host shows it.
    let restored_asks: Vec<PendingAsk> = std::mem::take(&mut params.stored_state.pending_asks)
        .iter()
        .map(PendingAsk::from)
        .collect();
    if !restored_asks.is_empty() {
        ask.restore_questions(restored_asks, &events);
    }
    let mcp_notices = agent.connect_mcp().await;
    let hook_notes = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await;
    let model = agent.model_ref().clone();
    let provider = Some(agent.provider_name().to_string());
    let base_url = agent.resolved().base_url().to_string();
    let mailbox = crate::Mailbox::new();
    let handle = AgentHandle::new(agent);
    let main_usage = params
        .restored
        .as_ref()
        .map(|restored| durable_usage(&restored.state.usage))
        .unwrap_or_default();
    registry.register_session(
        handle.clone(),
        Arc::clone(&mailbox),
        model.model().to_string(),
        provider,
        base_url,
        main_usage,
    );
    {
        let mut guard = handle.lock().await;
        guard.attach_live(registry.clone(), MAIN_KEY);
    }
    if matches!(params.persistence, Persistence::Save) {
        let transcript = params
            .sessions
            .session_jsonl(&cwd.display().to_string(), id.as_str());
        registry.attach_transcript(MAIN_KEY, &transcript);
    }
    stream::install_event_tap(&registry, Arc::clone(&events));
    // This host has no panes: only the TUI, which attaches, replays the agents'
    // own logs.
    registry.discard_event_logs();
    params.startup_notices.extend(mcp_notices);
    params.startup_notices.extend(hook_notes);
    for notice in params.startup_notices {
        registry.record(MAIN_KEY, crate::AgentEvent::Notice(notice));
    }
    Ok(Arc::new(SessionHost::new(HostParts {
        id,
        cwd,
        model,
        registry,
        mailbox,
        agent: handle,
        events,
        ask,
        live_hosts: Arc::downgrade(&params.live_hosts),
        session_open_lock: params.open_lock,
        session_id_reservation: params.session_id_reservation,
        persistence: params.persistence,
        wait_for_subagents: params.wait_for_subagents,
        attached: false,
        idle_nudge_timeout_secs,
        profile,
        naming,
        unix_style_paths,
        policy,
        trusted: params.trusted,
        max_cost_usd,
        redaction_secrets,
        session_state: params.stored_state,
        sessions: params.sessions,
    })))
}

/// The persisted usage with an untrusted spend total sanitised, matching
/// [`crate::trusted_spend`].
fn durable_usage(usage: &crate::AgentUsage) -> crate::AgentUsage {
    let mut usage = usage.clone();
    let (cost_usd, cost_partial) = crate::trusted_spend(usage.cost_usd, usage.cost_partial);
    usage.cost_usd = cost_usd;
    usage.cost_partial = cost_partial;
    usage
}

/// Re-apply a saved conversation's state to the freshly built agent and its
/// registry, before the host starts recording any new events.
fn restore_agent_state(
    agent: &mut Agent,
    registry: &crate::AgentRegistry,
    parent_cfg: &AgentConfig,
    sessions: &SessionStore,
    cwd: &Path,
    id: &SessionId,
    restored: &RestoredSession,
) {
    let state = &restored.state;
    agent.set_messages(state.messages.clone());
    if let Ok(mut todos) = agent.todos().lock() {
        *todos = state.todos.clone();
    }
    if let Ok(mut goal) = agent.goal().lock() {
        *goal = state.goal.clone().and_then(|mut goal| {
            goal.content = hrdr_tools::normalize_goal_content(&goal.content);
            (!goal.content.is_empty()).then_some(goal)
        });
    }
    let binding = state
        .acp_session
        .clone()
        .filter(|binding| binding.provider == agent.model_ref().provider().as_str());
    agent.set_acp_session_binding(binding);
    registry.ids().seed_above(restored.highest_persisted_id);
    registry.seed_session_spend(state.usage.cost_usd, state.usage.cost_partial);
    registry.set_subagent_runs(state.subagent_runs.clone());
    restore_subagent_rows(agent, registry, parent_cfg, sessions, cwd, id, state);
}

/// Restore the delegated runs a resumed session carried, mirroring the TUI's
/// `App::restore_subagent_rows`: rebuild each run into a live retained
/// sub-agent when its recorded scope verifies, or register a view-only row with
/// the reason it stayed view-only.
fn restore_subagent_rows(
    agent: &mut Agent,
    registry: &crate::AgentRegistry,
    parent_cfg: &AgentConfig,
    sessions: &SessionStore,
    cwd: &Path,
    id: &SessionId,
    state: &SessionState,
) {
    let runs: Vec<_> = state
        .subagent_runs
        .iter()
        .filter(|run| !run.released)
        .cloned()
        .collect();
    registry.clear_restored();
    agent.prune_stale_restored_runs(&runs);
    if runs.is_empty() {
        return;
    }
    let subagent_dir = sessions.child_transcript_dir(&cwd.display().to_string(), id.as_str());
    let session_dir = sessions.cwd_dir(&cwd.display().to_string());
    let unix_style_paths = parent_cfg.unix_style_paths;
    for run in runs {
        match run.load(&session_dir, unix_style_paths) {
            Ok(Some(saved)) => {
                let rebuild_error = match agent.restore_subagent_run(
                    parent_cfg,
                    &run,
                    &saved,
                    Some(subagent_dir.dir()),
                    &session_dir,
                ) {
                    Ok(_) => continue,
                    Err(reason) => Some(reason),
                };
                registry.register_restored_run_with_reason(
                    run,
                    saved.state.transcript,
                    saved.state.usage,
                    rebuild_error,
                    &session_dir,
                );
            }
            Ok(None) => {
                registry.register_restored_run_with_reason(
                    run,
                    vec![crate::Entry::system(
                        "transcript gone — this run's saved state is no longer on disk, so its \
                         history cannot be shown",
                    )],
                    crate::AgentUsage::default(),
                    Some("saved state is no longer on disk".to_string()),
                    &session_dir,
                );
            }
            Err(error) => {
                let reason = format!("saved state could not be read: {error:#}");
                registry.register_restored_run_with_reason(
                    run,
                    vec![crate::Entry::system(format!(
                        "transcript gone — this run's {reason}"
                    ))],
                    crate::AgentUsage::default(),
                    Some(reason),
                    &session_dir,
                );
            }
        }
    }
}

fn prepare_config(
    service: &SessionServiceConfig,
    spec: &SessionSpec,
    trust: TrustMode,
) -> Result<AgentConfig, SessionError> {
    let mut config = service.config.clone();
    config.cwd.clone_from(&spec.cwd);
    config.resolved_cwd = None;
    let narrowing = config.narrowing.merge(spec.narrowing);
    config.narrowing = narrowing;
    if narrowing.read_only {
        config.read_only = true;
    }
    let base_read_only = config.read_only;
    let base_max_steps = config.max_steps;
    let base_sandbox = config.sandbox;
    let base_session_sandbox = config.session_sandbox;
    let base_declared_sandbox = config.declared_sandbox;
    let base_sandbox_flag = config.sandbox_flag;
    let base_allowed_tools = config.allowed_tools.clone();
    apply_trust(&mut config, trust);
    if let Some(name) = spec
        .profile
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        let profile = crate::resolve_main_agent_profile(&config, name)
            .map_err(|error| SessionError::Config(format!("{error:#}")))?;
        config = crate::config_for_agent_profile(&config, &profile)
            .map_err(|error| SessionError::Config(format!("{error:#}")))?;
        // A profile may narrow the service's policy but never widen it.
        config.read_only |= base_read_only;
        config.max_steps = base_max_steps.min(config.max_steps);
        config.narrowing = narrowing;
        if base_sandbox.confinement_rank() > config.sandbox.confinement_rank() {
            config.sandbox = base_sandbox;
            config.session_sandbox = base_session_sandbox;
            config.declared_sandbox = base_declared_sandbox;
            config.sandbox_flag = base_sandbox_flag;
        }
        keep_narrowed_tools(&base_allowed_tools, &mut config.allowed_tools);
    }
    if let Some(reference) = &spec.model {
        apply_model(&mut config, reference)?;
    }
    // A profile can never relax an untrusted directory's jail; re-assert it.
    if matches!(trust, TrustMode::Untrusted) {
        apply_trust(&mut config, trust);
    }
    refuse_jailed_acp(&config)?;
    Ok(config)
}

fn prepare_restored_config(
    service: &SessionServiceConfig,
    cwd: &Path,
    state: &SessionState,
    options: &super::types::ResumeOptions,
) -> Result<(AgentConfig, Vec<String>), SessionError> {
    let trust = options.trust.unwrap_or(service.trust);
    let mut config = service.config.clone();
    config.cwd = cwd.to_path_buf();
    config.resolved_cwd = None;
    let mut narrowing = config.narrowing.merge(options.narrowing);
    narrowing.read_only |= state.read_only;
    config.narrowing = narrowing;
    if narrowing.read_only {
        config.read_only = true;
    }
    apply_trust(&mut config, trust);
    let mut notices = Vec::new();
    let configured_window = config.context_window;
    if let Some(reference) = &options.model {
        apply_model(&mut config, reference)?;
    } else if !state.model.model().is_empty() && state.model != config.model {
        match apply_model(&mut config, &state.model) {
            Ok(()) => {}
            Err(error) => notices.push(format!(
                "saved model '{}' is not available ({error}); using the configured model",
                state.model
            )),
        }
    }
    if config.context_window.is_none() {
        config.context_window = state.usage.context_window.or(configured_window);
    }
    if let Some(name) = state
        .profile
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        apply_persisted_profile(&mut config, name);
    }
    if let Some(name) = options
        .profile
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        apply_requested_profile(&mut config, name)?;
    }
    if narrowing.read_only {
        config.read_only = true;
    }
    if state.jailed {
        config.apply_jail();
    }
    // A profile can never relax an untrusted directory's jail; re-assert it.
    if matches!(trust, TrustMode::Untrusted) {
        apply_trust(&mut config, trust);
    }
    refuse_jailed_acp(&config)?;
    Ok((config, notices))
}

/// Re-apply a persisted profile only where its fields narrow the active config.
/// A profile that cannot be resolved (or whose model cannot) is skipped rather
/// than allowed to widen anything; a narrower read-only, sandbox, tool list or
/// per-agent limit still applies.
fn apply_persisted_profile(config: &mut AgentConfig, name: &str) {
    let Ok(profile) = crate::resolve_main_agent_profile(config, name) else {
        return;
    };
    let Ok(candidate) = crate::config_for_agent_profile(config, &profile) else {
        return;
    };
    apply_candidate_narrowing(config, &candidate);
}

/// Apply a caller-requested profile on resume, where an unresolvable name is an
/// error rather than silently skipped, and every field only narrows.
fn apply_requested_profile(config: &mut AgentConfig, name: &str) -> Result<(), SessionError> {
    let profile = crate::resolve_main_agent_profile(config, name)
        .map_err(|error| SessionError::Config(format!("{error:#}")))?;
    let candidate = crate::config_for_agent_profile(config, &profile)
        .map_err(|error| SessionError::Config(format!("{error:#}")))?;
    apply_candidate_narrowing(config, &candidate);
    Ok(())
}

fn apply_candidate_narrowing(config: &mut AgentConfig, candidate: &AgentConfig) {
    config.read_only |= candidate.read_only;
    if candidate.sandbox.confinement_rank() > config.sandbox.confinement_rank() {
        config.sandbox = candidate.sandbox;
        config.session_sandbox = candidate.session_sandbox;
        config.declared_sandbox = candidate.declared_sandbox;
        config.sandbox_flag = candidate.sandbox_flag;
    }
    config.allowed_tools = match (&config.allowed_tools, &candidate.allowed_tools) {
        (None, Some(tools)) => Some(tools.clone()),
        (Some(base), Some(tools)) => Some(
            base.iter()
                .filter(|tool| tools.contains(tool))
                .cloned()
                .collect(),
        ),
        (base, None) => base.clone(),
    };
    if candidate.agent_prompt.is_some() {
        config.agent_prompt = candidate.agent_prompt.clone();
    }
    if candidate.temperature.is_some() {
        config.temperature = candidate.temperature;
    }
    if candidate.effort.is_some() {
        config.effort = candidate.effort.clone();
    }
    if candidate.max_steps < config.max_steps {
        config.max_steps = candidate.max_steps;
    }
}

fn apply_model(config: &mut AgentConfig, reference: &ModelRef) -> Result<(), SessionError> {
    let resolved = crate::resolve(reference, config, None)
        .map_err(|error| SessionError::Config(format!("{error:#}")))?;
    let resolved = crate::oauth_derived(resolved);
    let prev_base_url = config.base_url.clone();
    let changed = &config.model != reference;
    config.model.clone_from(reference);
    config.base_url = resolved.base_url().to_string();
    config.api_key = resolved.api_key().map(str::to_string);
    config.api_version = resolved.api_version().map(str::to_string);
    config.headers = resolved.headers().to_vec();
    if changed || resolved.base_url() != prev_base_url {
        config.context_window = resolved.context_window();
    }
    Ok(())
}

fn apply_trust(config: &mut AgentConfig, trust: TrustMode) {
    match trust {
        TrustMode::Trusted => config.project_trusted = true,
        TrustMode::Untrusted => {
            config.project_trusted = false;
            config.apply_untrusted_jail();
        }
    }
}

fn keep_narrowed_tools(base: &Option<Vec<String>>, candidate: &mut Option<Vec<String>>) {
    match (base, candidate) {
        (Some(base), Some(candidate)) => {
            candidate.retain(|tool| base.contains(tool));
        }
        (Some(base), slot) => *slot = Some(base.clone()),
        (None, _) => {}
    }
}

fn refuse_jailed_acp(config: &AgentConfig) -> Result<(), SessionError> {
    if config.is_jailed()
        && let Some(acp) = config.resolve_acp_provider(config.model.provider().as_str())
    {
        return Err(SessionError::Config(
            crate::acp::jail_refusal(&acp.name).to_string(),
        ));
    }
    Ok(())
}

async fn probe_context_window(config: &mut AgentConfig) {
    if config.context_window.is_some()
        || config
            .resolve_acp_provider(config.model.provider().as_str())
            .is_some()
        || config.base_url == crate::CHATGPT_CODEX_BASE_URL
        || crate::context_window_for(
            Some(config.model.provider().as_str()),
            &config.base_url,
            config.model.model(),
        )
        .is_some()
    {
        return;
    }
    let probe = hrdr_llm::Client::new(
        config.base_url.clone(),
        config.api_key.clone(),
        config.model.model().to_string(),
    );
    config.context_window =
        tokio::time::timeout(CONTEXT_WINDOW_PROBE_TIMEOUT, probe.context_window())
            .await
            .ok()
            .flatten();
}
