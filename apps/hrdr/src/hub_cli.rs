//! `hrdr hub` CLI subcommand: runs the central remote-control hub server.

use std::collections::HashSet;
use std::net::SocketAddr;

use anyhow::{Context, Result, bail};
use clap::Args;
use hrdr_agent::hub::{
    DEFAULT_HUB_HTTP_LISTEN_ADDR, DEFAULT_HUB_LISTEN_ADDR, HubHttpAuth, HubServer, HubServerConfig,
    generate_hub_bearer_token, parse_node_allow_entry,
};
use hrdr_agent::messaging::{InstallKey, PeerConfig};
use hrdr_agent::{AgentConfig, ConfigDiagnostics};

#[derive(Args, Debug)]
pub(crate) struct HubArgs {
    /// TCP address for inbound Noise IK node connections (default 127.0.0.1:45850,
    /// or $HRDR_HUB_LISTEN_ADDR).
    #[arg(long = "listen", value_name = "ADDR")]
    pub(crate) listen: Option<String>,

    /// TCP address for the HTTP/1.1 + SSE client API (default 127.0.0.1:45851,
    /// or $HRDR_HUB_HTTP_LISTEN_ADDR).
    #[arg(long = "http-listen", value_name = "ADDR")]
    pub(crate) http_listen: Option<String>,

    /// Print this node's install public key, Noise public key, and Noise
    /// fingerprint plus an example `hrdr hub --allow-node` command, then exit
    /// before binding sockets or resolving HTTP auth.
    #[arg(long = "print-node")]
    pub(crate) print_node: bool,

    /// Bearer token required by HTTP/SSE clients (or $HRDR_HUB_TOKEN). When
    /// omitted without `--tailscale-auth`, a random 32-byte hex token is
    /// generated and printed once on startup.
    #[arg(
        long = "token",
        value_name = "TOKEN",
        conflicts_with = "tailscale_auth"
    )]
    pub(crate) token: Option<String>,

    /// Serve bearer-authenticated HTTP in cleartext on a non-loopback
    /// `--http-listen` address. The bearer token is shell-equivalent local
    /// control and anyone on the network path can capture it; prefer loopback
    /// behind a TLS reverse proxy.
    #[arg(long = "allow-insecure-http", conflicts_with = "tailscale_auth")]
    pub(crate) allow_insecure_http: bool,

    /// Authenticate HTTP/SSE clients using Tailscale's `Tailscale-User-Login`
    /// identity header (loopback only, behind trusted `tailscale serve` or a
    /// local proxy). Requires `--tailscale-user` or
    /// `--allow-any-tailscale-user`.
    #[arg(long = "tailscale-auth")]
    pub(crate) tailscale_auth: bool,

    /// Restrict `--tailscale-auth` to this exact Tailscale user login.
    #[arg(
        long = "tailscale-user",
        value_name = "LOGIN",
        requires = "tailscale_auth",
        conflicts_with = "allow_any_tailscale_user"
    )]
    pub(crate) tailscale_user: Option<String>,

    /// Explicitly accept any non-empty `Tailscale-User-Login` with
    /// `--tailscale-auth` (every tailnet login can then control sessions).
    #[arg(
        long = "allow-any-tailscale-user",
        requires = "tailscale_auth",
        conflicts_with = "tailscale_user"
    )]
    pub(crate) allow_any_tailscale_user: bool,

    /// Restrict inbound Noise IK nodes to specific Noise static public keys
    /// (base64 32-byte key or `sha256:<hex>` fingerprint); repeat for more than
    /// one. When supplied it is the complete allowlist; when omitted, paired
    /// `[[peers]]` entries with both public keys are allowed.
    #[arg(
        long = "allow-node",
        value_name = "KEY|FINGERPRINT",
        action = clap::ArgAction::Append
    )]
    pub(crate) allow_node: Vec<String>,
}

struct ResolvedHubOptions {
    config: HubServerConfig,
    generated_token: Option<String>,
}

