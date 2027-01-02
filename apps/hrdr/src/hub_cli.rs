//! `hrdr hub` CLI subcommand: runs the central remote-control hub server.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{
    Path,
    PathBuf,
};

use anyhow::{
    Context,
    Result,
    bail,
};
use clap::Args;
use hrdr_agent::hub::{
    DEFAULT_HUB_HTTP_LISTEN_ADDR,
    DEFAULT_HUB_LISTEN_ADDR,
    DEFAULT_HUB_SHUTDOWN_GRACE,
    HubBuildVersion,
    HubHttpAuth,
    HubServer,
    HubServerConfig,
    HubServerHandle,
    default_hub_state_dir,
    generate_hub_bearer_token,
    parse_hub_host_port,
    parse_node_allow_entry,
};
use hrdr_agent::messaging::{
    InstallKey,
    PeerConfig,
};
use hrdr_agent::{
    AgentConfig,
    ConfigDiagnostics,
    HubConfig,
};
use hrdr_tools::{
    Shutdown,
    ShutdownSignals,
};

#[derive(Args, Debug)]
pub(crate) struct HubArgs {
    /// TCP address for inbound Noise IK node connections (default 127.0.0.1:45850;
    /// `--listen` is an alias).
    #[arg(
        long = "node-listen-addr",
        visible_alias = "listen",
        value_name = "ADDR"
    )]
    pub(crate) node_listen_addr: Option<String>,

    /// TCP address for the HTTP/1.1 + SSE client API (default 127.0.0.1:45851;
    /// `--http-listen` is an alias).
    #[arg(
        long = "http-listen-addr",
        visible_alias = "http-listen",
        value_name = "ADDR"
    )]
    pub(crate) http_listen_addr: Option<String>,

    /// Advertised `HOST[:PORT]` that hrdr nodes use to reach this hub. When the
    /// port is omitted the bound node listener port is used. When omitted on an
    /// unspecified --node-listen-addr (0.0.0.0 / ::), startup prints a
    /// placeholder and warns.
    #[arg(long = "advertise-addr", value_name = "HOST[:PORT]")]
    pub(crate) advertise_addr: Option<String>,

    /// Print this node's install public key, Noise public key, and Noise
    /// fingerprint plus an example `hrdr hub --allow-node` command, then exit
    /// before binding sockets or resolving HTTP auth.
    #[arg(long = "print-node")]
    pub(crate) print_node: bool,

    /// Directory the hub keeps its durable state under: each node's session
    /// records and transcripts in the shared session format (default
    /// `$XDG_DATA_HOME/hrdr`; `$HRDR_HUB_STATE_DIR`). Must be an absolute path.
    #[arg(long = "state-dir", value_name = "DIR")]
    pub(crate) state_dir: Option<String>,

    /// Bearer token required by HTTP/SSE clients (or $HRDR_HUB_TOKEN). When
    /// omitted without `--tailscale-auth`, a random 32-byte hex token is
    /// generated and printed once on startup.
    #[arg(
        long = "token",
        value_name = "TOKEN",
        conflicts_with = "tailscale_auth"
    )]
    pub(crate) token: Option<String>,

    /// Read the bearer HTTP token from a file instead of `--token` or
    /// $HRDR_HUB_TOKEN. Outer whitespace is trimmed; the file must contain one
    /// token with no internal whitespace or control characters.
    #[arg(
        long = "token-file",
        value_name = "PATH",
        conflicts_with_all = ["token", "tailscale_auth"]
    )]
    pub(crate) token_file: Option<String>,

    /// Serve bearer-authenticated HTTP in cleartext on a non-loopback
    /// `--http-listen-addr` address. The bearer token is shell-equivalent local
    /// control and anyone on the network path can capture it; prefer loopback
    /// behind a TLS reverse proxy.
    #[arg(
        long = "allow-insecure-http",
        conflicts_with_all = ["tailscale_auth", "no_allow_insecure_http"]
    )]
    pub(crate) allow_insecure_http: bool,

    /// Turn off `hub.allow_insecure_http` from the config file.
    #[arg(
        long = "no-allow-insecure-http",
        conflicts_with = "allow_insecure_http"
    )]
    pub(crate) no_allow_insecure_http: bool,

    /// Authenticate HTTP/SSE clients using Tailscale's `Tailscale-User-Login`
    /// identity header (loopback only, behind trusted `tailscale serve` or a
    /// local proxy). Requires `--tailscale-user` or
    /// `--allow-any-tailscale-user`.
    #[arg(long = "tailscale-auth", conflicts_with = "no_tailscale_auth")]
    pub(crate) tailscale_auth: bool,

    /// Turn off `hub.tailscale_auth` from the config file.
    #[arg(long = "no-tailscale-auth", conflicts_with = "tailscale_auth")]
    pub(crate) no_tailscale_auth: bool,

    /// Restrict `--tailscale-auth` to this exact Tailscale user login.
    #[arg(
        long = "tailscale-user",
        value_name = "LOGIN",
        conflicts_with = "allow_any_tailscale_user"
    )]
    pub(crate) tailscale_user: Option<String>,

    /// Explicitly accept any non-empty `Tailscale-User-Login` with
    /// `--tailscale-auth` (every tailnet login can then control sessions).
    #[arg(
        long = "allow-any-tailscale-user",
        conflicts_with_all = ["tailscale_user", "no_allow_any_tailscale_user"]
    )]
    pub(crate) allow_any_tailscale_user: bool,

    /// Turn off `hub.allow_any_tailscale_user` from the config file.
    #[arg(
        long = "no-allow-any-tailscale-user",
        conflicts_with = "allow_any_tailscale_user"
    )]
    pub(crate) no_allow_any_tailscale_user: bool,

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct AdvertiseAddr {
    host: String,
    port: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BearerTokenSource {
    Cli,
    File,
    Env,
    ConfigFile,
    Generated,
}

#[derive(Debug)]
struct ResolvedHubOptions {
    config: HubServerConfig,
    generated_token: Option<String>,
    bearer_token_source: Option<BearerTokenSource>,
    advertise_addr: Option<AdvertiseAddr>,
    token_file_warning: Option<String>,
}

#[cfg(unix)]
fn token_file_permission_warning(path: &str, label: &str) -> Result<Option<String>> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::metadata(path).with_context(|| format!("reading {label} {path:?}"))?;
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 == 0 {
        return Ok(None);
    }
    Ok(Some(format!(
        "WARNING: {label} {path:?} has mode {mode:04o}; it holds a bearer token, so make it owner-only (mode 0600)."
    )))
}

#[cfg(not(unix))]
fn token_file_permission_warning(_path: &str, _label: &str) -> Result<Option<String>> {
    Ok(None)
}

/// Read a bearer token file named by the CLI flag or the config file, warning
/// on permissive Unix modes and refusing a blank or malformed token.
fn read_token_file(path: &str, label: &str) -> Result<(String, Option<String>)> {
    let contents =
        std::fs::read_to_string(path).with_context(|| format!("reading {label} {path:?}"))?;
    let warning = token_file_permission_warning(path, label)?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        bail!("{label} {path:?} is empty");
    }
    if has_whitespace_or_control(trimmed) {
        bail!(
            "{label} {path:?} must contain a single token with no whitespace or control characters"
        );
    }
    Ok((trimmed.to_string(), warning))
}

fn has_whitespace_or_control(value: &str) -> bool {
    value.chars().any(|c| c.is_whitespace() || c.is_control())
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

fn auth_summary(auth: &HubHttpAuth, source: Option<BearerTokenSource>) -> String {
    match auth {
        HubHttpAuth::Bearer(_) => match source {
            Some(BearerTokenSource::Cli) => "bearer (token from --token)".to_string(),
            Some(BearerTokenSource::File) => "bearer (token from --token-file)".to_string(),
            Some(BearerTokenSource::Env) => "bearer (token from $HRDR_HUB_TOKEN)".to_string(),
            Some(BearerTokenSource::ConfigFile) => "bearer (token from hub.token_file)".to_string(),
            Some(BearerTokenSource::Generated) | None => {
                "bearer (generated for this run)".to_string()
            }
        },
        HubHttpAuth::Tailscale { allowed_user } => {
            format!("tailscale (Tailscale-User-Login == {allowed_user})")
        }
        HubHttpAuth::TailscaleAnyUser => "tailscale (ANY Tailscale user)".to_string(),
    }
}

fn bearer_token_warning(source: Option<BearerTokenSource>) -> Option<&'static str> {
    match source {
        Some(BearerTokenSource::Cli) => Some(
            "WARNING: --token exposes the bearer token in process listings and shell history; prefer --token-file <PATH> or HRDR_HUB_TOKEN.",
        ),
        _ => None,
    }
}

