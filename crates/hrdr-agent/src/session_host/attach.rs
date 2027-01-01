//! Attaching a host around a main agent a frontend still owns.

use std::sync::Arc;

use super::ask::AskBroker;
use super::events::HostEvents;
use super::host::{
    HostParts,
    SessionHandle,
    SessionHost,
};
use super::startup;
use super::stream;
use super::types::{
    AskPolicy,
    Persistence,
    SessionError,
    SessionPolicy,
};
use crate::{
    AgentConfig,
    AgentHandle,
    AgentRegistry,
    Mailbox,
    SessionState,
    SessionStore,
};

/// Attach a session host around an already-built main agent, registry and
/// mailbox. The host owns the ask broker and event log; the caller keeps
/// startup, persistence and background delivery until it hands those over.
///
/// # Errors
///
/// Returns the error minting the attached session's in-memory id reports.
pub fn attach_main_agent(
    config: &AgentConfig,
    registry: AgentRegistry,
    mailbox: Arc<Mailbox>,
    agent: AgentHandle,
    ask_policy: AskPolicy,
) -> Result<SessionHandle, SessionError> {
    // An attached host is ephemeral: it writes no session files, so the store
    // is never consulted for it.
    let sessions = SessionStore::at_default();
    let minted = startup::mint_session_id(&sessions, Persistence::Ephemeral, &config.cwd, None)?;
    let redaction_secrets = crate::secrets_from_config(config);
    let events = Arc::new(HostEvents::new(redaction_secrets.clone()));
    let ask = match ask_policy {
        AskPolicy::FailClosed => AskBroker::start_fail_closed(),
        AskPolicy::Interactive => AskBroker::start_interactive(
            Arc::clone(&events),
            redaction_secrets.clone(),
            registry.ids(),
        ),
    };
    let queue = ask.queue();
    registry.set_ask_queue(Some(queue.clone()));
    if let Some(mut guard) = agent.try_lock() {
        guard.set_ask_queue(Some(queue.clone()));
        guard.set_after_turn_end(hrdr_tools::AfterTurnEnd::Woken);
    } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let agent = agent.clone();
        runtime.spawn(async move {
            let mut guard = agent.lock().await;
            guard.set_ask_queue(Some(queue));
            guard.set_after_turn_end(hrdr_tools::AfterTurnEnd::Woken);
        });
    }
    stream::install_event_tap(&registry, Arc::clone(&events));
    let policy = SessionPolicy {
        sandbox: agent.sandbox_policy().mode,
        read_only: config.is_read_only(),
        no_background: config.narrowing.no_background,
        no_watches: config.narrowing.no_watches,
        no_messaging: config.narrowing.no_messaging,
        profile: None,
    };
    let session_state = SessionState {
        read_only: policy.read_only,
        model: config.model.clone(),
        base_url: config.base_url.clone(),
        cwd: config.cwd.display().to_string(),
        ..Default::default()
    };
    let host = SessionHost::new(HostParts {
        id: minted.id,
        cwd: config.cwd.clone(),
        model: config.model.clone(),
        registry,
        mailbox,
        agent,
        events,
        ask,
        live_hosts: std::sync::Weak::new(),
        session_open_lock: minted.open_lock,
        session_id_reservation: minted.reservation,
        persistence: Persistence::Ephemeral,
        wait_for_subagents: false,
        attached: true,
        idle_nudge_timeout_secs: None,
        profile: None,
        naming: config.session_naming,
        unix_style_paths: config.unix_style_paths,
        policy,
        trusted: config.project_trusted,
        max_cost_usd: config.max_cost,
        redaction_secrets,
        session_state,
        sessions,
    });
    Ok(SessionHandle::from_host(Arc::new(host)))
}