fn format_node_identity(install_key: &InstallKey) -> String {
    let noise_keypair = install_key.noise_keypair();
    let noise_fingerprint = noise_keypair.fingerprint();
    format!(
        "node install public key: {}\nnode Noise public key: {}\nnode Noise fingerprint: {noise_fingerprint}\n\nexample: hrdr hub --allow-node {noise_fingerprint}",
        install_key.public_key_b64(),
        noise_keypair.public_key_b64(),
    )
}

fn auth_summary(auth: &HubHttpAuth, generated_token: Option<&str>) -> String {
    match auth {
        HubHttpAuth::Bearer(_) => match generated_token {
            Some(tok) => format!("bearer (generated once): {tok}"),
            None => "bearer (from --token / $HRDR_HUB_TOKEN)".to_string(),
        },
        HubHttpAuth::Tailscale { allowed_user } => {
            format!("tailscale (Tailscale-User-Login == {allowed_user})")
        }
        HubHttpAuth::TailscaleAnyUser => "tailscale (ANY Tailscale user)".to_string(),
    }
}

fn insecure_http_warning(config: &HubServerConfig) -> Option<String> {
    if !config.allow_insecure_http
        || !matches!(config.http_auth, HubHttpAuth::Bearer(_))
        || config.http_listen_addr.ip().is_loopback()
    {
        return None;
    }
    Some(format!(
        "WARNING: --allow-insecure-http serves bearer-authenticated HTTP and the bearer token in cleartext over non-loopback {}. The token is shell-equivalent local control of every connected session; anyone on the network path can capture it. Prefer a loopback listener behind a TLS reverse proxy.",
        config.http_listen_addr
    ))
}

fn tailscale_auth_warning(auth: &HubHttpAuth) -> Option<String> {
    match auth {
        HubHttpAuth::Bearer(_) => None,
        HubHttpAuth::Tailscale { allowed_user } => Some(format!(
            "WARNING: Tailscale auth trusts Tailscale-User-Login on loopback only: run behind trusted `tailscale serve` or a local reverse proxy; local processes may forge `Tailscale-User-Login` and impersonate {allowed_user}."
        )),
        HubHttpAuth::TailscaleAnyUser => Some(
            "WARNING: Tailscale any-user auth trusts Tailscale-User-Login on loopback only: run behind trusted `tailscale serve` or a local reverse proxy; local processes may forge `Tailscale-User-Login`, and every tailnet login can control sessions."
                .to_string(),
        ),
    }
}

