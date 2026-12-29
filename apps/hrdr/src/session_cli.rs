//! Hidden `hrdr __session serve` helper: runs one detached session owner
//! process started by `hrdr mcp`.
//!
//! The owner request (session spec or resume options, trust decision, cost cap)
//! arrives as one JSON line on stdin, never through argv. The owner's stdout and
//! stderr are detached from the MCP client's stdio.

use std::path::PathBuf;

use anyhow::{
    Context,
    Result,
    bail,
};
use clap::{
    Args,
    Subcommand,
};
use hrdr_agent::session_host::{
    read_owner_request,
    resolve_linger,
    run_owner,
    write_owner_failure,
};
use hrdr_agent::{
    AgentConfig,
    AskPolicy,
    SessionServiceConfig,
    TrustMode,
};

#[derive(Args, Debug)]
pub(crate) struct SessionArgs {
    #[command(subcommand)]
    pub(crate) command: SessionCommand,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SessionCommand {
    /// Run one detached session owner (internal).
    Serve(ServeArgs),
}

#[derive(Args, Debug)]
pub(crate) struct ServeArgs {
    /// Session id expected by a resume request (internal check).
    #[arg(long)]
    pub(crate) id: Option<String>,
    /// Session working directory expected by the request (internal check).
    #[arg(long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Seconds to linger after a turn ends with no attached client (default 60,
    /// overridden by `HRDR_SESSION_LINGER_SECS`).
    #[arg(long = "linger-secs")]
    pub(crate) linger_secs: Option<u64>,
}

pub(crate) async fn run(config: AgentConfig, args: SessionArgs) -> Result<()> {
    match args.command {
        SessionCommand::Serve(args) => serve(config, args).await,
    }
}

async fn serve(config: AgentConfig, args: ServeArgs) -> Result<()> {
    // SAFETY: this owner process is a fresh `hrdr __session serve` started for
    // one MCP session; the marker is set before any agent, shell or MCP child
    // is spawned so every descendant inherits it.
    unsafe { std::env::set_var(hrdr_agent::MCP_SESSION_ENV, "1") };
    let linger = resolve_linger(args.linger_secs);
    let request = read_owner_request()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if let Some(expected_cwd) = &args.cwd {
        let requested = std::fs::canonicalize(expected_cwd)
            .with_context(|| format!("resolve --cwd {}", expected_cwd.display()))?;
        if requested != request.cwd() {
            bail!(
                "--cwd {} does not match the owner request working directory {}",
                requested.display(),
                request.cwd().display()
            );
        }
    }
    if let Some(expected_id) = &args.id
        && let Some(requested) = request.session_id()
        && requested.as_str() != expected_id
    {
        bail!("--id {expected_id:?} does not match the owner request session id");
    }
    // Per-session trust is carried explicitly in the owner request (`run_owner`
    // applies it and records an explicit Trusted decision for this process);
    // this service-wide setting is only the fallback for a request without one.
    let service_config = SessionServiceConfig {
        config,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::FailClosed,
    };
    let result = run_owner(service_config, request, linger).await;
    if let Err(error) = result {
        write_owner_failure(std::process::id(), &error);
        return Err(anyhow::anyhow!("{error}"));
    }
    Ok(())
}
