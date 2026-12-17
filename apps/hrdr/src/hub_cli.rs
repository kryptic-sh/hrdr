//! `hrdr hub` CLI subcommand: runs the central remote-control hub server.

use std::collections::HashSet;
use std::net::SocketAddr;

use anyhow::{Context, Result, bail};
use clap::Args;
use hrdr_agent::hub::{
    DEFAULT_HUB_HTTP_LISTEN_ADDR, DEFAULT_HUB_LISTEN_ADDR, HubHttpAuth, HubServer, HubServerConfig,
    generate_hub_bearer_token, parse_node_allow_entry,
};
use hrdr_agent::messaging::InstallKey;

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

    /// Bearer token required by HTTP/SSE clients (or $HRDR_HUB_TOKEN). When
    /// omitted without `--tailscale-auth`, a random 32-byte hex token is
    /// generated and printed once on startup.
    #[arg(
        long = "token",
        value_name = "TOKEN",
        conflicts_with = "tailscale_auth"
    )]
    pub(crate) token: Option<String>,

    /// Authenticate HTTP/SSE clients using Tailscale's `Tailscale-User-Login`
    /// identity header (for loopback behind `tailscale serve`).
    #[arg(long = "tailscale-auth")]
    pub(crate) tailscale_auth: bool,

    /// Restrict `--tailscale-auth` to a single Tailscale user login.
    #[arg(
        long = "tailscale-user",
        value_name = "LOGIN",
        requires = "tailscale_auth"
    )]
    pub(crate) tailscale_user: Option<String>,

    /// Restrict inbound Noise IK nodes to specific Noise static public keys
    /// (base64 32-byte key or `sha256:<hex>` fingerprint); repeat for more than
    /// one.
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

fn resolve_hub_options(
    args: &HubArgs,
    env_get: impl Fn(&str) -> Option<String>,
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

    let mut generated_token = None;
    let http_auth = if args.tailscale_auth {
        if !http_listen_addr.ip().is_loopback() {
            bail!(
                "--tailscale-auth requires a loopback --http-listen address (got {http_listen_addr})"
            );
        }
        let allowed_user = match args.tailscale_user.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("--tailscale-user must not be empty");
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        HubHttpAuth::Tailscale { allowed_user }
    } else {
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

    let allowed_node_fingerprints = if args.allow_node.is_empty() {
        None
    } else {
        let mut set = HashSet::with_capacity(args.allow_node.len());
        for entry in &args.allow_node {
            let fp = parse_node_allow_entry(entry).map_err(|err| anyhow::anyhow!(err))?;
            set.insert(fp);
        }
        Some(set)
    };

    let mut config = HubServerConfig::new(node_listen_addr, http_listen_addr, http_auth);
    config.allowed_node_fingerprints = allowed_node_fingerprints;

    Ok(ResolvedHubOptions {
        config,
        generated_token,
    })
}

pub(crate) async fn run(args: HubArgs) -> Result<()> {
    let resolved = resolve_hub_options(&args, |k| std::env::var(k).ok())?;
    let key_path = InstallKey::default_path().context("resolving install key path")?;
    let install_key = InstallKey::load_or_create(&key_path)
        .with_context(|| format!("loading install key at {}", key_path.display()))?;

    let auth_summary = match (&resolved.config.http_auth, &resolved.generated_token) {
        (HubHttpAuth::Bearer(_), Some(tok)) => format!("bearer (generated once): {tok}"),
        (HubHttpAuth::Bearer(_), None) => "bearer (from --token / $HRDR_HUB_TOKEN)".to_string(),
        (
            HubHttpAuth::Tailscale {
                allowed_user: Some(user),
            },
            _,
        ) => {
            format!("tailscale (Tailscale-User-Login == {user})")
        }
        (HubHttpAuth::Tailscale { allowed_user: None }, _) => {
            "tailscale (any non-empty Tailscale-User-Login)".to_string()
        }
    };

    let node_allow_count = resolved
        .config
        .allowed_node_fingerprints
        .as_ref()
        .map(HashSet::len);

    let handle = HubServer::start(install_key, resolved.config)
        .await
        .context("starting hrdr hub server")?;

    println!("hrdr hub listening:");
    println!("  node (Noise IK): {}", handle.node_addr());
    println!("  http/sse API:    http://{}", handle.http_addr());
    println!("  http auth:       {auth_summary}");
    if let Some(count) = node_allow_count {
        println!("  allowed nodes:   {count} pinned key(s)");
    }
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

    #[test]
    fn hub_subcommand_parses_flags_and_env_defaults() {
        let parsed = crate::Cli::try_parse_from([
            "hrdr",
            "hub",
            "--listen",
            "127.0.0.1:46000",
            "--http-listen",
            "127.0.0.1:46001",
            "--tailscale-auth",
            "--tailscale-user",
            "alice@example.com",
        ])
        .expect("parse hrdr hub flags");

        let Some(crate::Command::Hub(args)) = parsed.command else {
            panic!("expected Command::Hub");
        };
        let resolved = resolve_hub_options(&args, |_| None).expect("resolve options");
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
                allowed_user: Some("alice@example.com".to_string()),
            }
        );
        assert!(resolved.generated_token.is_none());

        // When no flags are passed, env vars take effect; omitting token generates a 64-char hex token.
        let default_parsed = crate::Cli::try_parse_from(["hrdr", "hub"]).expect("parse bare hub");
        let Some(crate::Command::Hub(default_args)) = default_parsed.command else {
            panic!("expected Command::Hub");
        };
        let from_env = resolve_hub_options(&default_args, |k| match k {
            "HRDR_HUB_LISTEN_ADDR" => Some("127.0.0.1:47000".to_string()),
            "HRDR_HUB_HTTP_LISTEN_ADDR" => Some("127.0.0.1:47001".to_string()),
            _ => None,
        })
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
    fn hub_cli_rejects_non_loopback_tailscale_auth_and_empty_tailscale_user() {
        let non_loopback = crate::Cli::try_parse_from([
            "hrdr",
            "hub",
            "--http-listen",
            "0.0.0.0:45851",
            "--tailscale-auth",
        ])
        .expect("parse non-loopback tailscale args");
        let Some(crate::Command::Hub(args)) = non_loopback.command else {
            panic!("expected Command::Hub");
        };
        let err = match resolve_hub_options(&args, |_| None) {
            Ok(_) => panic!("non-loopback --tailscale-auth must be rejected"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("loopback"), "{err}");

        let empty_user = crate::Cli::try_parse_from([
            "hrdr",
            "hub",
            "--tailscale-auth",
            "--tailscale-user",
            "   ",
        ])
        .expect("parse empty tailscale-user args");
        let Some(crate::Command::Hub(args)) = empty_user.command else {
            panic!("expected Command::Hub");
        };
        let err = match resolve_hub_options(&args, |_| None) {
            Ok(_) => panic!("empty --tailscale-user must be rejected"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("--tailscale-user"), "{err}");
    }
}
