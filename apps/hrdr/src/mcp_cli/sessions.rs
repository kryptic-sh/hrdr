//! Dispatch and handlers for the nine MCP session tools.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hrdr_agent::{
    AgentRef, CommandAck, ModelRef, ModelSpec, Narrowing, Persistence, ResumeOptions,
    SessionCommand, SessionError, SessionHandle, SessionId, SessionSpec, SessionStatus, Steer,
    TrustMode,
};
use serde_json::{Value, json};

use super::tools::{
    CancelArgs, CloseArgs, ListArgs, ReportArgs, ResumeArgs, SendArgs, StartArgs, StatusArgs,
    parse_args,
};
use super::{ServerState, json as json_out};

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
        "session_status" => session_status(state, arguments)?,
        "session_report" => session_report(state, arguments)?,
        "session_cancel" => session_cancel(state, arguments).await?,
        "session_list" => session_list(state, arguments)?,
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
    };
    let handle = state
        .service
        .start_with_trust(spec, trust)
        .await
        .map_err(session_error_text)?;
    let snapshot = handle.snapshot();
    let session_id = snapshot.id.as_str().to_string();
    insert_session(state, &snapshot, handle);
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

async fn session_send(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: SendArgs = parse_args("session_send", &arguments)?;
    if args.text.trim().is_empty() {
        return Err("session_send needs a non-empty `text`".to_string());
    }
    let handle = session_for(state, &args.session_id)?;
    let ack = handle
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
            let queued = handle.snapshot().queued;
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
    }
}

fn session_status(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: StatusArgs = parse_args("session_status", &arguments)?;
    let handle = session_for(state, &args.session_id)?;
    Ok(json_out::snapshot_json(&handle.snapshot()))
}

fn session_report(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: ReportArgs = parse_args("session_report", &arguments)?;
    let handle = session_for(state, &args.session_id)?;
    let report = handle.report(args.from_cursor.map(hrdr_agent::EventCursor::new));
    Ok(json_out::report_json(&report))
}

async fn session_cancel(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: CancelArgs = parse_args("session_cancel", &arguments)?;
    let handle = session_for(state, &args.session_id)?;
    let was_running = matches!(
        handle.snapshot().status,
        SessionStatus::Running { .. } | SessionStatus::Cancelling
    );
    let ack = handle
        .command(SessionCommand::Cancel {
            to: AgentRef::Main,
            restore_queued: true,
        })
        .await
        .map_err(session_error_text)?;
    let restored = match ack {
        CommandAck::Cancelled { restored } => restored,
        CommandAck::Refused(error) => return Err(session_error_text(error)),
        CommandAck::Accepted { .. } => Vec::new(),
    };
    let cancelled = was_running || !restored.is_empty();
    let restored: Vec<String> = restored.into_iter().map(|steer| steer.display).collect();
    let snapshot = handle.snapshot();
    Ok(json!({
        "cancelled": cancelled,
        "restored": restored,
        "status": json_out::status_str(&snapshot.status),
    }))
}

fn session_list(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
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
    if !include_saved {
        sessions.retain(|session| session.live);
    }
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
    let narrowing = Narrowing {
        read_only: args.read_only.unwrap_or(false),
        ..Default::default()
    };
    let options = ResumeOptions {
        model,
        profile: agent,
        narrowing,
        trust: Some(trust),
    };
    let id = SessionId::new(args.session_id.clone());
    let handle = state
        .service
        .resume(&id, &cwd, options)
        .await
        .map_err(session_error_text)?;
    let snapshot = handle.snapshot();
    let session_id = snapshot.id.as_str().to_string();
    insert_session(state, &snapshot, handle);
    Ok(json!({
        "session_id": session_id,
        "cwd": snapshot.cwd.display().to_string(),
        "model": snapshot.model.to_string(),
        "status": json_out::status_str(&snapshot.status),
        "trusted": snapshot.trusted,
        "policy": json_out::policy_json(&snapshot.policy),
    }))
}

async fn session_close(state: &Arc<ServerState>, arguments: Value) -> Result<Value, String> {
    let args: CloseArgs = parse_args("session_close", &arguments)?;
    let handle = session_for(state, &args.session_id)?;
    let snapshot = handle.snapshot();
    let key = session_key(&snapshot.cwd, &args.session_id);
    let result = handle.close().await;
    state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key);
    result.map_err(session_error_text)?;
    Ok(json!({ "closed": true }))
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
    handle: SessionHandle,
) {
    let key = session_key(&snapshot.cwd, snapshot.id.as_str());
    state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, handle);
}

pub(super) fn session_for(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<SessionHandle, String> {
    let matching: Vec<(PathBuf, SessionHandle)> = state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|((_, id), _)| id == session_id)
        .map(|((cwd, _), handle)| (cwd.clone(), handle.clone()))
        .collect();
    let mut matching = matching;
    match matching.len() {
        0 => Err(format!(
            "unknown session_id {session_id:?}; call session_list to find a live session \
             (a closed session can be reopened with session_resume)"
        )),
        1 => Ok(matching.remove(0).1),
        _ => {
            let mut cwds: Vec<String> = matching
                .into_iter()
                .map(|(cwd, _)| cwd.display().to_string())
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
