//! Dispatch and handlers for the nine MCP session tools.

use std::collections::HashSet;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::Arc;

use hrdr_agent::session_host::{
    OwnerClient,
    OwnerDescriptor,
    OwnerRequest,
    fetch_snapshot,
    find_live_owner,
    list_live_owners,
    reap_owner_descriptor,
};
use hrdr_agent::{
    AgentRef,
    CommandAck,
    ModelRef,
    ModelSpec,
    Narrowing,
    Persistence,
    ResumeOptions,
    SessionCommand,
    SessionError,
    SessionId,
    SessionSnapshot,
    SessionSpec,
    SessionStatus,
    SessionSummary,
    Steer,
    TrustMode,
};
use serde_json::{
    Value,
    json,
};

use super::owners::{
    DetachedOutcome,
    spawn_owner,
};
use super::tools::{
    CancelArgs,
    CloseArgs,
    ListArgs,
    ReportArgs,
    ResumeArgs,
    SendArgs,
    StartArgs,
    StatusArgs,
    parse_args,
};
use super::{
    ServerState,
    SessionTarget,
    json as json_out,
};

pub(crate) async fn dispatch_tool(
    state: &Arc<ServerState>,
    name: &str,
    arguments: Value,
    progress_token: Option<Value>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<String, String> {
    let value = match name {
        "session_start" => session_start(state, arguments).await?,
        "session_send" => session_send(state, arguments).await?,
        "session_wait" => {
            let args = parse_args::<super::tools::WaitArgs>(name, &arguments)?;
            return super::wait::session_wait(state, args, progress_token, cancel).await;
        }
        "session_status" => session_status(state, arguments).await?,
        "session_report" => session_report(state, arguments).await?,
        "session_cancel" => session_cancel(state, arguments).await?,
        "session_list" => session_list(state, arguments).await?,
        "session_resume" => session_resume(state, arguments).await?,
        "session_close" => session_close(state, arguments).await?,
        other => {
            return Err(format!(
                "unknown tool {other:?}; available tools: {}",
                super::tools::names()
            ));
        }
    };
    Ok(value.to_string())
}

async fn session_start(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: StartArgs = parse_args("session_start", &arguments)?;
    let cwd = resolve_cwd(&args.cwd)?;
    let agent = clean_opt(args.agent);
    let trust = trust_for_cwd(&cwd, state.explicit_jail, agent.is_some())?;
    let model = parse_model(&state.base_model, args.model.as_deref())?;
    let narrowing = Narrowing {
        read_only: args.read_only.unwrap_or(false),
        ..Default::default()
    };
    let spec = SessionSpec {
        cwd,
        model,
        name: clean_opt(args.name),
        profile: agent,
        persistence: Persistence::Save,
        narrowing,
        wait_for_subagents: false,
    };
    let _control = state.control.lock().await;
    check_session_cap(state).await?;
    check_cost_cap(state, "starting a new session").await?;
    let (target, snapshot) = start_target(state, spec, trust).await?;
    let session_id = snapshot.id.as_str().to_string();
    insert_session(state, &snapshot, target);
    Ok(json!({
        "session_id": session_id,
        "cwd": snapshot.cwd.display().to_string(),
        "model": snapshot.model.to_string(),
        "status": json_out::status_str(&snapshot.status),
        "policy": json_out::policy_json(&snapshot.policy),
        "trusted": snapshot.trusted,
        "max_cost_usd": snapshot.max_cost_usd,
    }))
}

async fn start_target(
    state: &Arc<ServerState>,
    spec: SessionSpec,
    trust: TrustMode,
) -> Result<(SessionTarget, SessionSnapshot), String> {
    let cwd = spec.cwd.clone();
    let request = OwnerRequest::Start {
        spec: spec.clone(),
        trust,
        max_cost: state.max_cost,
    };
    match spawn_owner(&state.global_args, request, &cwd, None, state.linger_secs).await {
        Ok(DetachedOutcome::Attached(client)) => {
            let snapshot = client
                .refresh_snapshot()
                .await
                .map_err(session_error_text)?;
            Ok((SessionTarget::Owner(client), snapshot))
        }
        Ok(DetachedOutcome::FallbackInProcess) => {
            let handle = state
                .service
                .start_with_trust(spec, trust)
                .await
                .map_err(session_error_text)?;
            let snapshot = handle.snapshot();
            Ok((SessionTarget::Local(handle), snapshot))
        }
        Err(error) => Err(session_error_text(error)),
    }
}

async fn session_send(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: SendArgs = parse_args("session_send", &arguments)?;
    if args.text.trim().is_empty() {
        return Err("session_send needs a non-empty `text`".to_string());
    }
    let target = session_for(state, &args.session_id)?;
    {
        let _control = state.control.lock().await;
        check_cost_cap(state, "sending a new turn").await?;
    }
    let ack = target
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain(args.text),
        })
        .await
        .map_err(session_error_text)?;
    match ack {
        CommandAck::Accepted { submit } => {
            let turn = match submit {
                hrdr_agent::SubmitOutcome::Started => "started",
                hrdr_agent::SubmitOutcome::Queued => "queued",
            };
            let queued = match target.snapshot().await {
                Ok(snapshot) => snapshot.queued,
                Err(_) => 0,
            };
            Ok(json!({
                "accepted": true,
                "turn": turn,
                "queued": queued,
            }))
        }
        CommandAck::Refused(error) => Err(session_error_text(error)),
        CommandAck::Cancelled { .. } => {
            Err("session_send was cancelled before it could be accepted".to_string())
        }
        CommandAck::Answered => Err("unexpected answer acknowledgement for a send".to_string()),
    }
}