fn resolve_hub_options(
    args: &HubArgs,
    env_get: impl Fn(&str) -> Option<String>,
    paired_peers: &[PeerConfig],
) -> Result<ResolvedHubOptions> {
    let listen_raw = args
        .listen
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env_get("HRDR_HUB_LISTEN_ADDR")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_HUB_LISTEN_ADDR.to_string());
    let node_listen_addr: SocketAddr = listen_raw
        .parse()
        .with_context(|| format!("invalid --listen address {listen_raw:?}"))?;

    let http_listen_raw = args
        .http_listen
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env_get("HRDR_HUB_HTTP_LISTEN_ADDR")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_HUB_HTTP_LISTEN_ADDR.to_string());
    let http_listen_addr: SocketAddr = http_listen_raw
        .parse()
        .with_context(|| format!("invalid --http-listen address {http_listen_raw:?}"))?;

    if args.allow_insecure_http && args.tailscale_auth {
        bail!("--allow-insecure-http conflicts with --tailscale-auth");
    }
    if args.allow_any_tailscale_user && !args.tailscale_auth {
        bail!("--allow-any-tailscale-user requires --tailscale-auth");
    }

    let mut generated_token = None;
    let http_auth = if args.tailscale_auth {
        if !http_listen_addr.ip().is_loopback() {
            bail!(
                "--tailscale-auth requires a loopback --http-listen address (got {http_listen_addr})"
            );
        }
        if args.allow_any_tailscale_user {
            if args.tailscale_user.is_some() {
                bail!("--allow-any-tailscale-user conflicts with --tailscale-user");
            }
            HubHttpAuth::TailscaleAnyUser
        } else {
            let Some(raw) = args.tailscale_user.as_deref() else {
                bail!(
                    "--tailscale-auth requires --tailscale-user <LOGIN> or --allow-any-tailscale-user"
                );
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("--tailscale-user must not be empty");
            }
            HubHttpAuth::Tailscale {
                allowed_user: trimmed.to_string(),
            }
        }
    } else {
        if !http_listen_addr.ip().is_loopback() && !args.allow_insecure_http {
            bail!(
                "bearer auth on a non-loopback --http-listen address ({http_listen_addr}) requires a loopback listener behind a TLS reverse proxy, or explicit --allow-insecure-http"
            );
        }
        let explicit_token = args
            .token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                env_get("HRDR_HUB_TOKEN")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        match explicit_token {
            Some(tok) => HubHttpAuth::Bearer(tok),
            None => {
                let tok = generate_hub_bearer_token();
                generated_token = Some(tok.clone());
                HubHttpAuth::Bearer(tok)
            }
        }
    };

    let mut config = HubServerConfig::new(node_listen_addr, http_listen_addr, http_auth);
    config.allow_insecure_http = args.allow_insecure_http;
    if args.allow_node.is_empty() {
        config.allow_peers(paired_peers);
    } else {
        let mut allowed = HashSet::with_capacity(args.allow_node.len());
        for entry in &args.allow_node {
            let fingerprint = parse_node_allow_entry(entry).map_err(|err| anyhow::anyhow!(err))?;
            allowed.insert(fingerprint);
        }
        config.allowed_node_fingerprints = allowed;
    }
    if config.allowed_node_fingerprints.is_empty() {
        bail!(
            "refusing to start hub with no allowed nodes: pass --allow-node <KEY|FINGERPRINT>, pair nodes in [[peers]] with both public keys, or run `hrdr hub --print-node` on each node"
        );
    }

    Ok(ResolvedHubOptions {
        config,
        generated_token,
    })
}

fn hub_paired_peers_from_loaded_config(
    config: AgentConfig,
    diags: ConfigDiagnostics,
    mut warn: impl FnMut(&str),
) -> Result<Vec<PeerConfig>> {
    if let Some(msg) = diags.error_message() {
        bail!("{msg}");
    }
    if let Some(msg) = diags.warning_message() {
        warn(&msg);
    }
    Ok(config.peers)
}

fn load_hub_paired_peers() -> Result<Vec<PeerConfig>> {
    let (config, diags) = AgentConfig::load_diagnosed();
    hub_paired_peers_from_loaded_config(config, diags, |msg| eprintln!("{msg}"))
}