fn advertised_hub_addr(
    advertise: Option<&AdvertiseAddr>,
    bind: SocketAddr,
) -> (String, Option<String>) {
    if let Some(advertise) = advertise {
        let port = advertise.port.unwrap_or(bind.port());
        return (format!("{}:{port}", advertise.host), None);
    }
    if bind.ip().is_unspecified() {
        let addr = format!("<hub-host-or-ip>:{}", bind.port());
        let warning = format!(
            "WARNING: hub node listener is bound to unspecified address {bind} and no advertise address was configured; replace the <hub-host-or-ip> placeholder with an address nodes can reach (e.g. a Tailscale MagicDNS name) by passing --advertise-addr <HOST[:PORT]>, setting HRDR_HUB_ADVERTISE_ADDR, or setting hub.advertise_addr."
        );
        return (addr, Some(warning));
    }
    if bind.ip().is_loopback() {
        return (
            bind.to_string(),
            Some(format!(
                "NOTE: advertise addr {bind} is loopback-only and reachable only by local nodes; pass --advertise-addr <HOST[:PORT]> or set HRDR_HUB_ADVERTISE_ADDR or hub.advertise_addr for remote nodes."
            )),
        );
    }
    (bind.to_string(), None)
}

fn format_startup_summary(
    handle: &HubServerHandle,
    client_addr: &str,
    auth_summary: &str,
    node_allow_count: usize,
    generated_token: Option<&str>,
    state_dir: Option<&Path>,
) -> String {
    let mut summary = String::new();
    summary.push_str("hrdr hub listening:\n");
    summary.push_str(&format!("  node (Noise IK): {}\n", handle.node_addr()));
    summary.push_str(&format!(
        "  http/sse API:    http://{}\n",
        handle.http_addr()
    ));
    summary.push_str(&format!("  advertise addr:  {client_addr}\n"));
    summary.push_str(&format!("  http auth:       {auth_summary}\n"));
    if let Some(token) = generated_token {
        summary.push_str(&format!("  bearer token:    {token}\n"));
        summary.push_str(
            "                   (shown once; set HRDR_HUB_TOKEN or pass --token-file to keep it across restarts)\n",
        );
    }
    summary.push_str(&format!(
        "  allowed nodes:   {node_allow_count} pinned key(s)\n"
    ));
    if let Some(dir) = state_dir {
        summary.push_str(&format!("  state dir:       {}\n", dir.display()));
    }
    summary.push('\n');
    summary.push_str("Add this to ~/.config/hrdr/config.toml on each hrdr node:\n");
    summary.push_str("[hub]\n");
    summary.push_str(&format!("addr = \"{client_addr}\"\n"));
    summary.push_str(&format!(
        "public_key = \"{}\"\n",
        handle.hub_public_key_b64()
    ));
    summary.push_str(&format!(
        "noise_public_key = \"{}\"\n",
        handle.hub_noise_public_key_b64()
    ));
    summary.push_str(&format!("fingerprint = \"{}\"", handle.hub_fingerprint()));
    summary
}

fn insecure_http_warning(config: &HubServerConfig) -> Option<String> {
    if !config.allow_insecure_http
        || !matches!(config.http_auth, HubHttpAuth::Bearer(_))
        || config.http_listen_addr.ip().is_loopback()
    {
        return None;
    }
    Some(format!(
        "WARNING: --allow-insecure-http (hub.allow_insecure_http) serves bearer-authenticated HTTP and the bearer token in cleartext over non-loopback {}. The token is shell-equivalent local control of every connected session; anyone on the network path can capture it. Prefer a loopback listener behind a TLS reverse proxy.",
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

fn hub_build_version() -> Result<HubBuildVersion> {
    let raw = format!(
        "{}+{}",
        env!("CARGO_PKG_VERSION"),
        env!("HRDR_BUILD_COMMIT")
    );
    raw.parse::<HubBuildVersion>()
        .map_err(|reason| anyhow::anyhow!("invalid hub build version {raw:?}: {reason}"))
}

/// Where a resolved hub option came from, for error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Cli,
    Env,
    Config,
    Default,
}

fn trimmed_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The highest-precedence layer naming a non-empty value: flag, environment,
/// then the `[hub]` config-file key, with the layer it came from.
fn first_set(
    flag: Option<&str>,
    env: Option<String>,
    config: Option<&str>,
) -> Option<(String, Layer)> {
    if let Some(raw) = flag.and_then(trimmed_non_empty) {
        return Some((raw, Layer::Cli));
    }
    if let Some(raw) = env.as_deref().and_then(trimmed_non_empty) {
        return Some((raw, Layer::Env));
    }
    config
        .and_then(trimmed_non_empty)
        .map(|raw| (raw, Layer::Config))
}

/// A boolean whose flag is a positive/`--no-*` pair: whichever flag was passed
/// wins, otherwise the config file's value.
fn resolve_toggle(positive: bool, negative: bool, config: bool) -> bool {
    if positive {
        true
    } else if negative {
        false
    } else {
        config
    }
}

fn parse_advertise_addr(raw: &str, label: &str) -> Result<AdvertiseAddr> {
    let (host, port) = parse_hub_host_port(raw)
        .map_err(|reason| anyhow::anyhow!("{label} is invalid; {reason}"))?;
    Ok(AdvertiseAddr { host, port })
}

/// The hub's durable state directory: `--state-dir`, `$HRDR_HUB_STATE_DIR`,
/// `[hub] state_dir`, else [`default_hub_state_dir`]. It must be absolute: a
/// relative one would put the hub's session files under whatever directory it
/// was started in.
fn resolve_state_dir(
    args: &HubArgs,
    env: Option<String>,
    hub_config: &HubConfig,
) -> Result<PathBuf> {
    let (dir, label) = if let Some(raw) = args.state_dir.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("--state-dir must not be empty");
        }
        (PathBuf::from(trimmed), "--state-dir")
    } else if let Some(raw) = env.and_then(|raw| trimmed_non_empty(&raw)) {
        (PathBuf::from(raw), "HRDR_HUB_STATE_DIR")
    } else if let Some(dir) = hub_config.state_dir.as_deref() {
        (dir.to_path_buf(), "hub.state_dir")
    } else {
        return Ok(default_hub_state_dir());
    };
    if !dir.is_absolute() {
        bail!(
            "{label} is invalid; expected an absolute path, got {:?}",
            dir.display().to_string()
        );
    }
    Ok(dir)
}