/// Count live detached owners and this process's in-process sessions, and sum
/// their reported spend. Detached owners are counted once per `(cwd, id)`.
async fn live_session_stats(state: &Arc<ServerState>) -> (usize, f64) {
    let mut seen: HashSet<(PathBuf, String)> = HashSet::new();
    let mut count = 0;
    let mut total_cost = 0.0;
    for descriptor in list_live_owners(None) {
        let key = session_key(descriptor.cwd(), descriptor.session_id().as_str());
        if !seen.insert(key) {
            continue;
        }
        count += 1;
        if let Ok(snapshot) = fetch_snapshot(&descriptor).await
            && snapshot.cost_usd.is_finite()
            && snapshot.cost_usd >= 0.0
        {
            total_cost += snapshot.cost_usd;
        }
    }
    let locals: Vec<((PathBuf, String), SessionTarget)> = state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(_, target)| matches!(target, SessionTarget::Local(_)))
        .map(|(key, target)| (key.clone(), target.clone()))
        .collect();
    for (key, target) in locals {
        if !seen.insert(key) {
            continue;
        }
        if let Ok(snapshot) = target.snapshot().await
            && snapshot.cost_usd.is_finite()
            && snapshot.cost_usd >= 0.0
        {
            count += 1;
            total_cost += snapshot.cost_usd;
        }
    }
    (count, total_cost)
}

async fn check_session_cap(state: &Arc<ServerState>) -> Result<(), String> {
    let Some(cap) = state.mcp_max_sessions else {
        return Ok(());
    };
    let (count, _) = live_session_stats(state).await;
    if count >= cap {
        return Err(format!(
            "mcp_max_sessions is {cap} and {count} live sessions are running; close one with \
             session_close before starting another"
        ));
    }
    Ok(())
}

async fn check_cost_cap(state: &Arc<ServerState>, action: &str) -> Result<(), String> {
    let Some(cap) = state.mcp_max_cost_total else {
        return Ok(());
    };
    let (_, total_cost) = live_session_stats(state).await;
    if total_cost >= cap {
        return Err(format!(
            "mcp_max_cost_total is ${cap} but live sessions have spent ${total_cost} in total; \
             {action} is refused — close a session with session_close or raise mcp_max_cost_total"
        ));
    }
    Ok(())
}

async fn session_status(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: StatusArgs = parse_args("session_status", &arguments)?;
    let target = session_for(state, &args.session_id)?;
    let snapshot = target.snapshot().await.map_err(session_error_text)?;
    Ok(json_out::snapshot_json(&snapshot))
}

async fn session_report(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: ReportArgs = parse_args("session_report", &arguments)?;
    let target = session_for(state, &args.session_id)?;
    let report = target
        .report(args.from_cursor.map(hrdr_agent::EventCursor::new))
        .await
        .map_err(session_error_text)?;
    Ok(json_out::report_json(&report))
}

