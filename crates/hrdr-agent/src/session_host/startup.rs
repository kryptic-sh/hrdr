//! Starting a session host: applying config, model and trust, probing an
//! uncatalogued local endpoint, building the agent, installing the ask queue
//! and recording startup notices.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::ask::AskBroker;
use super::events::HostEvents;
use super::host::{HostParts, LiveHosts, SessionHost};
use super::stream;
use super::types::{
    AskPolicy, Persistence, SessionError, SessionId, SessionServiceConfig, SessionSpec, TrustMode,
};
use crate::{Agent, AgentConfig, AgentHandle, MAIN_KEY, ModelRef};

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
/// ([`crate::unique_session_id`]) and hold the session's open lock.
///
/// # Errors
///
/// [`SessionError::Refused`] when the minted id's open lock is already held by
/// another live instance.
pub(super) fn mint_session_id(
    persistence: Persistence,
    cwd: &Path,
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
            let name = crate::default_session_name(&cwd);
            let (id, reservation) = crate::unique_session_id(&cwd, &name);
            let open_lock = crate::acquire_session_lock(&cwd, &id).map_err(|busy| {
                SessionError::Refused(format!(
                    "session {id} is open in another hrdr instance (pid {})",
                    busy.pid
                ))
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
/// session's directory.
pub(super) fn apply_persistence(
    config: &mut AgentConfig,
    persistence: Persistence,
    id: &SessionId,
) {
    match persistence {
        Persistence::Ephemeral => {}
        Persistence::Save => {
            let child_dir =
                crate::child_transcript_dir(&config.cwd.display().to_string(), id.as_str());
            config.child_transcript_dir = Some(Arc::new(Mutex::new(Some(child_dir))));
        }
    }
}

/// Build and start one session host.
pub(super) async fn start_session(
    service: &SessionServiceConfig,
    spec: &SessionSpec,
    minted: MintedSession,
    live_hosts: LiveHosts,
) -> Result<Arc<SessionHost>, SessionError> {
    let id = minted.id.clone();
    let mut config = prepare_config(service, spec)?;
    apply_persistence(&mut config, spec.persistence, &id);
    let idle_nudge_timeout_secs = config.idle_nudge_timeout_secs;
    probe_context_window(&mut config).await;
    let mut agent =
        Agent::new(config).map_err(|error| SessionError::Config(format!("{error:#}")))?;
    agent.set_session_id(id.as_str().to_string());
    if matches!(spec.persistence, Persistence::Ephemeral) {
        agent.set_after_turn_end(hrdr_tools::AfterTurnEnd::WaitedFor);
    }
    let registry = agent.registry();
    let AskPolicy::FailClosed = service.ask_policy;
    let ask = AskBroker::start_fail_closed();
    let ask_queue = ask.queue();
    agent.set_ask_queue(Some(ask_queue.clone()));
    registry.set_ask_queue(Some(ask_queue));
    let mcp_notices = agent.connect_mcp().await;
    let hook_notes = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await;
    let model = agent.model_ref().clone();
    let provider = Some(agent.provider_name().to_string());
    let base_url = agent.resolved().base_url().to_string();
    let mailbox = crate::Mailbox::new();
    let handle = AgentHandle::new(agent);
    registry.register_session(
        handle.clone(),
        Arc::clone(&mailbox),
        model.model().to_string(),
        provider,
        base_url,
        crate::AgentUsage::default(),
    );
    {
        let mut guard = handle.lock().await;
        guard.attach_live(registry.clone(), MAIN_KEY);
    }
    let events = Arc::new(HostEvents::new());
    stream::install_event_tap(&registry, Arc::clone(&events));
    for notice in mcp_notices.into_iter().chain(hook_notes) {
        registry.record(MAIN_KEY, crate::AgentEvent::Notice(notice));
    }
    Ok(Arc::new(SessionHost::new(HostParts {
        id,
        cwd: spec.cwd.clone(),
        model,
        registry,
        mailbox,
        agent: handle,
        events,
        ask,
        live_hosts,
        session_open_lock: minted.open_lock,
        session_id_reservation: minted.reservation,
        persistence: spec.persistence,
        idle_nudge_timeout_secs,
    })))
}

fn prepare_config(
    service: &SessionServiceConfig,
    spec: &SessionSpec,
) -> Result<AgentConfig, SessionError> {
    let mut config = service.config.clone();
    config.cwd.clone_from(&spec.cwd);
    config.resolved_cwd = None;
    apply_trust(&mut config, service.trust);
    if let Some(reference) = &spec.model {
        apply_model(&mut config, reference)?;
    }
    if config.is_jailed()
        && let Some(acp) = config.resolve_acp_provider(config.model.provider().as_str())
    {
        return Err(SessionError::Config(
            crate::acp::jail_refusal(&acp.name).to_string(),
        ));
    }
    Ok(config)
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
