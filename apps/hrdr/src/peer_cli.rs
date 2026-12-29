//! Hidden `hrdr __peer` CLI subcommands for cross-harness messaging:
//!
//! - `hrdr __peer list [--json]`
//! - `hrdr __peer send --session-id <id> --cwd <cwd> [--peer <name>] [--harness <hrdr|claude|codex|agy>] [--from-session-id <id>]`
//! - `hrdr __peer mcp --harness <hrdr|claude|codex|agy> [--session-id <id>] [--name <name>] [--cwd <dir>] [--codex-bin <path>]`
//! - `hrdr __peer drain --harness <hrdr|claude|codex|agy> [--session-id <id>]`

use std::io::Read;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{
    Context,
    Result,
    bail,
};
use clap::{
    Args,
    Subcommand,
};
use hrdr_agent::AgentConfig;
use hrdr_agent::messaging::{
    DEFAULT_CODEX_BIN,
    DeliveryShape,
    Harness,
    InstallKey,
    MAX_MESSAGE_BYTES,
    McpAdapterContext,
    Messaging,
    NetworkTransport,
    Outbox,
    OutboxDeliveryOutcome,
    OutgoingAttachment,
    PEER_ATTACHMENT_MAX_BYTES,
    PEER_ATTACHMENTS_MAX_COUNT,
    PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
    PeerConfig,
    PeerDiscovery,
    PromptBoundarySpool,
    SendStatus,
    resolve_foreign_session_id,
    run_mcp_stdio,
    spawn_codex_wake_forwarder,
    spawn_prompt_boundary_spooler,
    validate_attachment_manifests,
};
use hrdr_agent::seam::Mailbox;
use hrdr_tools::local_ipc::{
    SessionDescriptor,
    UserDirectory,
};
use serde_json::{
    Value,
    json,
};

const REMOTE_RESOLVE_DEADLINE: Duration = Duration::from_secs(2);

#[derive(Args, Debug)]
pub(crate) struct PeerArgs {
    #[command(subcommand)]
    pub(crate) command: PeerCommand,
}