async fn session_cancel(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: CancelArgs = parse_args("session_cancel", &arguments)?;
    let target = session_for(state, &args.session_id)?;
    let before = target.snapshot().await.map_err(session_error_text)?;
    let was_running = matches!(
        before.status,
        SessionStatus::Running { .. } | SessionStatus::Cancelling
    );
    let ack = target
        .command(SessionCommand::Cancel {
            to: AgentRef::Main,
            restore_queued: true,
        })
        .await
        .map_err(session_error_text)?;
    let restored = match ack {
        CommandAck::Cancelled { restored } => restored,
        CommandAck::Refused(error) => return Err(session_error_text(error)),
        CommandAck::Accepted { .. } | CommandAck::Answered => Vec::new(),
    };
    let cancelled = was_running || !restored.is_empty();
    let restored: Vec<String> = restored.into_iter().map(|steer| steer.display).collect();
    let snapshot = target.snapshot().await.map_err(session_error_text)?;
    Ok(json!({
        "cancelled": cancelled,
        "restored": restored,
        "status": json_out::status_str(&snapshot.status),
    }))
}

async fn session_list(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: ListArgs = parse_args("session_list", &arguments)?;
    let include_saved = args.include_saved.unwrap_or(true);
    let cwd = args.cwd.map(|raw| {
        let path = PathBuf::from(raw);
        std::fs::canonicalize(&path).unwrap_or(path)
    });
    let mut sessions = state
        .service
        .list(cwd.as_deref())
        .map_err(session_error_text)?;
    for descriptor in list_live_owners(cwd.as_deref()) {
        let snapshot = match fetch_snapshot(&descriptor).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                maybe_reap_owner_descriptor(&descriptor, &error);
                continue;
            }
        };
        let key = session_key(&snapshot.cwd, snapshot.id.as_str());
        let name = descriptor.name().map(str::to_string);
        if let Some(existing) = sessions
            .iter_mut()
            .find(|session| session_key(&session.cwd, session.id.as_str()) == key)
        {
            existing.live = true;
            existing.status = Some(snapshot.status);
            existing.updated_at_ms = snapshot.updated_at_ms;
            existing.model = Some(snapshot.model);
            if name.is_some() {
                existing.name = name;
            }
        } else {
            sessions.push(SessionSummary {
                id: snapshot.id,
                cwd: snapshot.cwd,
                name,
                live: true,
                status: Some(snapshot.status),
                updated_at_ms: snapshot.updated_at_ms,
                model: Some(snapshot.model),
            });
        }
    }
    if !include_saved {
        sessions.retain(|session| session.live);
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
    let sessions: Vec<Value> = sessions
        .into_iter()
        .map(|session| {
            json!({
                "session_id": session.id.as_str(),
                "cwd": session.cwd.display().to_string(),
                "name": session.name,
                "live": session.live,
                "status": session.status.as_ref().map(json_out::status_str),
                "updated_at_ms": session.updated_at_ms,
                "model": session.model.as_ref().map(ToString::to_string),
            })
        })
        .collect();
    Ok(json!({ "sessions": sessions }))
}