fn resolve_hub_options(
    args: &HubArgs,
    env_get: impl Fn(&str) -> Option<String>,
    paired_peers: &[PeerConfig],
    hub_config: &HubConfig,
) -> Result<ResolvedHubOptions> {
    let (listen_raw, listen_layer) = first_set(
        args.node_listen_addr.as_deref(),
        env_get("HRDR_HUB_LISTEN_ADDR"),
        hub_config.node_listen_addr.as_deref(),
    )
    .unwrap_or_else(|| (DEFAULT_HUB_LISTEN_ADDR.to_string(), Layer::Default));
    let node_listen_addr: SocketAddr = listen_raw.parse().with_context(|| {
        let label = match listen_layer {
            Layer::Cli => "--node-listen-addr",
            Layer::Env => "HRDR_HUB_LISTEN_ADDR",
            Layer::Config => "hub.node_listen_addr",
            Layer::Default => "default hub listen",
        };
        format!("invalid {label} address {listen_raw:?}")
    })?;

    let (http_listen_raw, http_listen_layer) = first_set(
        args.http_listen_addr.as_deref(),
        env_get("HRDR_HUB_HTTP_LISTEN_ADDR"),
        hub_config.http_listen_addr.as_deref(),
    )
    .unwrap_or_else(|| (DEFAULT_HUB_HTTP_LISTEN_ADDR.to_string(), Layer::Default));
    let http_listen_addr: SocketAddr = http_listen_raw.parse().with_context(|| {
        let label = match http_listen_layer {
            Layer::Cli => "--http-listen-addr",
            Layer::Env => "HRDR_HUB_HTTP_LISTEN_ADDR",
            Layer::Config => "hub.http_listen_addr",
            Layer::Default => "default hub http",
        };
        format!("invalid {label} address {http_listen_raw:?}")
    })?;

    let advertise_addr = if let Some(raw) = args.advertise_addr.as_deref() {
        if raw.trim().is_empty() {
            bail!("--advertise-addr must not be empty");
        }
        Some(parse_advertise_addr(
            raw,
            &format!("--advertise-addr {raw:?}"),
        )?)
    } else {
        match first_set(
            None,
            env_get("HRDR_HUB_ADVERTISE_ADDR"),
            hub_config.advertise_addr.as_deref(),
        ) {
            Some((raw, Layer::Env)) => Some(parse_advertise_addr(
                &raw,
                &format!("HRDR_HUB_ADVERTISE_ADDR = {raw:?}"),
            )?),
            Some((raw, Layer::Config)) => Some(parse_advertise_addr(
                &raw,
                &format!("hub.advertise_addr = {raw:?}"),
            )?),
            _ => None,
        }
    };

    let tailscale_auth = resolve_toggle(
        args.tailscale_auth,
        args.no_tailscale_auth,
        hub_config.tailscale_auth,
    );
    let allow_insecure_http = resolve_toggle(
        args.allow_insecure_http,
        args.no_allow_insecure_http,
        hub_config.allow_insecure_http,
    );
    if allow_insecure_http && tailscale_auth {
        bail!(
            "--allow-insecure-http (hub.allow_insecure_http) conflicts with --tailscale-auth (hub.tailscale_auth)"
        );
    }
    let flag_tailscale_user = match args.tailscale_user.as_deref() {
        Some(raw) => {
            let Some(trimmed) = trimmed_non_empty(raw) else {
                bail!("--tailscale-user must not be empty");
            };
            Some(trimmed)
        }
        None => None,
    };
    if flag_tailscale_user.is_some() && !tailscale_auth {
        bail!("--tailscale-user requires --tailscale-auth (or hub.tailscale_auth = true)");
    }
    // A config-file tailscale login is inert when a flag turns the mode off.
    let tailscale_user = if tailscale_auth {
        flag_tailscale_user.or_else(|| {
            hub_config
                .tailscale_user
                .as_deref()
                .and_then(trimmed_non_empty)
        })
    } else {
        None
    };
    let allow_any_tailscale_user = if tailscale_auth {
        resolve_toggle(
            args.allow_any_tailscale_user,
            args.no_allow_any_tailscale_user,
            hub_config.allow_any_tailscale_user,
        )
    } else if args.allow_any_tailscale_user {
        bail!(
            "--allow-any-tailscale-user requires --tailscale-auth (or hub.tailscale_auth = true)"
        );
    } else {
        false
    };
    if allow_any_tailscale_user && tailscale_user.is_some() {
        bail!(
            "--allow-any-tailscale-user (hub.allow_any_tailscale_user) conflicts with --tailscale-user (hub.tailscale_user)"
        );
    }

    let config_token_file = hub_config.token_file.as_deref().and_then(trimmed_non_empty);

    let mut generated_token = None;
    let mut bearer_token_source = None;
    let mut token_file_warning = None;
    let http_auth = if tailscale_auth {
        if !http_listen_addr.ip().is_loopback() {
            bail!(
                "--tailscale-auth requires a loopback --http-listen-addr address (got {http_listen_addr})"
            );
        }
        if let Some(flag) = args
            .token
            .as_deref()
            .map(|_| "--token")
            .or_else(|| args.token_file.as_deref().map(|_| "--token-file"))
        {
            bail!(
                "{flag} conflicts with tailscale auth; pass --no-tailscale-auth to use bearer auth"
            );
        }
        if config_token_file.is_some() {
            bail!(
                "hub.token_file conflicts with --tailscale-auth; pass --no-tailscale-auth or clear hub.token_file"
            );
        }
        if allow_any_tailscale_user {
            HubHttpAuth::TailscaleAnyUser
        } else {
            let Some(raw) = tailscale_user else {
                bail!(
                    "--tailscale-auth requires --tailscale-user <LOGIN> or --allow-any-tailscale-user (or hub.tailscale_user / hub.allow_any_tailscale_user)"
                );
            };
            HubHttpAuth::Tailscale { allowed_user: raw }
        }
    } else {
        if !http_listen_addr.ip().is_loopback() && !allow_insecure_http {
            bail!(
                "bearer auth on a non-loopback --http-listen-addr (hub.http_listen_addr) address ({http_listen_addr}) requires a loopback listener behind a TLS reverse proxy, or explicit --allow-insecure-http (hub.allow_insecure_http)"
            );
        }
        // A malformed value is refused only when this layer is the one that
        // supplies the token: a flag outranks it and ignores it, as every other
        // key does.
        let env_token = env_get("HRDR_HUB_TOKEN").and_then(|raw| trimmed_non_empty(&raw));
        let explicit_token = if let Some(raw) = args.token.as_deref() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("--token must not be empty");
            }
            if has_whitespace_or_control(trimmed) {
                bail!("--token must not contain whitespace or control characters");
            }
            Some((trimmed.to_string(), BearerTokenSource::Cli))
        } else if let Some(raw_path) = args.token_file.as_deref() {
            if raw_path.trim().is_empty() {
                bail!("--token-file must not be empty");
            }
            let (token, warning) = read_token_file(raw_path, "--token-file")?;
            token_file_warning = warning;
            Some((token, BearerTokenSource::File))
        } else if let Some(token) = env_token {
            if has_whitespace_or_control(&token) {
                bail!("HRDR_HUB_TOKEN must not contain whitespace or control characters");
            }
            Some((token, BearerTokenSource::Env))
        } else if let Some(raw_path) = config_token_file {
            let (token, warning) = read_token_file(&raw_path, "hub.token_file")?;
            token_file_warning = warning;
            Some((token, BearerTokenSource::ConfigFile))
        } else {
            None
        };
        match explicit_token {
            Some((tok, source)) => {
                bearer_token_source = Some(source);
                HubHttpAuth::Bearer(tok)
            }
            None => {
                let tok = generate_hub_bearer_token();
                generated_token = Some(tok.clone());
                bearer_token_source = Some(BearerTokenSource::Generated);
                HubHttpAuth::Bearer(tok)
            }
        }
    };

    let mut config = HubServerConfig::new(node_listen_addr, http_listen_addr, http_auth);
    config.build_version = hub_build_version()?;
    config.allow_insecure_http = allow_insecure_http;
    config.state_dir = Some(resolve_state_dir(
        args,
        env_get("HRDR_HUB_STATE_DIR"),
        hub_config,
    )?);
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
        bearer_token_source,
        advertise_addr,
        token_file_warning,
    })
}

fn hub_agent_config_from_loaded(
    config: AgentConfig,
    diags: ConfigDiagnostics,
    mut warn: impl FnMut(&str),
) -> Result<AgentConfig> {
    if let Some(msg) = diags.error_message() {
        bail!("{msg}");
    }
    if let Some(msg) = diags.warning_message() {
        warn(&msg);
    }
    Ok(config)
}

fn load_hub_agent_config() -> Result<AgentConfig> {
    let (config, diags) = AgentConfig::load_diagnosed();
    hub_agent_config_from_loaded(config, diags, |msg| eprintln!("{msg}"))
}

/// Ctrl+C and, on Unix, SIGTERM.
fn install_shutdown_signals() -> Result<ShutdownSignals> {
    ShutdownSignals::listen(&[Shutdown::Interrupt, Shutdown::Terminate])
        .context("installing the shutdown signal handlers")
}