#[derive(Subcommand, Debug)]
pub(crate) enum PeerCommand {
    /// Discover live local sessions and configured remote peers.
    List {
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Send a cryptographically signed peer message (body read from stdin).
    Send {
        /// Recipient session_id.
        #[arg(long = "session-id")]
        session_id: String,
        /// Recipient working directory (cwd).
        #[arg(long)]
        cwd: String,
        /// Optional paired remote peer name (omit for local sessions).
        #[arg(long)]
        peer: Option<String>,
        /// Sender harness identity (`hrdr`, `claude`, `codex`, `agy`).
        #[arg(long, default_value = "hrdr")]
        harness: String,
        /// Explicit sender session_id (defaults to native harness env var or minted id).
        #[arg(long = "from-session-id")]
        from_session_id: Option<String>,
        /// Attach a local file to the peer message (repeatable).
        #[arg(long = "attach", value_name = "PATH")]
        attach: Vec<PathBuf>,
    },
    /// Run a stdio MCP adapter node for a foreign harness.
    Mcp {
        /// Harness identity (`hrdr`, `claude`, `codex`, `agy`).
        #[arg(long)]
        harness: String,
        /// Explicit session_id (defaults to native harness env var or minted id).
        #[arg(long = "session-id")]
        session_id: Option<String>,
        /// Human-readable session name published in discovery.
        #[arg(long)]
        name: Option<String>,
        /// Working directory published in discovery (defaults to current dir).
        #[arg(long)]
        cwd: Option<String>,
        /// Path to the `codex` binary for `--harness codex` inbound wake forwarding.
        #[arg(long = "codex-bin")]
        codex_bin: Option<PathBuf>,
    },
    /// Drain queued prompt-boundary peer messages for a harness session.
    Drain {
        /// Harness identity (`hrdr`, `claude`, `codex`, `agy`).
        #[arg(long)]
        harness: String,
        /// Explicit session_id (defaults to native harness env var or minted id).
        #[arg(long = "session-id")]
        session_id: Option<String>,
    },
}

pub(crate) async fn run(args: PeerArgs) -> Result<()> {
    match args.command {
        PeerCommand::List { json } => run_list(json).await,
        PeerCommand::Send {
            session_id,
            cwd,
            peer,
            harness,
            from_session_id,
            attach,
        } => run_send(session_id, cwd, peer, harness, from_session_id, attach).await,
        PeerCommand::Mcp {
            harness,
            session_id,
            name,
            cwd,
            codex_bin,
        } => run_mcp(harness, session_id, name, cwd, codex_bin).await,
        PeerCommand::Drain {
            harness,
            session_id,
        } => run_drain(harness, session_id),
    }
}

fn load_configured_peers() -> Vec<PeerConfig> {
    let (config, _diags) = AgentConfig::load_diagnosed();
    config.peers
}

fn current_cwd_string() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

fn default_session_name(harness: Harness, cwd: &str) -> String {
    let base = std::path::Path::new(cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("session");
    format!("{}:{base}", harness.as_str())
}

struct RemotePeerContext {
    discovery: Arc<PeerDiscovery>,
    transport: Arc<NetworkTransport>,
    peers: Arc<Vec<PeerConfig>>,
    outbox: Arc<Outbox>,
}

fn build_remote_context(
    peers: Vec<PeerConfig>,
    session_id: &str,
    name: &str,
    cwd: &str,
    harness: Harness,
) -> Option<RemotePeerContext> {
    if peers.is_empty() {
        return None;
    }
    let key_path = InstallKey::default_path().ok()?;
    let install_key = Arc::new(InstallKey::load_or_create(&key_path).ok()?);
    let transport = Arc::new(NetworkTransport::new_for_harness(
        install_key,
        session_id.to_string(),
        name.to_string(),
        cwd.to_string(),
        None,
        harness,
    ));
    let outbox = Arc::new(Outbox::open_default().ok()?);
    let discovery = Arc::new(PeerDiscovery::new(transport.clone(), peers.clone()));
    Some(RemotePeerContext {
        discovery,
        transport,
        peers: Arc::new(peers),
        outbox,
    })
}

async fn run_list(as_json: bool) -> Result<()> {
    let cwd = current_cwd_string();
    let probe_id = resolve_foreign_session_id(Harness::Hrdr, None, |_| None);
    let directory = UserDirectory::open().context("opening local IPC directory")?;
    let runtime = Messaging::start_for_harness(
        directory,
        probe_id.clone(),
        "peer-list".into(),
        cwd.clone(),
        Harness::Hrdr,
        Mailbox::new(),
    )
    .await
    .context("starting local IPC discovery probe")?;
    let own = runtime.descriptor().endpoint;
    let found = runtime.discover_detailed().await;
    runtime.close().await;
    let found = found.context("discovering local sessions")?;

    let mut rows: Vec<Value> = Vec::new();
    for session in found.live.into_iter().filter(|s| s.endpoint != own) {
        rows.push(json!({
            "session_id": session.session_id,
            "name": session.session_name,
            "cwd": session.working_directory,
            "harness": session.harness.as_str(),
            "delivery": session.harness.delivery_shape().as_str(),
            "online": true,
        }));
    }
    for (session, reason) in found
        .unreachable
        .into_iter()
        .filter(|(s, _)| s.endpoint != own)
    {
        rows.push(json!({
            "session_id": session.session_id,
            "name": session.session_name,
            "cwd": session.working_directory,
            "harness": session.harness.as_str(),
            "delivery": session.harness.delivery_shape().as_str(),
            "online": false,
            "reason": reason,
        }));
    }

    let configured_peers = load_configured_peers();
    if let Some(remote) = build_remote_context(
        configured_peers,
        &probe_id,
        "peer-list",
        &cwd,
        Harness::Hrdr,
    ) {
        for peer in remote.discovery.discover().await {
            if peer.online && peer.paired {
                for session in peer.sessions {
                    rows.push(json!({
                        "peer": peer.name,
                        "session_id": session.session_id,
                        "name": session.session_name,
                        "cwd": session.working_directory,
                        "harness": session.harness.as_str(),
                        "delivery": session.harness.delivery_shape().as_str(),
                        "online": true,
                    }));
                }
            } else {
                rows.push(json!({
                    "peer": peer.name,
                    "session_id": Value::Null,
                    "name": peer.name,
                    "cwd": Value::Null,
                    "harness": Value::Null,
                    "delivery": Value::Null,
                    "online": peer.online,
                    "paired": peer.paired,
                    "error": peer.error,
                }));
            }
        }
    }

    if as_json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else if rows.is_empty() {
        println!("no peer sessions found");
    } else {
        for row in &rows {
            let sid = row["session_id"].as_str().unwrap_or("-");
            let name = row["name"].as_str().unwrap_or("-");
            let cwd = row["cwd"].as_str().unwrap_or("-");
            let harness = row["harness"].as_str().unwrap_or("-");
            let delivery = row["delivery"].as_str().unwrap_or("-");
            let online = if row["online"].as_bool().unwrap_or(false) {
                "online"
            } else {
                "offline"
            };
            if let Some(peer) = row["peer"].as_str() {
                println!("{peer}\t{sid}\t{harness}\t{delivery}\t{online}\t{name}\t{cwd}");
            } else {
                println!("{sid}\t{harness}\t{delivery}\t{online}\t{name}\t{cwd}");
            }
        }
    }
    Ok(())
}

fn read_bounded_body(reader: impl Read) -> Result<String> {
    let mut buf = Vec::new();
    reader
        .take((MAX_MESSAGE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .context("reading message body from stdin")?;
    if buf.len() > MAX_MESSAGE_BYTES {
        bail!("message exceeds the {MAX_MESSAGE_BYTES}-byte limit");
    }
    let text = String::from_utf8(buf).context("message body on stdin must be valid UTF-8")?;
    if text.trim().is_empty() {
        bail!("message body on stdin must not be empty");
    }
    Ok(text)
}

fn read_stdin_bounded() -> Result<String> {
    read_bounded_body(std::io::stdin())
}

/// Read `--attach` paths through the guarded open, in order, with the peer
/// attachment count/size limits applied as each file loads.
fn load_peer_attachments(
    attach: &[PathBuf],
    cwd: &Path,
    policy: &hrdr_tools::SandboxPolicy,
    unix_style_paths: bool,
) -> Result<Vec<OutgoingAttachment>> {
    if attach.len() > PEER_ATTACHMENTS_MAX_COUNT {
        bail!(
            "too many attachments ({}); limit is {PEER_ATTACHMENTS_MAX_COUNT}",
            attach.len()
        );
    }
    let mut attachments = Vec::with_capacity(attach.len());
    let mut remaining_bytes = PEER_ATTACHMENTS_TOTAL_MAX_BYTES;
    for path in attach {
        let per_file_limit = PEER_ATTACHMENT_MAX_BYTES.min(remaining_bytes);
        if per_file_limit == 0 {
            bail!(
                "combined attachment size exceeds limit of {PEER_ATTACHMENTS_TOTAL_MAX_BYTES} bytes"
            );
        }
        let (file, _canon) =
            hrdr_tools::open_read_file(policy, cwd, path.as_path(), unix_style_paths)
                .with_context(|| format!("loading attachment {}", path.display()))?;
        let typed = hrdr_tools::resolve_under(cwd, path.as_path());
        let loaded = OutgoingAttachment::from_open_file(file, &typed, None, per_file_limit)
            .with_context(|| format!("loading attachment {}", path.display()))?;
        remaining_bytes = remaining_bytes.saturating_sub(loaded.manifest().byte_len);
        attachments.push(loaded);
    }
    if !attachments.is_empty() {
        let manifests: Vec<_> = attachments.iter().map(|a| a.manifest().clone()).collect();
        validate_attachment_manifests(
            &manifests,
            PEER_ATTACHMENT_MAX_BYTES,
            PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
            PEER_ATTACHMENTS_MAX_COUNT,
        )
        .context("validating attachments")?;
    }
    Ok(attachments)
}

async fn run_send(
    session_id: String,
    cwd: String,
    peer: Option<String>,
    harness_str: String,
    from_session_id: Option<String>,
    attach: Vec<PathBuf>,
) -> Result<()> {
    let harness: Harness = harness_str.parse().context("invalid --harness value")?;
    let body = read_stdin_bounded()?;
    let attachments = if attach.is_empty() {
        Vec::new()
    } else {
        let attachment_cwd = std::env::current_dir().unwrap_or_default();
        let policy = hrdr_tools::SandboxPolicy::unconfined();
        let (config, _diags) = AgentConfig::load_diagnosed();
        load_peer_attachments(&attach, &attachment_cwd, &policy, config.unix_style_paths)?
    };
    let sender_id = resolve_foreign_session_id(harness, from_session_id.as_deref(), |k| {
        std::env::var(k).ok()
    });
    let sender_cwd = current_cwd_string();
    let sender_name = default_session_name(harness, &sender_cwd);

    if let Some(peer_name) = peer {
        let peers = load_configured_peers();
        let Some(peer_cfg) = peers.iter().find(|p| p.name == peer_name) else {
            bail!("unknown remote peer {peer_name:?}");
        };
        if !peer_cfg.is_paired() {
            bail!("remote peer {peer_name:?} is not paired");
        }
        let key_path = InstallKey::default_path().context("resolving install key path")?;
        let install_key =
            Arc::new(InstallKey::load_or_create(&key_path).context("loading install key")?);
        let transport = NetworkTransport::new_for_harness(
            install_key,
            sender_id,
            sender_name,
            sender_cwd,
            None,
            harness,
        );
        if !attachments.is_empty() {
            let remote_peer = peer_cfg
                .resolve_remote_peer(REMOTE_RESOLVE_DEADLINE)
                .await
                .with_context(|| {
                    format!(
                        "remote peer {peer_name:?} is offline or unreachable; messages with attachments require the peer to be online"
                    )
                })?;
            let status = transport
                .send_with_attachments(&remote_peer, &session_id, body, &attachments)
                .await
                .context("sending remote peer message with attachments")?;
            println!(
                "{}",
                json!({ "status": send_status_str(status), "peer": peer_name })
            );
            return Ok(());
        }
        let outbox = Outbox::open_default().context("opening remote outbox")?;
        let outcome = match peer_cfg.resolve_remote_peer(REMOTE_RESOLVE_DEADLINE).await {
            Ok(remote_peer) => outbox
                .send_and_wait(
                    &transport,
                    &remote_peer,
                    &peer_cfg.name,
                    &session_id,
                    body,
                    None,
                )
                .await
                .context("remote outbox delivery failed")?,
            Err(_) => {
                let entry = outbox
                    .enqueue_offline(&peer_cfg.name, &session_id, body, None)
                    .context("queuing message in remote outbox")?;
                OutboxDeliveryOutcome::QueuedOffline {
                    request_id: entry.request_id,
                    peer_name: entry.peer_name,
                }
            }
        };
        let output = match outcome {
            OutboxDeliveryOutcome::Delivered => {
                json!({ "status": "accepted", "peer": peer_name })
            }
            OutboxDeliveryOutcome::QueuedOffline {
                request_id,
                peer_name,
            } => json!({
                "status": "queued_offline",
                "peer": peer_name,
                "request_id": request_id,
            }),
            OutboxDeliveryOutcome::Rejected { status } => json!({
                "status": send_status_str(status),
                "peer": peer_name,
            }),
        };
        println!("{output}");
        return Ok(());
    }

    let directory = UserDirectory::open().context("opening local IPC directory")?;
    let runtime = Messaging::start_for_harness(
        directory,
        sender_id,
        sender_name,
        sender_cwd,
        harness,
        Mailbox::new(),
    )
    .await
    .context("starting local messaging sender")?;

    let own = runtime.descriptor().endpoint;
    let found = runtime.discover_detailed().await;
    let target: Result<SessionDescriptor> = match found {
        Ok(discovery) => {
            let named = |s: &SessionDescriptor| {
                s.endpoint != own && s.session_id == session_id && s.working_directory == cwd
            };
            let mut matches = discovery.live.into_iter().filter(named);
            match (matches.next(), matches.next()) {
                (Some(t), None) => Ok(t),
                (Some(_), Some(_)) => {
                    bail!("more than one running session has session_id {session_id:?} in {cwd:?}")
                }
                (None, _) => match discovery.unreachable.into_iter().find(|(s, _)| named(s)) {
                    Some((_, reason)) => bail!(
                        "session {session_id:?} in {cwd:?} is registered but did not answer ({reason})"
                    ),
                    None => bail!("no running session has session_id {session_id:?} in {cwd:?}"),
                },
            }
        }
        Err(err) => Err(err).context("discovering local sessions"),
    };

    let target = match target {
        Ok(t) => t,
        Err(err) => {
            runtime.close().await;
            return Err(err);
        }
    };

    let status = runtime
        .send_with_attachments(&target, body, &attachments)
        .await;
    runtime.close().await;
    let status = status.context("sending peer message")?;
    println!("{}", json!({ "status": send_status_str(status) }));
    Ok(())
}

fn send_status_str(status: SendStatus) -> &'static str {
    match status {
        SendStatus::Accepted => "accepted",
        SendStatus::AwaitingAttachments => "awaiting_attachments",
        SendStatus::QueueFull => "queue_full",
        SendStatus::SessionChanged => "session_changed",
        SendStatus::Unavailable => "unavailable",
        SendStatus::Unauthorized => "unauthorized",
    }
}

async fn run_mcp(
    harness_str: String,
    session_id: Option<String>,
    name: Option<String>,
    cwd: Option<String>,
    codex_bin: Option<PathBuf>,
) -> Result<()> {
    let harness: Harness = harness_str.parse().context("invalid --harness value")?;
    let session_id =
        resolve_foreign_session_id(harness, session_id.as_deref(), |k| std::env::var(k).ok());
    let cwd = cwd.unwrap_or_else(current_cwd_string);
    let name = name.unwrap_or_else(|| default_session_name(harness, &cwd));

    let directory = UserDirectory::open().context("opening local IPC directory")?;
    let mailbox = Mailbox::new();
    let messaging = Arc::new(
        Messaging::start_for_harness(
            directory,
            session_id.clone(),
            name.clone(),
            cwd.clone(),
            harness,
            mailbox.clone(),
        )
        .await
        .context("starting MCP adapter messaging node")?,
    );

    let codex_forwarder = if harness == Harness::Codex {
        let bin = codex_bin.unwrap_or_else(|| PathBuf::from(DEFAULT_CODEX_BIN));
        Some(spawn_codex_wake_forwarder(
            mailbox.clone(),
            bin,
            session_id.clone(),
        ))
    } else {
        None
    };

    let (spool, spooler) = if harness.delivery_shape() == DeliveryShape::PromptBoundary {
        let spool = PromptBoundarySpool::open_default(harness, &session_id)
            .context("opening prompt-boundary inbox spool")?;
        let handle = spawn_prompt_boundary_spooler(mailbox.clone(), spool.clone());
        (Some(spool), Some(handle))
    } else {
        (None, None)
    };

    let configured_peers = load_configured_peers();
    let remote = build_remote_context(configured_peers, &session_id, &name, &cwd, harness);
    let mut ctx = McpAdapterContext::local(messaging.clone(), mailbox, spool);
    if let Some(remote) = remote {
        ctx.peer_discovery = Some(remote.discovery);
        ctx.remote = Some(hrdr_agent::RemotePeerContext {
            transport: remote.transport,
            peers: remote.peers,
            outbox: remote.outbox,
        });
    }

    let result = run_mcp_stdio(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        ctx,
    )
    .await;

    if let Some(handle) = codex_forwarder {
        handle.stop().await;
    }
    if let Some(handle) = spooler {
        handle.stop().await;
    }
    messaging.close().await;
    result.context("MCP stdio adapter exited with error")
}

fn run_drain(harness_str: String, session_id: Option<String>) -> Result<()> {
    let harness: Harness = harness_str.parse().context("invalid --harness value")?;
    let session_id =
        resolve_foreign_session_id(harness, session_id.as_deref(), |k| std::env::var(k).ok());
    let spool = PromptBoundarySpool::open_default(harness, &session_id)
        .context("opening prompt-boundary inbox spool")?;
    let messages = spool
        .drain_framed()
        .context("draining prompt-boundary peer inbox")?;
    if !messages.is_empty() {
        println!("{}", messages.join("\n\n"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{
        CommandFactory,
        Parser,
    };

    #[test]
    fn bounded_body_reader_enforces_size_empty_and_utf8_limits() {
        // Exact limit succeeds.
        let exact = "x".repeat(MAX_MESSAGE_BYTES);
        assert_eq!(read_bounded_body(exact.as_bytes()).unwrap(), exact);

        // One byte over limit fails.
        let oversize = "x".repeat(MAX_MESSAGE_BYTES + 1);
        let err = read_bounded_body(oversize.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("byte limit"), "{err}");

        // Empty and whitespace-only bodies fail.
        assert!(read_bounded_body(&[][..]).is_err());
        assert!(read_bounded_body("   \n\t  ".as_bytes()).is_err());

        // Invalid UTF-8 fails.
        let err = read_bounded_body(&[0xff, 0xfe][..]).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }

    #[test]
    fn peer_subcommand_is_hidden_from_top_level_help() {
        let help = crate::Cli::command().render_help().to_string();
        assert!(
            !help.contains("__peer"),
            "__peer must be hidden from top-level --help:\n{help}"
        );
        let parsed = crate::Cli::try_parse_from(["hrdr", "__peer", "list", "--json"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(crate::Command::Peer(PeerArgs {
                command: PeerCommand::List { json: true }
            }))
        ));

        let parsed_send = crate::Cli::try_parse_from([
            "hrdr",
            "__peer",
            "send",
            "--session-id",
            "s1",
            "--cwd",
            "/tmp",
            "--attach",
            "/tmp/a.png",
            "--attach",
            "/tmp/b.pdf",
        ])
        .unwrap();
        match parsed_send.command {
            Some(crate::Command::Peer(PeerArgs {
                command: PeerCommand::Send { attach, .. },
            })) => {
                assert_eq!(
                    attach,
                    vec![PathBuf::from("/tmp/a.png"), PathBuf::from("/tmp/b.pdf")]
                );
            }
            _ => panic!("expected PeerCommand::Send"),
        }
    }

    /// `--attach` follows the guarded open's path table: inside, outside,
    /// secret, missing, link out and FIFO, jailed and not.
    #[test]
    fn peer_cli_attachments_follow_the_path_table_jailed_and_not() {
        let png = |pad: usize| {
            let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
            v.resize(v.len() + pad, 0);
            v
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("inside.png"), png(32)).unwrap();
        let outside_file = outside.join("out.png");
        std::fs::write(&outside_file, png(32)).unwrap();
        std::fs::write(root.join(".env"), png(32)).unwrap();
        let link = root.join("link.png");
        let have_link = hrdr_test_support::symlink_or_skip(&outside_file, &link);
        let fifo = root.join("fifo");
        #[cfg(unix)]
        let have_fifo = {
            hrdr_test_support::mkfifo(&fifo);
            true
        };
        #[cfg(not(unix))]
        let have_fifo = false;

        let jail = hrdr_tools::SandboxPolicy::for_agent(hrdr_tools::SandboxMode::Jail, &root, &[]);
        let free = hrdr_tools::SandboxPolicy::unconfined();
        let mut cases: Vec<(PathBuf, bool, bool)> = vec![
            (root.join("inside.png"), true, true),
            (outside_file.clone(), false, true),
            (root.join(".env"), false, false),
            (root.join("missing.png"), false, false),
        ];
        if have_link {
            cases.push((link, false, true));
        }
        if have_fifo {
            cases.push((fifo, false, false));
        }
        for (path, jailed, unconfined) in cases {
            for (mode, policy, expected) in [("jail", &jail, jailed), ("none", &free, unconfined)] {
                let got = if path.file_name().is_some_and(|n| n == "fifo") {
                    let path = path.clone();
                    let root = root.clone();
                    let policy = policy.clone();
                    hrdr_test_support::bounded_call(move || {
                        load_peer_attachments(std::slice::from_ref(&path), &root, &policy, true)
                            .is_ok()
                    })
                } else {
                    load_peer_attachments(std::slice::from_ref(&path), &root, policy, true).is_ok()
                };
                assert_eq!(
                    got,
                    expected,
                    "peer --attach {} in {mode} mode",
                    path.display()
                );
            }
        }

        // APFS rejects non-UTF-8 file names with EILSEQ, so only the Unixes
        // that allow them run this check.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::os::unix::ffi::OsStringExt;
            let dir_name = std::ffi::OsString::from_vec(b"dir-\xff".to_vec());
            let subdir = root.join(dir_name);
            std::fs::create_dir_all(&subdir).unwrap();
            let path = subdir.join("shot.png");
            std::fs::write(&path, png(16)).unwrap();
            let loaded = load_peer_attachments(std::slice::from_ref(&path), &root, &free, true)
                .expect("a non-UTF-8 directory name survives --attach");
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].manifest().filename, "shot.png");
        }
    }
}