async fn session_resume(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: ResumeArgs = parse_args("session_resume", &arguments)?;
    let cwd = resolve_cwd(&args.cwd)?;
    let agent = clean_opt(args.agent);
    let trust = trust_for_cwd(&cwd, state.explicit_jail, agent.is_some())?;
    let model = parse_model(&state.base_model, args.model.as_deref())?;
    let read_only_requested = args.read_only.unwrap_or(false);
    let narrowing = Narrowing {
        read_only: read_only_requested,
        ..Default::default()
    };
    let options = ResumeOptions {
        model: model.clone(),
        profile: agent.clone(),
        narrowing,
        trust: Some(trust),
        wait_for_subagents: false,
    };
    let id = SessionId::new(args.session_id.clone());
    let _resume = state
        .resume_locks
        .lock(session_key(&cwd, id.as_str()))
        .await;

    if let Some(descriptor) = find_live_owner(&cwd, &id).map_err(io_error_text)? {
        match OwnerClient::attach(descriptor.clone()).await {
            Ok(client) => {
                return attached_resume(
                    state,
                    client,
                    &descriptor,
                    model.as_ref(),
                    agent.as_deref(),
                    read_only_requested,
                )
                .await;
            }
            Err(error) => {
                if !descriptor.is_live() || is_dead_endpoint_error(&error) {
                    reap_owner_descriptor(&descriptor);
                } else {
                    return Err(session_error_text(error));
                }
            }
        }
    }

    let request = OwnerRequest::Resume {
        session_id: id.clone(),
        cwd: cwd.clone(),
        options: options.clone(),
        max_cost: state.max_cost,
    };
    let _control = state.control.lock().await;
    check_session_cap(state).await?;
    check_cost_cap(state, "resuming into a new live session").await?;
    match spawn_owner(
        &state.global_args,
        request,
        &cwd,
        Some(&id),
        state.linger_secs,
    )
    .await
    {
        Ok(DetachedOutcome::Attached(client)) => {
            let snapshot = client
                .refresh_snapshot()
                .await
                .map_err(session_error_text)?;
            insert_session(state, &snapshot, SessionTarget::Owner(client));
            Ok(resume_json(&snapshot))
        }
        Ok(DetachedOutcome::FallbackInProcess) => {
            let handle = state
                .service
                .resume(&id, &cwd, options)
                .await
                .map_err(session_error_text)?;
            let snapshot = handle.snapshot();
            insert_session(state, &snapshot, SessionTarget::Local(handle));
            Ok(resume_json(&snapshot))
        }
        Err(error @ SessionError::Busy { .. }) => {
            // Another frontend won a spawn race; attach to its owner once.
            if let Some(descriptor) = find_live_owner(&cwd, &id).map_err(io_error_text)? {
                match OwnerClient::attach(descriptor.clone()).await {
                    Ok(client) => {
                        return attached_resume(
                            state,
                            client,
                            &descriptor,
                            model.as_ref(),
                            agent.as_deref(),
                            read_only_requested,
                        )
                        .await;
                    }
                    Err(attach_error) => {
                        maybe_reap_owner_descriptor(&descriptor, &attach_error);
                        return Err(session_error_text(attach_error));
                    }
                }
            }
            Err(session_error_text(error))
        }
        Err(error) => Err(session_error_text(error)),
    }
}

async fn attached_resume(
    state: &Arc<ServerState>,
    client: OwnerClient,
    descriptor: &OwnerDescriptor,
    requested_model: Option<&ModelRef>,
    requested_agent: Option<&str>,
    read_only_requested: bool,
) -> Result<Value, String> {
    let snapshot = match client.refresh_snapshot().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            maybe_reap_owner_descriptor(descriptor, &error);
            return Err(session_error_text(error));
        }
    };
    check_reattach_compatible(
        &snapshot,
        requested_model,
        requested_agent,
        read_only_requested,
    )?;
    insert_session(state, &snapshot, SessionTarget::Owner(client));
    Ok(resume_json(&snapshot))
}

fn is_dead_endpoint_error(error: &SessionError) -> bool {
    matches!(error, SessionError::Unreachable(_))
}

fn maybe_reap_owner_descriptor(descriptor: &OwnerDescriptor, error: &SessionError) {
    if !descriptor.is_live() || is_dead_endpoint_error(error) {
        reap_owner_descriptor(descriptor);
    }
}

fn check_reattach_compatible(
    snapshot: &SessionSnapshot,
    requested_model: Option<&ModelRef>,
    requested_agent: Option<&str>,
    read_only_requested: bool,
) -> Result<(), String> {
    if let Some(model) = requested_model
        && *model != snapshot.model
    {
        return Err(format!(
            "session {} is live in a detached owner on model {}; resume it without a different \
             `model` or close it first with session_close",
            snapshot.id.as_str(),
            snapshot.model
        ));
    }
    if let Some(agent) = requested_agent
        && snapshot.policy.profile.as_deref() != Some(agent)
    {
        return Err(format!(
            "session {} is live in a detached owner with profile {:?}; close it first with \
             session_close before resuming with profile {agent:?}",
            snapshot.id.as_str(),
            snapshot.policy.profile
        ));
    }
    if read_only_requested && !snapshot.policy.read_only {
        return Err(format!(
            "session {} is live in a detached owner with a writable policy; `read_only: true` \
             cannot be added to a live session — close it with session_close, then resume it \
             read-only",
            snapshot.id.as_str()
        ));
    }
    Ok(())
}

fn resume_json(snapshot: &SessionSnapshot) -> Value {
    json!({
        "session_id": snapshot.id.as_str(),
        "cwd": snapshot.cwd.display().to_string(),
        "model": snapshot.model.to_string(),
        "status": json_out::status_str(&snapshot.status),
        "trusted": snapshot.trusted,
        "policy": json_out::policy_json(&snapshot.policy),
    })
}