pub(crate) async fn run(args: HubArgs) -> Result<()> {
    if args.print_node {
        let key_path = InstallKey::default_path().context("resolving install key path")?;
        let install_key = InstallKey::load_or_create(&key_path)
            .with_context(|| format!("loading install key at {}", key_path.display()))?;
        println!("{}", format_node_identity(&install_key));
        return Ok(());
    }

    let paired_peers = load_hub_paired_peers()?;
    let resolved = resolve_hub_options(&args, |k| std::env::var(k).ok(), &paired_peers)?;
    if let Some(warning) = insecure_http_warning(&resolved.config) {
        eprintln!("{warning}");
    }
    if let Some(warning) = tailscale_auth_warning(&resolved.config.http_auth) {
        eprintln!("{warning}");
    }

    let key_path = InstallKey::default_path().context("resolving install key path")?;
    let install_key = InstallKey::load_or_create(&key_path)
        .with_context(|| format!("loading install key at {}", key_path.display()))?;

    let auth_summary = auth_summary(
        &resolved.config.http_auth,
        resolved.generated_token.as_deref(),
    );
    let node_allow_count = resolved.config.allowed_node_fingerprints.len();

    let handle = HubServer::start(install_key, resolved.config)
        .await
        .context("starting hrdr hub server")?;

    println!("hrdr hub listening:");
    println!("  node (Noise IK): {}", handle.node_addr());
    println!("  http/sse API:    http://{}", handle.http_addr());
    println!("  http auth:       {auth_summary}");
    println!("  allowed nodes:   {node_allow_count} pinned key(s)");
    println!();
    println!("Add this to ~/.config/hrdr/config.toml on any hrdr machine:");
    println!("[hub]");
    println!("addr = \"{}\"", handle.node_addr());
    println!("public_key = \"{}\"", handle.hub_public_key_b64());
    println!(
        "noise_public_key = \"{}\"",
        handle.hub_noise_public_key_b64()
    );
    println!("fingerprint = \"{}\"", handle.hub_fingerprint());
    println!();
    println!("Press Ctrl+C to stop.");

    if let Err(err) = tokio::signal::ctrl_c().await {
        bail!("failed listening for Ctrl+C: {err}");
    }
    drop(handle);
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn paired_peer(name: &str) -> (PeerConfig, String) {
        let key = InstallKey::generate();
        let noise_public_key = key.noise_keypair().public_key_b64();
        let fingerprint =
            parse_node_allow_entry(&noise_public_key).expect("parse peer fingerprint");
        let peer = PeerConfig {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port: 45850,
            public_key: Some(key.public_key_b64()),
            noise_public_key: Some(noise_public_key),
            transport: Default::default(),
        };
        (peer, fingerprint)
    }

    fn unpaired_peer(name: &str) -> PeerConfig {
        let key = InstallKey::generate();
        PeerConfig {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port: 45850,
            public_key: None,
            noise_public_key: Some(key.noise_keypair().public_key_b64()),
            transport: Default::default(),
        }
    }

    fn parse_hub(extra: &[&str]) -> Result<HubArgs, clap::Error> {
        let mut argv = vec!["hrdr", "hub"];
        argv.extend_from_slice(extra);
        let parsed = crate::Cli::try_parse_from(argv)?;
        let Some(crate::Command::Hub(args)) = parsed.command else {
            panic!("expected Command::Hub");
        };
        Ok(args)
    }

    #[test]
    fn hub_subcommand_parses_flags_and_env_defaults() {
        let (peer, _) = paired_peer("node-a");
        let parsed = crate::Cli::try_parse_from([
            "hrdr",
            "hub",
            "--listen",
            "127.0.0.1:46000",
            "--http-listen",
            "127.0.0.1:46001",
            "--tailscale-auth",
            "--tailscale-user",
            "  alice@example.com  ",
        ])
        .expect("parse hrdr hub flags");

        let Some(crate::Command::Hub(args)) = parsed.command else {
            panic!("expected Command::Hub");
        };
        let resolved = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect("resolve options");
        assert_eq!(
            resolved.config.node_listen_addr,
            "127.0.0.1:46000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.config.http_listen_addr,
            "127.0.0.1:46001".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Tailscale {
                allowed_user: "alice@example.com".to_string(),
            }
        );
        assert!(!resolved.config.allow_insecure_http);
        assert_eq!(resolved.config.allowed_node_fingerprints.len(), 1);
        assert!(resolved.generated_token.is_none());

        // When no flags are passed, env vars take effect; omitting token generates a 64-char hex token.
        let default_parsed = crate::Cli::try_parse_from(["hrdr", "hub"]).expect("parse bare hub");
        let Some(crate::Command::Hub(default_args)) = default_parsed.command else {
            panic!("expected Command::Hub");
        };
        let from_env = resolve_hub_options(
            &default_args,
            |k| match k {
                "HRDR_HUB_LISTEN_ADDR" => Some("127.0.0.1:47000".to_string()),
                "HRDR_HUB_HTTP_LISTEN_ADDR" => Some("127.0.0.1:47001".to_string()),
                _ => None,
            },
            &[peer],
        )
        .expect("resolve from env");
        assert_eq!(
            from_env.config.node_listen_addr,
            "127.0.0.1:47000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            from_env.config.http_listen_addr,
            "127.0.0.1:47001".parse::<SocketAddr>().unwrap()
        );
        let gen_tok = from_env
            .generated_token
            .expect("missing token should generate one");
        assert_eq!(gen_tok.len(), 64);
        assert_eq!(from_env.config.http_auth, HubHttpAuth::Bearer(gen_tok));
    }

    #[test]
    fn hub_cli_resolves_paired_peers_and_explicit_allowlist_override() {
        let (peer, peer_fp) = paired_peer("paired");
        let (other_peer, other_other_fp) = paired_peer("other");

        // Without --allow-node, paired [[peers]] entries with both keys are allowed
        // and unpaired entries are ignored.
        let args = parse_hub(&[]).expect("parse bare hub");
        let resolved =
            resolve_hub_options(&args, |_| None, &[peer.clone(), unpaired_peer("unpaired")])
                .expect("resolve paired peers");
        assert_eq!(
            resolved.config.allowed_node_fingerprints,
            HashSet::from([peer_fp.clone()])
        );

        // Supplying --allow-node makes it the complete allowlist (no peer merge).
        let args = parse_hub(&["--allow-node", &other_other_fp]).expect("parse allow-node");
        let resolved =
            resolve_hub_options(&args, |_| None, &[peer]).expect("resolve explicit allow-node");
        assert_eq!(
            resolved.config.allowed_node_fingerprints,
            HashSet::from([other_other_fp])
        );

        // A base64 Noise public key entry is accepted and normalized to a fingerprint.
        let other_fp = parse_node_allow_entry(&other_peer.noise_public_key.clone().unwrap())
            .expect("normalize noise key");
        let args = parse_hub(&[
            "--allow-node",
            &other_peer.noise_public_key.clone().unwrap(),
        ])
        .expect("parse allow-node key");
        let resolved = resolve_hub_options(&args, |_| None, &[]).expect("resolve key entry");
        assert_eq!(
            resolved.config.allowed_node_fingerprints,
            HashSet::from([other_fp])
        );

        // Invalid entries are rejected.
        let args = parse_hub(&["--allow-node", "not-a-node-key"]).expect("parse invalid entry");
        let err = match resolve_hub_options(&args, |_| None, &[]) {
            Ok(_) => panic!("invalid --allow-node must be rejected"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("noise_public_key"), "{err}");

        // Pairing keys are required: an unpaired peer does not satisfy the allowlist.
        let args = parse_hub(&[]).expect("parse bare hub");
        let err = match resolve_hub_options(&args, |_| None, &[unpaired_peer("unpaired")]) {
            Ok(_) => panic!("empty final allowlist must refuse hub startup"),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(message.contains("--allow-node"), "{message}");
        assert!(message.contains("[[peers]]"), "{message}");
        assert!(message.contains("hrdr hub --print-node"), "{message}");
    }

    #[test]
    fn hub_cli_requires_opt_in_for_non_loopback_cleartext_bearer() {
        let (peer, _) = paired_peer("paired");

        // Loopback bearer is allowed without the opt-in and has no warning.
        let args = parse_hub(&[]).expect("parse bare hub");
        let resolved =
            resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer)).expect("loopback");
        assert!(!resolved.config.allow_insecure_http);
        assert!(insecure_http_warning(&resolved.config).is_none());

        // Non-loopback bearer is refused before starting, naming the fix.
        let args =
            parse_hub(&["--http-listen", "0.0.0.0:45851"]).expect("parse non-loopback bearer");
        let err = match resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer)) {
            Ok(_) => panic!("non-loopback bearer must be rejected without opt-in"),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(message.contains("loopback"), "{message}");
        assert!(message.contains("TLS reverse proxy"), "{message}");
        assert!(message.contains("--allow-insecure-http"), "{message}");

        // Explicit opt-in accepts it and produces a clear warning.
        let args = parse_hub(&["--http-listen", "0.0.0.0:45851", "--allow-insecure-http"])
            .expect("parse opt-in bearer");
        let resolved = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect("opt-in bearer");
        assert!(resolved.config.allow_insecure_http);
        let warning = insecure_http_warning(&resolved.config).expect("expected cleartext warning");
        assert!(warning.contains("cleartext"), "{warning}");
        assert!(warning.contains("shell-equivalent"), "{warning}");
        assert!(warning.contains("token"), "{warning}");

        // --allow-insecure-http conflicts with --tailscale-auth.
        let err = parse_hub(&["--allow-insecure-http", "--tailscale-auth"])
            .expect_err("conflicting flags must be rejected by clap");
        assert!(err.to_string().contains("--allow-insecure-http"), "{err}");
    }

    #[test]
    fn hub_cli_tailscale_requires_pinned_or_explicit_any_user() {
        let (peer, _) = paired_peer("paired");

        // Tailscale auth without either user flag is refused.
        let args = parse_hub(&["--tailscale-auth"]).expect("parse tailscale-auth");
        let err = match resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer)) {
            Ok(_) => panic!("--tailscale-auth requires a user or explicit any-user opt-in"),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(message.contains("--tailscale-user"), "{message}");
        assert!(message.contains("--allow-any-tailscale-user"), "{message}");

        // Whitespace-only login is refused.
        let args = parse_hub(&["--tailscale-auth", "--tailscale-user", "   "])
            .expect("parse blank tailscale-user");
        let err = match resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer)) {
            Ok(_) => panic!("blank --tailscale-user must be rejected"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("--tailscale-user"), "{err}");

        // --allow-any-tailscale-user requires --tailscale-auth and conflicts with --tailscale-user.
        let err = parse_hub(&["--allow-any-tailscale-user"])
            .expect_err("any-user opt-in requires --tailscale-auth");
        assert!(err.to_string().contains("--tailscale-auth"), "{err}");
        let err = parse_hub(&[
            "--tailscale-auth",
            "--tailscale-user",
            "alice@example.com",
            "--allow-any-tailscale-user",
        ])
        .expect_err("pinned and any-user must conflict");
        assert!(
            err.to_string().contains("--allow-any-tailscale-user"),
            "{err}"
        );

        // Pinned user resolves to the exact-login variant and warns about spoofing.
        let args = parse_hub(&["--tailscale-auth", "--tailscale-user", "alice@example.com"])
            .expect("parse pinned tailscale");
        let resolved =
            resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer)).expect("pinned");
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Tailscale {
                allowed_user: "alice@example.com".to_string(),
            }
        );
        assert_eq!(
            auth_summary(&resolved.config.http_auth, None),
            "tailscale (Tailscale-User-Login == alice@example.com)"
        );
        let warning =
            tailscale_auth_warning(&resolved.config.http_auth).expect("expected tailscale warning");
        assert!(warning.contains("tailscale serve"), "{warning}");
        assert!(warning.contains("loopback"), "{warning}");
        assert!(warning.contains("forge"), "{warning}");
        assert!(warning.contains("Tailscale-User-Login"), "{warning}");

        // Explicit any-user opt-in resolves to TailscaleAnyUser and says ANY in summary.
        let args = parse_hub(&["--tailscale-auth", "--allow-any-tailscale-user"])
            .expect("parse any-user tailscale");
        let resolved = resolve_hub_options(&args, |_| None, &[peer]).expect("any-user");
        assert_eq!(resolved.config.http_auth, HubHttpAuth::TailscaleAnyUser);
        assert_eq!(
            auth_summary(&resolved.config.http_auth, None),
            "tailscale (ANY Tailscale user)"
        );
        let warning = tailscale_auth_warning(&resolved.config.http_auth)
            .expect("expected any-user tailscale warning");
        assert!(warning.contains("tailscale serve"), "{warning}");
        assert!(warning.contains("forge"), "{warning}");
        assert!(warning.contains("every tailnet login"), "{warning}");
    }

    #[test]
    fn hub_cli_rejects_malformed_config_and_invalid_peer_entries() {
        let config_diags_for_toml = |contents: &str| {
            let dir = tempfile::tempdir().expect("create temp config dir");
            let path = dir.path().join("config.toml");
            std::fs::write(&path, contents).expect("write temp config");
            ConfigDiagnostics {
                errors: hrdr_agent::config_file_errors(&path),
                warnings: Vec::new(),
            }
        };

        let malformed = config_diags_for_toml("[[peers]\nname = \"broken\"\n");
        assert!(
            !malformed.errors.is_empty(),
            "malformed TOML must produce diagnostics"
        );
        let err = hub_paired_peers_from_loaded_config(AgentConfig::default(), malformed, |_| {})
            .expect_err("malformed config must fail hub startup");
        let message = err.to_string();
        assert!(message.contains("could not parse config file"), "{message}");
        assert!(
            !message.contains("no allowed nodes"),
            "must fail as a config error, not an allowlist error: {message}"
        );

        let invalid_peer = config_diags_for_toml(
            "[[peers]]\nname = \"bad\"\nhost = \"127.0.0.1\"\nport = 1\npublic_key = \"not-base64\"\nnoise_public_key = \"not-base64\"\n",
        );
        assert!(
            !invalid_peer.errors.is_empty(),
            "invalid peer entry must produce diagnostics"
        );
        let err = hub_paired_peers_from_loaded_config(AgentConfig::default(), invalid_peer, |_| {})
            .expect_err("invalid peer entry must fail hub startup");
        let message = err.to_string();
        assert!(message.contains("peers[0]"), "{message}");
        assert!(
            !message.contains("no allowed nodes"),
            "must fail as a peer config error, not an allowlist error: {message}"
        );

        let mut warnings = Vec::new();
        let peers = hub_paired_peers_from_loaded_config(
            AgentConfig::default(),
            ConfigDiagnostics {
                errors: Vec::new(),
                warnings: vec!["HRDR_EXAMPLE warning".to_string()],
            },
            |msg| warnings.push(msg.to_string()),
        )
        .expect("warnings must not fail hub startup");
        assert!(peers.is_empty());
        assert_eq!(
            warnings,
            vec!["hrdr: configuration warnings:\n  HRDR_EXAMPLE warning"]
        );
    }

    #[test]
    fn hub_cli_rejects_non_loopback_tailscale_auth() {
        let (peer, _) = paired_peer("paired");
        let args = parse_hub(&[
            "--http-listen",
            "0.0.0.0:45851",
            "--tailscale-auth",
            "--tailscale-user",
            "alice@example.com",
        ])
        .expect("parse non-loopback tailscale args");
        let err = match resolve_hub_options(&args, |_| None, &[peer]) {
            Ok(_) => panic!("non-loopback --tailscale-auth must be rejected"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("loopback"), "{err}");
    }

    #[test]
    fn format_node_identity_prints_public_keys_and_fingerprint_only() {
        let key = InstallKey::from_bytes(&[0x42; 32]);
        let noise = key.noise_keypair();
        let expected = format!(
            "node install public key: {}\nnode Noise public key: {}\nnode Noise fingerprint: {}\n\nexample: hrdr hub --allow-node {}",
            key.public_key_b64(),
            noise.public_key_b64(),
            noise.fingerprint(),
            noise.fingerprint(),
        );
        assert_eq!(format_node_identity(&key), expected);
        assert!(expected.contains(&key.public_key_b64()));
        assert!(expected.contains(&noise.public_key_b64()));
        assert!(expected.contains(&format!("hrdr hub --allow-node {}", noise.fingerprint())));
    }

    #[test]
    fn print_node_flag_parses_without_other_hub_flags() {
        let args = parse_hub(&["--print-node"]).expect("parse --print-node");
        assert!(args.print_node);
    }
}