pub(crate) async fn run(args: HubArgs) -> Result<()> {
    if args.print_node {
        let key_path = InstallKey::default_path().context("resolving install key path")?;
        let install_key = InstallKey::load_or_create(&key_path)
            .with_context(|| format!("loading install key at {}", key_path.display()))?;
        println!("{}", format_node_identity(&install_key));
        return Ok(());
    }

    // Install signal handlers before startup can report readiness so a signal
    // that arrives immediately after the summary still takes the graceful path.
    let mut shutdown_signals = install_shutdown_signals()?;

    let agent_config = load_hub_agent_config()?;
    let resolved = resolve_hub_options(
        &args,
        |k| std::env::var(k).ok(),
        &agent_config.peers,
        &agent_config.hub,
    )?;
    if let Some(warning) = bearer_token_warning(resolved.bearer_token_source) {
        eprintln!("{warning}");
    }
    if let Some(warning) = resolved.token_file_warning.as_deref() {
        eprintln!("{warning}");
    }
    if let Some(warning) = insecure_http_warning(&resolved.config) {
        eprintln!("{warning}");
    }
    if let Some(warning) = tailscale_auth_warning(&resolved.config.http_auth) {
        eprintln!("{warning}");
    }

    let key_path = InstallKey::default_path().context("resolving install key path")?;
    let install_key = InstallKey::load_or_create(&key_path)
        .with_context(|| format!("loading install key at {}", key_path.display()))?;

    let auth_summary = auth_summary(&resolved.config.http_auth, resolved.bearer_token_source);
    let node_allow_count = resolved.config.allowed_node_fingerprints.len();
    let state_dir = resolved.config.state_dir.clone();
    let generated_token = match resolved.bearer_token_source {
        Some(BearerTokenSource::Generated) => resolved.generated_token.clone(),
        _ => None,
    };

    let handle = HubServer::start(install_key, resolved.config)
        .await
        .context("starting hrdr hub server")?;

    let (client_addr, advertise_warning) =
        advertised_hub_addr(resolved.advertise_addr.as_ref(), handle.node_addr());
    if let Some(warning) = advertise_warning {
        eprintln!("{warning}");
    }

    println!(
        "{}",
        format_startup_summary(
            &handle,
            &client_addr,
            &auth_summary,
            node_allow_count,
            generated_token.as_deref(),
            state_dir.as_deref(),
        )
    );
    println!();
    #[cfg(unix)]
    println!("Press Ctrl+C or send SIGTERM to stop.");
    #[cfg(not(unix))]
    println!("Press Ctrl+C to stop.");

    let signal = shutdown_signals.recv().await.name();
    println!("hrdr hub shutting down ({signal})...");
    handle.shutdown(DEFAULT_HUB_SHUTDOWN_GRACE).await;
    println!("hrdr hub stopped.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    /// `resolve_hub_options` with an empty `[hub]` config-file layer, for tests
    /// that exercise the flags and environment only.
    fn resolve_hub_options(
        args: &HubArgs,
        env_get: impl Fn(&str) -> Option<String>,
        paired_peers: &[PeerConfig],
    ) -> Result<ResolvedHubOptions> {
        super::resolve_hub_options(args, env_get, paired_peers, &HubConfig::default())
    }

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

        // --allow-any-tailscale-user requires --tailscale-auth and conflicts with
        // --tailscale-user (checked on the merged layers: the config file may
        // supply the auth switch).
        let args = parse_hub(&["--allow-any-tailscale-user"]).expect("parse any-user opt-in");
        let err = match resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer)) {
            Ok(_) => panic!("any-user opt-in requires --tailscale-auth"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("--tailscale-auth"), "{err}");
        let args =
            parse_hub(&["--tailscale-user", "alice@example.com"]).expect("parse bare tailscale");
        let err = match resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer)) {
            Ok(_) => panic!("--tailscale-user requires --tailscale-auth"),
            Err(err) => err,
        };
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
        let err = hub_agent_config_from_loaded(AgentConfig::default(), malformed, |_| {})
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
        let err = hub_agent_config_from_loaded(AgentConfig::default(), invalid_peer, |_| {})
            .expect_err("invalid peer entry must fail hub startup");
        let message = err.to_string();
        assert!(message.contains("peers[0]"), "{message}");
        assert!(
            !message.contains("no allowed nodes"),
            "must fail as a peer config error, not an allowlist error: {message}"
        );

        let mut warnings = Vec::new();
        let loaded = hub_agent_config_from_loaded(
            AgentConfig::default(),
            ConfigDiagnostics {
                errors: Vec::new(),
                warnings: vec!["HRDR_EXAMPLE warning".to_string()],
            },
            |msg| warnings.push(msg.to_string()),
        )
        .expect("warnings must not fail hub startup");
        assert!(loaded.peers.is_empty());
        assert_eq!(
            warnings,
            vec!["hrdr: configuration warnings:\n  HRDR_EXAMPLE warning"]
        );
    }

    fn hub_config_with_server_addrs() -> HubConfig {
        HubConfig {
            node_listen_addr: Some("127.0.0.1:48000".to_string()),
            http_listen_addr: Some("127.0.0.1:48001".to_string()),
            advertise_addr: Some("hub.config.ts.net:9877".to_string()),
            ..HubConfig::default()
        }
    }

    #[test]
    fn hub_cli_config_file_layers_under_environment_and_flags() {
        let (peer, _) = paired_peer("paired");
        let config = hub_config_with_server_addrs();

        // Config alone beats the defaults: both listeners and the advertise
        // address come from [hub].
        let args = parse_hub(&[]).expect("parse bare hub");
        let resolved =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &config)
                .expect("resolve from config file");
        assert_eq!(
            resolved.config.node_listen_addr,
            "127.0.0.1:48000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.config.http_listen_addr,
            "127.0.0.1:48001".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.advertise_addr,
            Some(AdvertiseAddr {
                host: "hub.config.ts.net".to_string(),
                port: Some(9877),
            })
        );

        // The environment outranks the file...
        let env = |k: &str| match k {
            "HRDR_HUB_LISTEN_ADDR" => Some("127.0.0.1:48100".to_string()),
            "HRDR_HUB_HTTP_LISTEN_ADDR" => Some("127.0.0.1:48101".to_string()),
            "HRDR_HUB_ADVERTISE_ADDR" => Some("hub.env.ts.net:1111".to_string()),
            _ => None,
        };
        let resolved = super::resolve_hub_options(&args, env, std::slice::from_ref(&peer), &config)
            .expect("resolve from environment over config");
        assert_eq!(
            resolved.config.node_listen_addr,
            "127.0.0.1:48100".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.config.http_listen_addr,
            "127.0.0.1:48101".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.advertise_addr,
            Some(AdvertiseAddr {
                host: "hub.env.ts.net".to_string(),
                port: Some(1111),
            })
        );

        // ...and an explicit flag outranks both.
        let flag_args = parse_hub(&[
            "--node-listen-addr",
            "127.0.0.1:48200",
            "--http-listen-addr",
            "127.0.0.1:48201",
            "--advertise-addr",
            "hub.flag.ts.net:2222",
        ])
        .expect("parse canonical hub flags");
        let resolved = super::resolve_hub_options(&flag_args, env, &[peer], &config)
            .expect("resolve from flags over environment over config");
        assert_eq!(
            resolved.config.node_listen_addr,
            "127.0.0.1:48200".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.config.http_listen_addr,
            "127.0.0.1:48201".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            resolved.advertise_addr,
            Some(AdvertiseAddr {
                host: "hub.flag.ts.net".to_string(),
                port: Some(2222),
            })
        );

        // The older short flags remain aliases of the canonical names.
        let alias_args = parse_hub(&[
            "--listen",
            "127.0.0.1:48300",
            "--http-listen",
            "127.0.0.1:48301",
        ])
        .expect("parse alias hub flags");
        assert_eq!(
            alias_args.node_listen_addr.as_deref(),
            Some("127.0.0.1:48300")
        );
        assert_eq!(
            alias_args.http_listen_addr.as_deref(),
            Some("127.0.0.1:48301")
        );
    }

    #[test]
    fn hub_cli_config_file_refuses_unknown_and_invalid_hub_server_keys() {
        let config_errors = |contents: &str| {
            let dir = tempfile::tempdir().expect("create temp config dir");
            let path = dir.path().join("config.toml");
            std::fs::write(&path, contents).expect("write temp config");
            hrdr_agent::config_file_errors(&path)
        };

        // A typo'd server key is refused as an unknown field, like any other
        // config key.
        let errors = config_errors("[hub]\nnode_listen = \"127.0.0.1:45850\"\n");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("could not parse config file"),
            "{errors:?}"
        );
        assert!(errors[0].contains("node_listen"), "{errors:?}");

        // A bearer token is never a config key.
        let errors = config_errors("[hub]\ntoken = \"a-bearer-token\"\n");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("token"), "{errors:?}");

        // Invalid server values and contradictory auth pairs are refused with
        // the key named.
        for (contents, needle) in [
            (
                "[hub]\nnode_listen_addr = \"not-an-addr\"\n",
                "hub.node_listen_addr",
            ),
            (
                "[hub]\nhttp_listen_addr = \"127.0.0.1\"\n",
                "hub.http_listen_addr",
            ),
            (
                "[hub]\nadvertise_addr = \"http://hub:9877\"\n",
                "hub.advertise_addr",
            ),
            ("[hub]\ntoken_file = \"   \"\n", "hub.token_file"),
            (
                "[hub]\ntailscale_user = \"alice@example.com\"\n",
                "hub.tailscale_user requires hub.tailscale_auth",
            ),
            (
                "[hub]\nallow_insecure_http = true\ntailscale_auth = true\n",
                "hub.allow_insecure_http conflicts with hub.tailscale_auth",
            ),
        ] {
            let errors = config_errors(contents);
            assert!(!errors.is_empty(), "{contents:?} must be refused");
            assert!(
                errors.iter().any(|e| e.contains(needle)),
                "{contents:?}: {errors:?}"
            );
        }

        // Server keys alone are valid without the node-client keys; a node
        // client block still requires its three keys.
        assert!(
            config_errors("[hub]\nnode_listen_addr = \"127.0.0.1:45850\"\n").is_empty(),
            "server-only [hub] must be valid"
        );
        let errors =
            config_errors("[hub]\nnode_listen_addr = \"127.0.0.1:45850\"\npublic_key = \"x\"\n");
        assert!(
            errors.iter().any(|e| e.contains("hub.addr is required")),
            "{errors:?}"
        );
    }

    #[test]
    fn hub_cli_config_file_sets_token_file_and_bearer_auth_under_flags() {
        let (peer, _) = paired_peer("paired");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub-token");
        std::fs::write(&path, "config-file-token\n").unwrap();
        let path_str = path.to_str().unwrap();
        let config = HubConfig {
            token_file: Some(path_str.to_string()),
            ..HubConfig::default()
        };

        let args = parse_hub(&[]).expect("parse bare hub");
        let resolved =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &config)
                .expect("resolve token file from config");
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("config-file-token".to_string())
        );
        assert_eq!(
            resolved.bearer_token_source,
            Some(BearerTokenSource::ConfigFile)
        );
        let summary = auth_summary(&resolved.config.http_auth, resolved.bearer_token_source);
        assert_eq!(summary, "bearer (token from hub.token_file)");
        assert!(!summary.contains("config-file-token"), "{summary}");

        // HRDR_HUB_TOKEN outranks the config file's token_file.
        let resolved = super::resolve_hub_options(
            &args,
            |k| (k == "HRDR_HUB_TOKEN").then(|| "env-token".to_string()),
            std::slice::from_ref(&peer),
            &config,
        )
        .expect("resolve env token over config token file");
        assert_eq!(resolved.bearer_token_source, Some(BearerTokenSource::Env));
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("env-token".to_string())
        );

        // A blank HRDR_HUB_TOKEN is unset, so the config file's token_file is
        // still used (systemd and docker often pass the variable empty).
        let resolved = super::resolve_hub_options(
            &args,
            |k| (k == "HRDR_HUB_TOKEN").then(|| "   ".to_string()),
            std::slice::from_ref(&peer),
            &config,
        )
        .expect("blank env token is unset and falls to the config token file");
        assert_eq!(
            resolved.bearer_token_source,
            Some(BearerTokenSource::ConfigFile)
        );
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("config-file-token".to_string())
        );

        // --token-file outranks both, and a malformed env token is ignored when
        // a flag is the layer that supplies the token.
        let flag_path = dir.path().join("flag-token");
        std::fs::write(&flag_path, "flag-token\n").unwrap();
        let args = parse_hub(&["--token-file", flag_path.to_str().unwrap()])
            .expect("parse token-file flag");
        let resolved = super::resolve_hub_options(
            &args,
            |k| (k == "HRDR_HUB_TOKEN").then(|| "env-token".to_string()),
            std::slice::from_ref(&peer),
            &config,
        )
        .expect("resolve flag token file over env and config");
        assert_eq!(resolved.bearer_token_source, Some(BearerTokenSource::File));
        let resolved = super::resolve_hub_options(
            &args,
            |k| (k == "HRDR_HUB_TOKEN").then(|| "bad token".to_string()),
            std::slice::from_ref(&peer),
            &config,
        )
        .expect("a flag token ignores a malformed env token");
        assert_eq!(resolved.bearer_token_source, Some(BearerTokenSource::File));
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("flag-token".to_string())
        );
    }

    #[test]
    fn hub_cli_config_file_sets_auth_switches_and_flags_override_them() {
        let (peer, _) = paired_peer("paired");

        // Tailscale auth and the pinned login come from [hub].
        let tailscale = HubConfig {
            tailscale_auth: true,
            tailscale_user: Some("alice@example.com".to_string()),
            ..HubConfig::default()
        };
        let args = parse_hub(&[]).expect("parse bare hub");
        let resolved =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &tailscale)
                .expect("resolve tailscale auth from config");
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Tailscale {
                allowed_user: "alice@example.com".to_string(),
            }
        );

        // A --tailscale-user flag replaces the configured login.
        let args = parse_hub(&["--tailscale-user", "bob@example.com"]).expect("parse flag login");
        let resolved =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &tailscale)
                .expect("resolve flag login over config login");
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Tailscale {
                allowed_user: "bob@example.com".to_string(),
            }
        );

        // --no-tailscale-auth switches the config's mode back to bearer.
        let args = parse_hub(&["--no-tailscale-auth"]).expect("parse negative flag");
        let resolved =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &tailscale)
                .expect("resolve bearer over configured tailscale auth");
        assert!(matches!(resolved.config.http_auth, HubHttpAuth::Bearer(_)));

        // A bearer flag contradicts the config's tailscale mode.
        let args = parse_hub(&["--token", "flag-token"]).expect("parse token flag");
        let err =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &tailscale)
                .expect_err("token flag must conflict with configured tailscale auth");
        assert!(err.to_string().contains("--no-tailscale-auth"), "{err}");

        // An any-user config conflicts with a pinned flag login.
        let any_user = HubConfig {
            tailscale_auth: true,
            allow_any_tailscale_user: true,
            ..HubConfig::default()
        };
        let args = parse_hub(&["--tailscale-user", "alice@example.com"]).expect("parse flag login");
        let err =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &any_user)
                .expect_err("any-user config must conflict with a pinned flag login");
        assert!(
            err.to_string().contains("hub.allow_any_tailscale_user"),
            "{err}"
        );

        // --no-allow-any-tailscale-user turns the config's any-user opt-in
        // off, leaving tailscale auth with neither a login nor the opt-in.
        let args =
            parse_hub(&["--no-allow-any-tailscale-user"]).expect("parse negative any-user flag");
        let err =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &any_user)
                .expect_err("negated any-user opt-in leaves tailscale auth without a policy");
        let message = err.to_string();
        assert!(message.contains("--tailscale-user"), "{message}");
        assert!(message.contains("--allow-any-tailscale-user"), "{message}");

        // The cleartext opt-in comes from [hub], and its --no- flag turns it
        // off (which then refuses the non-loopback bearer listener).
        let insecure = HubConfig {
            http_listen_addr: Some("0.0.0.0:48001".to_string()),
            allow_insecure_http: true,
            ..HubConfig::default()
        };
        let args = parse_hub(&[]).expect("parse bare hub");
        let resolved =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &insecure)
                .expect("resolve cleartext opt-in from config");
        assert!(resolved.config.allow_insecure_http);
        assert!(insecure_http_warning(&resolved.config).is_some());
        let args = parse_hub(&["--no-allow-insecure-http"]).expect("parse negative opt-in");
        let err = super::resolve_hub_options(&args, |_| None, &[peer], &insecure)
            .expect_err("negative opt-in must refuse non-loopback bearer");
        assert!(err.to_string().contains("--allow-insecure-http"), "{err}");
    }

    #[test]
    fn hub_cli_reads_hub_server_options_from_the_xdg_config_path() {
        hrdr_test_support::with_test_env(|tmp| {
            let config_dir = tmp.path().join("config").join("hrdr");
            std::fs::create_dir_all(&config_dir).expect("create config dir");
            let key = InstallKey::generate();
            let contents = format!(
                "[[peers]]\nname = \"node-a\"\nhost = \"127.0.0.1\"\nport = 45850\npublic_key = \"{}\"\nnoise_public_key = \"{}\"\n\n[hub]\nnode_listen_addr = \"127.0.0.1:48400\"\nhttp_listen_addr = \"127.0.0.1:48401\"\nadvertise_addr = \"hub.file.ts.net:9877\"\n",
                key.public_key_b64(),
                key.noise_keypair().public_key_b64(),
            );
            std::fs::write(config_dir.join("config.toml"), contents).expect("write config");

            let loaded = load_hub_agent_config().expect("load hub agent config");
            assert_eq!(loaded.peers.len(), 1);
            assert_eq!(
                loaded.hub.node_listen_addr.as_deref(),
                Some("127.0.0.1:48400")
            );
            assert_eq!(
                loaded.hub.http_listen_addr.as_deref(),
                Some("127.0.0.1:48401")
            );
            assert_eq!(
                loaded.hub.advertise_addr.as_deref(),
                Some("hub.file.ts.net:9877")
            );

            let args = parse_hub(&[]).expect("parse bare hub");
            let resolved = super::resolve_hub_options(&args, |_| None, &loaded.peers, &loaded.hub)
                .expect("resolve from the loaded config");
            assert_eq!(
                resolved.config.node_listen_addr,
                "127.0.0.1:48400".parse::<SocketAddr>().unwrap()
            );
            assert_eq!(
                resolved.config.http_listen_addr,
                "127.0.0.1:48401".parse::<SocketAddr>().unwrap()
            );
            assert_eq!(
                resolved.advertise_addr,
                Some(AdvertiseAddr {
                    host: "hub.file.ts.net".to_string(),
                    port: Some(9877),
                })
            );
            assert_eq!(resolved.config.allowed_node_fingerprints.len(), 1);

            // A flag still wins over the file.
            let args = parse_hub(&["--node-listen-addr", "127.0.0.1:48500"])
                .expect("parse upstream listen flag");
            let resolved = super::resolve_hub_options(&args, |_| None, &loaded.peers, &loaded.hub)
                .expect("resolve flag over the loaded config");
            assert_eq!(
                resolved.config.node_listen_addr,
                "127.0.0.1:48500".parse::<SocketAddr>().unwrap()
            );
            assert_eq!(
                resolved.config.http_listen_addr,
                "127.0.0.1:48401".parse::<SocketAddr>().unwrap()
            );
        });

        // An invalid server key on the config path fails hub startup.
        hrdr_test_support::with_test_env(|tmp| {
            let config_dir = tmp.path().join("config").join("hrdr");
            std::fs::create_dir_all(&config_dir).expect("create config dir");
            std::fs::write(
                config_dir.join("config.toml"),
                "[hub]\nnode_listen_addr = \"not-an-addr\"\n",
            )
            .expect("write config");
            let err = load_hub_agent_config().expect_err("invalid [hub] key must fail startup");
            let message = err.to_string();
            assert!(message.contains("hub.node_listen_addr"), "{message}");
        });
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

    #[test]
    fn hub_cli_advertised_addr_handles_explicit_unspecified_loopback_and_concrete_binds() {
        let explicit = AdvertiseAddr {
            host: "hub.tailnet.ts.net".to_string(),
            port: None,
        };
        assert_eq!(
            advertised_hub_addr(Some(&explicit), "127.0.0.1:45850".parse().unwrap()),
            ("hub.tailnet.ts.net:45850".to_string(), None)
        );
        let explicit_port = AdvertiseAddr {
            host: "hub.tailnet.ts.net".to_string(),
            port: Some(443),
        };
        assert_eq!(
            advertised_hub_addr(Some(&explicit_port), "0.0.0.0:45850".parse().unwrap()),
            ("hub.tailnet.ts.net:443".to_string(), None)
        );
        let explicit_v6 = AdvertiseAddr {
            host: "[fd7a::1]".to_string(),
            port: None,
        };
        assert_eq!(
            advertised_hub_addr(Some(&explicit_v6), "0.0.0.0:45850".parse().unwrap()),
            ("[fd7a::1]:45850".to_string(), None)
        );

        for bind in ["0.0.0.0:45850", "[::]:45850"] {
            let bind: SocketAddr = bind.parse().unwrap();
            let (addr, warning) = advertised_hub_addr(None, bind);
            assert_eq!(addr, format!("<hub-host-or-ip>:{}", bind.port()));
            let warning = warning.expect("unspecified bind must warn");
            assert!(warning.contains(&bind.to_string()), "{warning}");
            assert!(
                warning.contains("--advertise-addr <HOST[:PORT]>"),
                "{warning}"
            );
            assert!(warning.contains("HRDR_HUB_ADVERTISE_ADDR"), "{warning}");
            assert!(warning.contains("Tailscale MagicDNS"), "{warning}");
        }

        for bind in ["127.0.0.1:45850", "[::1]:45850"] {
            let bind: SocketAddr = bind.parse().unwrap();
            let (addr, note) = advertised_hub_addr(None, bind);
            assert_eq!(addr, bind.to_string());
            let note = note.expect("loopback bind must note local-only reachability");
            assert!(note.contains("loopback"), "{note}");
            assert!(note.contains("--advertise-addr <HOST[:PORT]>"), "{note}");
        }

        let concrete: SocketAddr = "192.168.1.5:45850".parse().unwrap();
        assert_eq!(
            advertised_hub_addr(None, concrete),
            (concrete.to_string(), None)
        );
    }

    #[test]
    fn hub_cli_resolves_advertise_addr_from_flag_and_env() {
        let (peer, _) = paired_peer("paired");

        let args = parse_hub(&["--advertise-addr", "hub.tailnet.ts.net"]).unwrap();
        let resolved = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect("resolve host-only advertise");
        assert_eq!(
            resolved.advertise_addr,
            Some(AdvertiseAddr {
                host: "hub.tailnet.ts.net".to_string(),
                port: None,
            })
        );

        let args = parse_hub(&["--advertise-addr", "[fd7a:0::1]:45850"]).unwrap();
        let resolved = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect("resolve bracketed IPv6 advertise");
        assert_eq!(
            resolved.advertise_addr,
            Some(AdvertiseAddr {
                host: "[fd7a::1]".to_string(),
                port: Some(45850),
            })
        );

        let args = parse_hub(&[]).unwrap();
        let resolved = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_ADVERTISE_ADDR" => Some("  hub.tailnet.ts.net:9877  ".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect("resolve env advertise");
        assert_eq!(
            resolved.advertise_addr,
            Some(AdvertiseAddr {
                host: "hub.tailnet.ts.net".to_string(),
                port: Some(9877),
            })
        );

        // Explicit --advertise-addr overrides HRDR_HUB_ADVERTISE_ADDR.
        let args = parse_hub(&["--advertise-addr", "hub.flag.ts.net:1111"]).unwrap();
        let resolved = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_ADVERTISE_ADDR" => Some("hub.env.ts.net:2222".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect("flag advertise overrides env");
        assert_eq!(
            resolved.advertise_addr,
            Some(AdvertiseAddr {
                host: "hub.flag.ts.net".to_string(),
                port: Some(1111),
            })
        );

        let args = parse_hub(&[]).unwrap();
        let resolved = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_ADVERTISE_ADDR" => Some("   ".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect("empty env advertise is unset");
        assert_eq!(resolved.advertise_addr, None);

        let args = parse_hub(&["--advertise-addr", "   "]).unwrap();
        let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect_err("blank --advertise-addr must be rejected");
        assert_eq!(err.to_string(), "--advertise-addr must not be empty");

        for (raw, needle) in [
            ("http://hub:9877", "scheme"),
            ("hub:9877/path", "path"),
            ("fd7a::1:45850", "bracket IPv6 addresses"),
            ("hub:0", "range"),
            ("hub:abc", "numeric"),
            ("hub\":9877", "invalid character"),
            ("a\\b:9877", "invalid character"),
            ("%2f:9877", "invalid character"),
            ("..:9877", "empty label"),
            ("-:9877", "hyphen"),
            ("a..b:9877", "empty label"),
        ] {
            let arg = format!("--advertise-addr={raw}");
            let args = parse_hub(&[&arg]).unwrap();
            let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
                .expect_err("invalid --advertise-addr must be rejected");
            let message = err.to_string();
            assert!(
                message.starts_with(&format!("--advertise-addr {raw:?} is invalid; ")),
                "{raw:?}: {message}"
            );
            assert!(message.contains(needle), "{raw:?}: {message}");
        }

        let args = parse_hub(&[]).unwrap();
        let err = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_ADVERTISE_ADDR" => Some("http://hub:9877".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect_err("invalid env advertise must be rejected");
        assert!(
            err.to_string()
                .starts_with("HRDR_HUB_ADVERTISE_ADDR = \"http://hub:9877\" is invalid; "),
            "{err}"
        );
        let args = parse_hub(&[]).unwrap();
        let err = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_ADVERTISE_ADDR" => Some("..:9877".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect_err("invalid env host must be rejected");
        assert!(
            err.to_string()
                .starts_with("HRDR_HUB_ADVERTISE_ADDR = \"..:9877\" is invalid; "),
            "{err}"
        );
        assert!(err.to_string().contains("empty label"), "{err}");
    }

    #[test]
    fn hub_cli_token_file_trims_newline_and_keeps_token_out_of_sources_and_summary() {
        let (peer, _) = paired_peer("paired");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub-token");
        std::fs::write(&path, "  secret-token-value\n\n").unwrap();
        let path_str = path.to_str().unwrap();

        let args = parse_hub(&["--token-file", path_str]).unwrap();
        let resolved = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_TOKEN" => Some("env-token-value".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect("resolve token file");
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("secret-token-value".to_string())
        );
        assert_eq!(resolved.bearer_token_source, Some(BearerTokenSource::File));
        assert!(resolved.generated_token.is_none());
        let summary = auth_summary(&resolved.config.http_auth, resolved.bearer_token_source);
        assert_eq!(summary, "bearer (token from --token-file)");
        assert!(!summary.contains("secret-token-value"), "{summary}");
        assert!(!summary.contains("env-token-value"), "{summary}");
        assert!(bearer_token_warning(resolved.bearer_token_source).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn hub_cli_warns_on_permissive_token_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let (peer, _) = paired_peer("paired");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub-token");
        std::fs::write(&path, "secret-token-value\n").unwrap();
        let path_str = path.to_str().unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let args = parse_hub(&["--token-file", path_str]).unwrap();
        let resolved = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect("resolve permissive token file");
        let warning = resolved
            .token_file_warning
            .expect("permissive token file must warn");
        assert!(warning.contains(path_str), "{warning}");
        assert!(warning.contains("0644"), "{warning}");
        assert!(warning.contains("0600"), "{warning}");
        assert!(!warning.contains("secret-token-value"), "{warning}");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let args = parse_hub(&["--token-file", path_str]).unwrap();
        let resolved = resolve_hub_options(&args, |_| None, &[peer]).expect("resolve 0600 file");
        assert!(
            resolved.token_file_warning.is_none(),
            "0600 token file must not warn: {:?}",
            resolved.token_file_warning
        );
    }

    #[test]
    fn hub_cli_rejects_bad_token_files_and_empty_or_whitespace_tokens() {
        let (peer, _) = paired_peer("paired");
        let dir = tempfile::tempdir().unwrap();

        let args = parse_hub(&["--token-file", ""]).unwrap();
        let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect_err("empty --token-file path must be rejected");
        assert_eq!(err.to_string(), "--token-file must not be empty");

        let args = parse_hub(&["--token-file", "   "]).unwrap();
        let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect_err("whitespace --token-file path must be rejected");
        assert_eq!(err.to_string(), "--token-file must not be empty");

        let missing = dir.path().join("missing-token");
        let missing_str = missing.to_str().unwrap();
        let args = parse_hub(&["--token-file", missing_str]).unwrap();
        let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect_err("missing token file must be rejected");
        let message = err.to_string();
        assert!(message.contains("reading --token-file"), "{message}");
        assert!(message.contains("missing-token"), "{message}");

        for (name, contents, needle) in [
            ("empty", "", "is empty"),
            ("whitespace", " \n\t\n", "is empty"),
            (
                "internal whitespace",
                "token value\n",
                "must contain a single token with no whitespace or control characters",
            ),
            (
                "internal newline",
                "token\nvalue",
                "must contain a single token with no whitespace or control characters",
            ),
            (
                "control",
                "token\u{0007}value",
                "must contain a single token with no whitespace or control characters",
            ),
        ] {
            let path = dir.path().join(format!("token-{name}"));
            std::fs::write(&path, contents).unwrap();
            let path_str = path.to_str().unwrap();
            let args = parse_hub(&["--token-file", path_str]).unwrap();
            let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
                .expect_err("bad token file must be rejected");
            let message = err.to_string();
            assert!(message.contains("--token-file"), "{name}: {message}");
            assert!(
                message.contains(&format!("token-{name}")),
                "{name}: {message}"
            );
            assert!(message.contains(needle), "{name}: {message}");
        }

        for (raw, expected) in [
            ("   ", "--token must not be empty"),
            (
                "tok en",
                "--token must not contain whitespace or control characters",
            ),
            (
                "tok\nen",
                "--token must not contain whitespace or control characters",
            ),
            (
                "tok\u{0001}en",
                "--token must not contain whitespace or control characters",
            ),
        ] {
            let args = parse_hub(&["--token", raw]).unwrap();
            let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
                .expect_err("bad --token must be rejected");
            assert_eq!(err.to_string(), expected, "{raw:?}");
        }

        let args = parse_hub(&[]).unwrap();
        let err = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_TOKEN" => Some("env token".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect_err("whitespace HRDR_HUB_TOKEN must be rejected");
        assert_eq!(
            err.to_string(),
            "HRDR_HUB_TOKEN must not contain whitespace or control characters"
        );
    }

    #[test]
    fn hub_cli_token_precedence_file_beats_env_env_beats_generated() {
        let (peer, _) = paired_peer("paired");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub-token");
        std::fs::write(&path, "file-token\n").unwrap();
        let path_str = path.to_str().unwrap();

        // --token-file wins over HRDR_HUB_TOKEN.
        let args = parse_hub(&["--token-file", path_str]).unwrap();
        let resolved = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_TOKEN" => Some("env-token".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .unwrap();
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("file-token".to_string())
        );
        assert_eq!(resolved.bearer_token_source, Some(BearerTokenSource::File));

        // HRDR_HUB_TOKEN wins over generating a token.
        let args = parse_hub(&[]).unwrap();
        let resolved = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_TOKEN" => Some("  env-token  ".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .unwrap();
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("env-token".to_string())
        );
        assert_eq!(resolved.bearer_token_source, Some(BearerTokenSource::Env));
        assert!(resolved.generated_token.is_none());
        assert_eq!(
            auth_summary(&resolved.config.http_auth, resolved.bearer_token_source),
            "bearer (token from $HRDR_HUB_TOKEN)"
        );

        // Empty HRDR_HUB_TOKEN is unset and generates a token.
        let args = parse_hub(&[]).unwrap();
        let resolved = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_TOKEN" => Some("   ".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .unwrap();
        assert_eq!(
            resolved.bearer_token_source,
            Some(BearerTokenSource::Generated)
        );
        let generated = resolved.generated_token.expect("generated token");
        assert_eq!(generated.len(), 64);
        assert_eq!(resolved.config.http_auth, HubHttpAuth::Bearer(generated));
        assert_eq!(
            auth_summary(&resolved.config.http_auth, resolved.bearer_token_source),
            "bearer (generated for this run)"
        );
    }

    #[test]
    fn hub_cli_token_conflicts_with_token_file_and_tailscale_auth() {
        let err = parse_hub(&["--token", "a", "--token-file", "/tmp/token"])
            .expect_err("--token and --token-file must conflict");
        let message = err.to_string();
        assert!(message.contains("--token-file"), "{message}");
        assert!(message.contains("--token"), "{message}");

        let err = parse_hub(&["--token-file", "/tmp/token", "--token", "a"])
            .expect_err("--token-file and --token must conflict in reverse order");
        let message = err.to_string();
        assert!(message.contains("--token-file"), "{message}");
        assert!(message.contains("--token"), "{message}");

        let err = parse_hub(&[
            "--token",
            "a",
            "--tailscale-auth",
            "--tailscale-user",
            "alice@example.com",
        ])
        .expect_err("--token and --tailscale-auth must conflict");
        let message = err.to_string();
        assert!(message.contains("--token"), "{message}");
        assert!(message.contains("--tailscale-auth"), "{message}");

        let err = parse_hub(&[
            "--tailscale-auth",
            "--tailscale-user",
            "alice@example.com",
            "--token",
            "a",
        ])
        .expect_err("--tailscale-auth and --token must conflict in reverse order");
        let message = err.to_string();
        assert!(message.contains("--token"), "{message}");
        assert!(message.contains("--tailscale-auth"), "{message}");

        let err = parse_hub(&[
            "--token-file",
            "/tmp/token",
            "--tailscale-auth",
            "--tailscale-user",
            "alice@example.com",
        ])
        .expect_err("--token-file and --tailscale-auth must conflict");
        let message = err.to_string();
        assert!(message.contains("--token-file"), "{message}");
        assert!(message.contains("--tailscale-auth"), "{message}");

        let err = parse_hub(&[
            "--tailscale-auth",
            "--tailscale-user",
            "alice@example.com",
            "--token-file",
            "/tmp/token",
        ])
        .expect_err("--tailscale-auth and --token-file must conflict in reverse order");
        let message = err.to_string();
        assert!(message.contains("--token-file"), "{message}");
        assert!(message.contains("--tailscale-auth"), "{message}");
    }

    #[test]
    fn hub_cli_token_flag_trims_warns_and_keeps_value_out_of_summary() {
        let (peer, _) = paired_peer("paired");
        let args = parse_hub(&["--token", "  cli-secret-token  "]).unwrap();
        let resolved = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect("resolve --token");
        assert_eq!(
            resolved.config.http_auth,
            HubHttpAuth::Bearer("cli-secret-token".to_string())
        );
        assert_eq!(resolved.bearer_token_source, Some(BearerTokenSource::Cli));
        assert!(resolved.generated_token.is_none());
        assert_eq!(
            bearer_token_warning(resolved.bearer_token_source),
            Some(
                "WARNING: --token exposes the bearer token in process listings and shell history; prefer --token-file <PATH> or HRDR_HUB_TOKEN."
            )
        );
        let summary = auth_summary(&resolved.config.http_auth, resolved.bearer_token_source);
        assert_eq!(summary, "bearer (token from --token)");
        assert!(!summary.contains("cli-secret-token"), "{summary}");
    }

    #[test]
    fn hub_cli_resolves_state_dir_from_flag_env_config_and_default() {
        let (peer, _) = paired_peer("paired");
        let args = parse_hub(&[]).expect("parse bare hub");

        // A state dir must be absolute, and Windows wants a drive for that.
        let root = if cfg!(windows) { "C:" } else { "" };
        let flag_dir = format!("{root}/var/lib/hrdr-hub");
        let env_dir = format!("{root}/srv/env-state");
        let config_dir = format!("{root}/srv/config-state");

        // Flag over environment over `[hub] state_dir`.
        let flag_args = parse_hub(&["--state-dir", &flag_dir]).expect("parse state dir");
        let resolved = super::resolve_hub_options(
            &flag_args,
            |k| match k {
                "HRDR_HUB_STATE_DIR" => Some(env_dir.clone()),
                _ => None,
            },
            std::slice::from_ref(&peer),
            &hub_config_with_server_addrs(),
        )
        .expect("resolve flag state dir");
        assert_eq!(resolved.config.state_dir, Some(PathBuf::from(&flag_dir)));

        let resolved = super::resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_STATE_DIR" => Some(format!("  {env_dir}  ")),
                _ => None,
            },
            std::slice::from_ref(&peer),
            &hub_config_with_server_addrs(),
        )
        .expect("resolve env state dir");
        assert_eq!(resolved.config.state_dir, Some(PathBuf::from(&env_dir)));

        let config = HubConfig {
            state_dir: Some(PathBuf::from(&config_dir)),
            ..hub_config_with_server_addrs()
        };
        let resolved =
            super::resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer), &config)
                .expect("resolve config state dir");
        assert_eq!(resolved.config.state_dir, Some(PathBuf::from(&config_dir)));

        // Nothing configured: the XDG data dir the local hrdr uses.
        let resolved = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect("resolve default state dir");
        assert_eq!(resolved.config.state_dir, Some(default_hub_state_dir()));
        assert!(
            resolved
                .config
                .state_dir
                .as_deref()
                .is_some_and(Path::is_absolute),
            "the default state dir must be absolute"
        );
    }

    #[test]
    fn hub_cli_refuses_an_empty_or_relative_state_dir() {
        let (peer, _) = paired_peer("paired");

        let args = parse_hub(&["--state-dir", "   "]).expect("parse blank state dir");
        let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect_err("an empty --state-dir is refused");
        assert!(err.to_string().contains("--state-dir"), "{err}");

        let args = parse_hub(&["--state-dir", "hub-state"]).expect("parse relative state dir");
        let err = resolve_hub_options(&args, |_| None, std::slice::from_ref(&peer))
            .expect_err("a relative --state-dir is refused");
        assert!(err.to_string().contains("absolute path"), "{err}");

        let args = parse_hub(&[]).expect("parse bare hub");
        let err = resolve_hub_options(
            &args,
            |k| match k {
                "HRDR_HUB_STATE_DIR" => Some("state/in/home".to_string()),
                _ => None,
            },
            std::slice::from_ref(&peer),
        )
        .expect_err("a relative HRDR_HUB_STATE_DIR is refused");
        assert!(err.to_string().contains("HRDR_HUB_STATE_DIR"), "{err}");
        assert!(err.to_string().contains("absolute path"), "{err}");
    }

    #[tokio::test]
    async fn startup_summary_prints_the_state_dir_when_given() {
        let config = HubServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            HubHttpAuth::Bearer("configured-token".to_string()),
        );
        let auth = auth_summary(&config.http_auth, Some(BearerTokenSource::Cli));
        let handle = HubServer::start(InstallKey::generate(), config)
            .await
            .expect("start hub");
        let (client_addr, _) = advertised_hub_addr(None, handle.node_addr());
        let state_dir = Path::new("/var/lib/hrdr-hub");
        let summary =
            format_startup_summary(&handle, &client_addr, &auth, 1, None, Some(state_dir));
        assert!(
            summary.contains("  state dir:       /var/lib/hrdr-hub\n"),
            "{summary}"
        );
        let without = format_startup_summary(&handle, &client_addr, &auth, 1, None, None);
        assert!(!without.contains("state dir:"), "{without}");
    }

    #[test]
    fn hub_cli_stamps_the_build_version_on_hub_config() {
        let (peer, _) = paired_peer("paired");
        let args = parse_hub(&[]).expect("parse bare hub");
        let resolved = resolve_hub_options(&args, |_| None, &[peer]).expect("resolve options");
        let expected = format!(
            "{}+{}",
            env!("CARGO_PKG_VERSION"),
            env!("HRDR_BUILD_COMMIT")
        );
        assert_eq!(resolved.config.build_version.as_str(), expected);
        assert!(
            resolved
                .config
                .build_version
                .as_str()
                .starts_with(&format!("{}+", env!("CARGO_PKG_VERSION"))),
            "{}",
            resolved.config.build_version
        );
    }

    #[tokio::test]
    async fn startup_summary_prints_exact_hub_block_and_unspecified_bind_placeholder() {
        let mut config = HubServerConfig::new(
            "0.0.0.0:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            HubHttpAuth::Bearer("configured-secret-token".to_string()),
        );
        config.allowed_node_fingerprints.insert(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        );
        let auth = auth_summary(&config.http_auth, Some(BearerTokenSource::Cli));
        let handle = HubServer::start(InstallKey::generate(), config)
            .await
            .expect("start hub");
        let bind = handle.node_addr();
        let (client_addr, warning) = advertised_hub_addr(None, bind);
        let placeholder = format!("<hub-host-or-ip>:{}", bind.port());
        assert_eq!(client_addr, placeholder);
        let warning = warning.expect("unspecified bind must warn");
        assert!(warning.contains(&bind.to_string()), "{warning}");
        assert!(
            warning.contains("--advertise-addr <HOST[:PORT]>"),
            "{warning}"
        );
        assert!(warning.contains("HRDR_HUB_ADVERTISE_ADDR"), "{warning}");
        assert!(warning.contains("Tailscale MagicDNS"), "{warning}");

        let summary = format_startup_summary(&handle, &client_addr, &auth, 1, None, None);
        let http = handle.http_addr();
        let hub_block = format!(
            "[hub]\naddr = \"{placeholder}\"\npublic_key = \"{}\"\nnoise_public_key = \"{}\"\nfingerprint = \"{}\"",
            handle.hub_public_key_b64(),
            handle.hub_noise_public_key_b64(),
            handle.hub_fingerprint(),
        );
        let expected = format!(
            "hrdr hub listening:\n  node (Noise IK): {bind}\n  http/sse API:    http://{http}\n  advertise addr:  {placeholder}\n  http auth:       {auth}\n  allowed nodes:   1 pinned key(s)\n\nAdd this to ~/.config/hrdr/config.toml on each hrdr node:\n{hub_block}"
        );
        assert_eq!(summary, expected);
        assert!(summary.ends_with(&hub_block));
        assert!(summary.contains(&format!("addr = \"{placeholder}\"")));
        assert!(summary.contains(&format!("public_key = \"{}\"", handle.hub_public_key_b64())));
        assert!(summary.contains(&format!(
            "noise_public_key = \"{}\"",
            handle.hub_noise_public_key_b64()
        )));
        assert!(summary.contains(&format!("fingerprint = \"{}\"", handle.hub_fingerprint())));
        assert!(summary.contains("allowed nodes:   1 pinned key(s)"));
        assert!(!summary.contains("configured-secret-token"), "{summary}");
    }

    #[tokio::test]
    async fn startup_summary_prints_generated_token_only_when_given() {
        let config = HubServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            HubHttpAuth::Bearer("generated-secret-token".to_string()),
        );
        let auth = auth_summary(&config.http_auth, Some(BearerTokenSource::Generated));
        let handle = HubServer::start(InstallKey::generate(), config)
            .await
            .expect("start hub");
        assert_eq!(auth, "bearer (generated for this run)");
        let (client_addr, warning) = advertised_hub_addr(None, handle.node_addr());
        assert_eq!(client_addr, handle.node_addr().to_string());
        assert!(
            warning.is_some(),
            "loopback bind must note local-only reachability"
        );

        let without_token = format_startup_summary(&handle, &client_addr, &auth, 1, None, None);
        assert!(!without_token.contains("generated-secret-token"));
        assert!(!without_token.contains("bearer token:"));

        let with_token = format_startup_summary(
            &handle,
            &client_addr,
            &auth,
            1,
            Some("generated-secret-token"),
            None,
        );
        assert!(with_token.contains(
            "  bearer token:    generated-secret-token\n                   (shown once; set HRDR_HUB_TOKEN or pass --token-file to keep it across restarts)\n"
        ));
    }

    #[tokio::test]
    async fn startup_summary_wires_host_only_advertise_to_bound_port() {
        let config = HubServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            HubHttpAuth::Bearer("configured-token".to_string()),
        );
        let auth = auth_summary(&config.http_auth, Some(BearerTokenSource::Cli));
        let handle = HubServer::start(InstallKey::generate(), config)
            .await
            .expect("start hub");
        let bind = handle.node_addr();
        assert_ne!(bind.port(), 0, "listener must bind a real ephemeral port");
        let advertise = AdvertiseAddr {
            host: "hub.tailnet.ts.net".to_string(),
            port: None,
        };
        let (client_addr, warning) = advertised_hub_addr(Some(&advertise), bind);
        assert!(warning.is_none());
        let expected_addr = format!("hub.tailnet.ts.net:{}", bind.port());
        assert_eq!(client_addr, expected_addr);

        let summary = format_startup_summary(&handle, &client_addr, &auth, 1, None, None);
        assert!(
            summary.contains(&format!("  advertise addr:  {expected_addr}\n")),
            "{summary}"
        );
        assert!(
            summary.contains(&format!("[hub]\naddr = \"{expected_addr}\"\n")),
            "{summary}"
        );
        assert!(
            summary.contains(&format!("  node (Noise IK): {bind}\n")),
            "{summary}"
        );
    }
}