async fn session_close(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: CloseArgs = parse_args("session_close", &arguments)?;
    let (key, target) = session_entry_for(state, &args.session_id)?;
    state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key);
    let descriptor = match &target {
        SessionTarget::Owner(client) => Some(client.descriptor().clone()),
        SessionTarget::Local(_) => None,
    };
    match target.close().await {
        Ok(_) => Ok(json!({ "closed": true })),
        Err(error @ (SessionError::Closed | SessionError::Unreachable(_))) => {
            if let Some(descriptor) = &descriptor {
                maybe_reap_owner_descriptor(descriptor, &error);
            }
            Ok(json!({ "closed": true }))
        }
        Err(error) => Err(session_error_text(error)),
    }
}

fn session_key(cwd: &Path, session_id: &str) -> (PathBuf, String) {
    (
        std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()),
        session_id.to_string(),
    )
}

fn insert_session(
    state: &Arc<ServerState>,
    snapshot: &hrdr_agent::SessionSnapshot,
    target: SessionTarget,
) {
    let key = session_key(&snapshot.cwd, snapshot.id.as_str());
    state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, target);
}

pub(super) fn session_for(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<SessionTarget, String> {
    session_entry_for(state, session_id).map(|(_, target)| target)
}

fn session_entry_for(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<((PathBuf, String), SessionTarget), String> {
    let mut matching: Vec<((PathBuf, String), SessionTarget)> = state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|((_, id), _)| id == session_id)
        .map(|(key, target)| (key.clone(), target.clone()))
        .collect();
    match matching.len() {
        0 => Err(format!(
            "unknown session_id {session_id:?}; call session_list to find a live session \
             (a closed session can be reopened with session_resume)"
        )),
        1 => Ok(matching.remove(0)),
        _ => {
            let mut cwds: Vec<String> = matching
                .into_iter()
                .map(|((cwd, _), _)| cwd.display().to_string())
                .collect();
            cwds.sort();
            Err(format!(
                "session_id {session_id:?} is ambiguous: live sessions with that id exist in \
                 different working directories ({}) — session ids are only unique per working \
                 directory, so call session_list to pick the one you mean, or resume it in its \
                 directory",
                cwds.join(", ")
            ))
        }
    }
}

fn io_error_text(error: std::io::Error) -> String {
    format!("session owner metadata: {error}")
}

fn clean_opt(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn resolve_cwd(raw: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(format!("cwd must be an absolute path, got {raw:?}"));
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|error| format!("cwd {raw:?} cannot be resolved: {error}"))?;
    if !canonical.is_dir() {
        return Err(format!("cwd {raw:?} is not a directory"));
    }
    Ok(canonical)
}

fn trust_for_cwd(
    cwd: &Path,
    explicit_jail: bool,
    has_agent_profile: bool,
) -> Result<TrustMode, String> {
    if hrdr_agent::trust::is_trusted_for_session(cwd) {
        return Ok(TrustMode::Trusted);
    }
    if has_agent_profile {
        return Err(format!(
            "{} is not a trusted directory — an `agent` profile needs a trusted directory; run \
             `cd {} && hrdr --trust-always` once, or launch `hrdr mcp` there with `--trust-always`",
            cwd.display(),
            cwd.display()
        ));
    }
    if explicit_jail {
        return Ok(TrustMode::Untrusted);
    }
    Err(format!(
        "{} is not a trusted directory — run `cd {} && hrdr --trust-always` to trust it, start \
         `hrdr mcp` there with `--trust-always` (or `--trust` for that process), or launch \
         `hrdr mcp --sandbox jail` to open untrusted directories confined",
        cwd.display(),
        cwd.display()
    ))
}

fn parse_model(base: &ModelRef, raw: Option<&str>) -> Result<Option<ModelRef>, String> {
    let Some(raw) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let spec: ModelSpec = raw
        .parse()
        .map_err(|error| format!("invalid model {raw:?}: {error}"))?;
    let resolved = spec.apply(base).ok_or_else(|| {
        format!("model {raw:?} names a provider without a model; pass `provider://model`")
    })?;
    Ok(Some(resolved))
}

pub(super) fn session_error_text(error: SessionError) -> String {
    match error {
        SessionError::Unknown => "unknown session".to_string(),
        SessionError::Untrusted => "working directory is not trusted".to_string(),
        SessionError::Busy { holder } => match holder {
            Some(holder) => format!(
                "session is held open by another frontend ({holder}); close it there or resume \
                 another session"
            ),
            None => "session is held open by another frontend; close it there or resume another \
                     session"
                .to_string(),
        },
        other => other.to_string(),
    }
}
