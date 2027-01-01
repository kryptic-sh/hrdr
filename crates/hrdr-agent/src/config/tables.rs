//! The types of `config.toml`'s structured tables: hub, sub-agents, guardrails,
//! hooks, language servers, tool output and MCP servers.

use super::*;

/// Remote-control hub configuration (`[hub]` in `config.toml`; opt-in).
///
/// One table serves both sides: a node reads the client keys (`addr`,
/// `public_key`, `noise_public_key`, `fingerprint`, `auto_connect`) and
/// `hrdr hub` reads the serving keys (`node_listen_addr`, `http_listen_addr`,
/// `advertise_addr`, `token_file`, `state_dir` and the auth switches). There is
/// deliberately no token key: a bearer token is a secret and stays in
/// `$HRDR_HUB_TOKEN` or a token file named by `token_file`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubConfig {
    /// Hub Noise IK TCP address (`host:port`, e.g. `hub.tailnet.ts.net:9877`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    /// Base64-encoded 32-byte Ed25519 install public key of the hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    /// Base64-encoded 32-byte X25519 Noise static public key of the hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noise_public_key: Option<String>,
    /// Optional pinned SHA-256 fingerprint (`sha256:<hex>`) of the hub's
    /// Ed25519 install public key. Derived from `public_key` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// Connect to the hub automatically on startup (`--remote-control` /
    /// `$HRDR_REMOTE_CONTROL`). Default: `false`.
    #[serde(default)]
    pub auto_connect: bool,
    /// `hrdr hub`: TCP address for inbound Noise IK node connections
    /// (`--node-listen-addr` / `$HRDR_HUB_LISTEN_ADDR`; default
    /// `127.0.0.1:45850`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_listen_addr: Option<String>,
    /// `hrdr hub`: TCP address for the HTTP/1.1 + SSE client API
    /// (`--http-listen-addr` / `$HRDR_HUB_HTTP_LISTEN_ADDR`; default
    /// `127.0.0.1:45851`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_listen_addr: Option<String>,
    /// `hrdr hub`: advertised `HOST[:PORT]` nodes use to reach the hub
    /// (`--advertise-addr` / `$HRDR_HUB_ADVERTISE_ADDR`). The port defaults to
    /// the bound node listener port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_addr: Option<String>,
    /// `hrdr hub`: path to the file holding the bearer HTTP token
    /// (`--token-file`). The token itself is never a config key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<String>,
    /// `hrdr hub`: durable state directory holding each node's session records
    /// and transcripts (`--state-dir` / `$HRDR_HUB_STATE_DIR`; default
    /// `$XDG_DATA_HOME/hrdr`). Must be an absolute path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    /// `hrdr hub`: serve bearer-authenticated HTTP in cleartext on a
    /// non-loopback `http_listen_addr` (`--allow-insecure-http`). Default:
    /// `false`.
    #[serde(default)]
    pub allow_insecure_http: bool,
    /// `hrdr hub`: authenticate HTTP/SSE clients from Tailscale's
    /// `Tailscale-User-Login` header (`--tailscale-auth`). Default: `false`.
    #[serde(default)]
    pub tailscale_auth: bool,
    /// `hrdr hub`: restrict Tailscale auth to this exact login
    /// (`--tailscale-user`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_user: Option<String>,
    /// `hrdr hub`: accept any non-empty `Tailscale-User-Login`
    /// (`--allow-any-tailscale-user`). Default: `false`.
    #[serde(default)]
    pub allow_any_tailscale_user: bool,
}

pub(super) fn is_valid_sha256_fingerprint(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

impl HubConfig {
    /// Validate any populated `[hub]` fields, returning human-readable errors.
    ///
    /// The client keys are required together as one set; the serving keys
    /// (`node_listen_addr`, `http_listen_addr`, `advertise_addr`, `token_file`,
    /// `state_dir`, `tailscale_user`) are each checked on their own, and a file
    /// that states two contradictory auth settings is refused. Flags and the
    /// environment are merged with these values later, so what the file leaves
    /// out may still arrive from either.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let any_client_set = self.addr.is_some()
            || self.public_key.is_some()
            || self.noise_public_key.is_some()
            || self.fingerprint.is_some()
            || self.auto_connect;
        if any_client_set {
            if self.addr.is_none() {
                errors.push("hub.addr is required when [hub] is configured".to_string());
            }
            if self.public_key.is_none() {
                errors.push("hub.public_key is required when [hub] is configured".to_string());
            }
            if self.noise_public_key.is_none() {
                errors
                    .push("hub.noise_public_key is required when [hub] is configured".to_string());
            }
            if let Some(addr) = &self.addr
                && let Err(reason) = crate::hub::validate_hub_node_addr(addr)
            {
                errors.push(format!("hub.addr = {addr:?} is invalid; {reason}"));
            }
            let decoded_pk = match self.public_key.as_deref() {
                Some(raw) => match crate::messaging::peers::decode_ed25519_public_key(raw) {
                    Ok(bytes) => Some(bytes),
                    Err(err) => {
                        errors.push(format!("hub.{err}"));
                        None
                    }
                },
                None => None,
            };
            if let Some(raw) = self.noise_public_key.as_deref()
                && let Err(err) = crate::messaging::peers::decode_noise_public_key(raw)
            {
                errors.push(format!("hub.{err}"));
            }
            if let Some(fp) = self.fingerprint.as_deref() {
                let trimmed = fp.trim();
                if !is_valid_sha256_fingerprint(trimmed) {
                    errors.push(format!(
                        "hub.fingerprint = {fp:?} is invalid; expected \"sha256:<64 lowercase hex chars>\""
                    ));
                } else if let Some(pk_bytes) = decoded_pk {
                    let actual = crate::messaging::identity::fingerprint_from_bytes(&pk_bytes);
                    if trimmed != actual {
                        errors.push(format!(
                            "hub.fingerprint ({trimmed}) does not match hub.public_key ({actual})"
                        ));
                    }
                }
            }
        }
        for (field, value) in [
            ("node_listen_addr", self.node_listen_addr.as_deref()),
            ("http_listen_addr", self.http_listen_addr.as_deref()),
        ] {
            if let Some(raw) = value
                && raw.parse::<std::net::SocketAddr>().is_err()
            {
                errors.push(format!(
                    "hub.{field} = {raw:?} is invalid; expected a socket address like \"127.0.0.1:45850\" or \"0.0.0.0:45850\""
                ));
            }
        }
        if let Some(raw) = self.advertise_addr.as_deref()
            && let Err(reason) = crate::hub::parse_hub_host_port(raw)
        {
            errors.push(format!("hub.advertise_addr = {raw:?} is invalid; {reason}"));
        }
        if let Some(raw) = self.token_file.as_deref()
            && raw.trim().is_empty()
        {
            errors.push("hub.token_file must not be empty".to_string());
        }
        if let Some(dir) = self.state_dir.as_deref()
            && !dir.is_absolute()
        {
            errors.push(format!(
                "hub.state_dir = {:?} is invalid; expected an absolute path",
                dir.display().to_string()
            ));
        }
        if let Some(raw) = self.tailscale_user.as_deref()
            && raw.trim().is_empty()
        {
            errors.push("hub.tailscale_user must not be empty".to_string());
        }
        if self.tailscale_user.is_some() && !self.tailscale_auth {
            errors.push("hub.tailscale_user requires hub.tailscale_auth = true".to_string());
        }
        if self.allow_any_tailscale_user && !self.tailscale_auth {
            errors.push(
                "hub.allow_any_tailscale_user requires hub.tailscale_auth = true".to_string(),
            );
        }
        if self.allow_any_tailscale_user && self.tailscale_user.is_some() {
            errors
                .push("hub.allow_any_tailscale_user conflicts with hub.tailscale_user".to_string());
        }
        if self.allow_insecure_http && self.tailscale_auth {
            errors.push("hub.allow_insecure_http conflicts with hub.tailscale_auth".to_string());
        }
        if self.token_file.is_some() && self.tailscale_auth {
            errors.push("hub.token_file conflicts with hub.tailscale_auth".to_string());
        }
        errors
    }

    /// Derived or configured SHA-256 fingerprint (`sha256:<hex>`), if available.
    pub fn effective_fingerprint(&self) -> Option<String> {
        if let Some(raw) = self.public_key.as_deref()
            && let Ok(bytes) = crate::messaging::peers::decode_ed25519_public_key(raw)
        {
            return Some(crate::messaging::identity::fingerprint_from_bytes(&bytes));
        }
        self.fingerprint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

/// A named sub-agent profile (`[[subagent]]`): a model the `task` tool can
/// delegate to, so a sub-agent can run on a different model — or a different
/// **provider** — than the main agent (e.g. Opus on Anthropic manages, a model on
/// another provider implements).
#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SubagentProfile {
    /// Name the model refers to (the `task` tool's `agent` argument).
    pub name: String,
    /// The model this sub-agent runs on, as ONE key: a bare id (`kimi-k2`) is that
    /// model on the main agent's provider; a `provider://model`
    /// (`openrouter://deepseek/deepseek-chat`) names the provider too, and the
    /// endpoint, key and headers follow it. Omit (or `model: inherit` in an
    /// `agents/*.md` file) to run on the main agent's identity unchanged.
    ///
    /// There is no separate `provider` key — that pair could always disagree, and a
    /// config still carrying one is refused at startup.
    #[serde(default)]
    pub model: Option<ModelSpec>,
    /// One-line hint shown to the model so it can pick the right sub-agent.
    #[serde(default)]
    pub description: Option<String>,
    /// Persona / operating instructions appended to the sub-agent's system
    /// prompt (its role). Omit to reuse the main agent's prompt unchanged.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Restrict this sub-agent to the read-only tool set — the observing tools
    /// **plus a shell**, since the confinement that makes it read-only is the
    /// sandbox (`SandboxMode::Read` leaves only a private cache/temp root
    /// writable, never the workspace), not the absence of a shell. Without one,
    /// an `explorer` or `reviewer` agent could not run the
    /// thing reviewing a change is mostly made of: `git log`, `git diff`, a linter,
    /// a test. Ignored when `tools` is set explicitly.
    ///
    /// `None` means "not specified by this profile" — distinct from `Some(false)` —
    /// so overlaying a profile onto a built-in (e.g. pinning `reviewer`'s model)
    /// doesn't silently clear a built-in's `read_only = true`. Use
    /// [`is_read_only`](Self::is_read_only) to read the effective value.
    #[serde(default)]
    pub read_only: Option<bool>,
    /// Filesystem confinement this profile asks for; a command-line sandbox flag
    /// or a forced jail may replace it (`docs/sandbox.md`). `jail` also makes
    /// the profile read-only, which outlasts a replaced `jail`: see
    /// [`is_read_only`](Self::is_read_only).
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    /// Marks the built-in `prisoner`, whose `jail` no command-line sandbox flag
    /// replaces. Skipped by serde so that no config can claim the exemption.
    #[serde(skip)]
    pub builtin_only: bool,
    /// Explicit tool allow-list for this sub-agent (overrides `read_only`).
    /// Omit for the full default tool set.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Sampling temperature for this sub-agent. Omit to inherit the main agent's.
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Reasoning effort (`minimal`/`low`/`medium`/`high`) for this sub-agent.
    /// Omit to inherit the main agent's — e.g. `high` for a careful reviewer.
    #[serde(default)]
    pub effort: Option<String>,
    /// Tool-call iteration cap for this sub-agent. Omit to inherit the main
    /// agent's `max_steps` — e.g. a small cap on a quick focused sub-task.
    #[serde(default)]
    pub max_steps: Option<usize>,
    /// Nudge the main agent to **delegate matching work here on its own** (rather
    /// than only when told). The `task` tool lists proactive agents with a
    /// stronger call-to-action so the model reaches for them when a sub-task fits
    /// their `description`. `None` means "not specified" — see
    /// [`is_proactive`](Self::is_proactive) for the effective value.
    #[serde(default)]
    pub proactive: Option<bool>,
}

impl SubagentProfile {
    /// The effective read-only-ness: unset (`None`) means not restricted, and a
    /// profile declaring `jail` is read-only whatever `read_only` says.
    pub fn is_read_only(&self) -> bool {
        self.read_only.unwrap_or(false) || self.sandbox == Some(hrdr_tools::SandboxMode::Jail)
    }
    /// Whether this profile is the built-in `prisoner`, which keeps its `jail`
    /// under every command-line sandbox flag. Requires the `builtin_only`
    /// marker that only `builtin_subagent_profiles` sets AND `sandbox: jail`,
    /// so a config overlay that replaces `sandbox` loses the exemption.
    pub fn keeps_builtin_jail(&self) -> bool {
        self.builtin_only && self.sandbox == Some(SandboxMode::Jail)
    }
    /// The effective proactive-ness: unset (`None`) means opt-in only.
    pub fn is_proactive(&self) -> bool {
        self.proactive.unwrap_or(false)
    }
}

/// One user-defined shell guardrail from a `[[guardrails]]` config entry:
/// commands matching `pattern` (a regex) are rejected with `message`. Applied
/// on top of the built-in rules (`hrdr_tools::default_guardrails`).
#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GuardrailConfig {
    pub pattern: String,
    pub message: String,
}

/// One hook from a `[[hooks]]` config entry.
///
/// Without `event` it is a **post-edit file hook**: after tool `on` (`edit`,
/// `write`, or `*`) successfully mutates a file matching `glob`, run shell
/// command `run` (`{path}` is substituted). Formatters, mostly. Failures
/// surface as warnings in the tool result, never as errors.
///
/// With `event` it is a **lifecycle hook** (`pre_tool`, `post_tool`,
/// `user_prompt`, `turn_end`, `session_start`, `session_end`): `run` receives
/// the event payload as JSON on stdin; for the tool events `on` filters by
/// tool name. Exit 2 blocks the tool call / prompt; for blocking events
/// (`pre_tool`, `user_prompt`), timeouts, spawn failures, and crashes also
/// fail closed and block the action. Non-blocking events warn on failure. No
/// hook of either family runs when the effective sandbox mode is `jail`. See
/// [`hrdr_tools::run_event_hooks`].
#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookConfig {
    /// Lifecycle event name; absent = a post-edit file hook.
    #[serde(default)]
    pub event: Option<String>,
    /// Triggering tool; defaults to `*` (any file-mutating tool, or — for a
    /// lifecycle tool event — any tool).
    #[serde(default = "default_hook_on")]
    pub on: String,
    /// File filter (matched against name and cwd-relative path); absent =
    /// every file. File hooks only.
    #[serde(default)]
    pub glob: Option<String>,
    /// Shell command template; `{path}` becomes the quoted file path (file
    /// hooks), and lifecycle hooks read the JSON payload from stdin.
    pub run: String,
    /// Per-run timeout in seconds (default 30). `0` means the default rather
    /// than "kill it instantly", which is never what anyone means.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// **Removed**, kept only to reject it. Timeouts are seconds now, and serde
    /// ignores unknown fields — so a config still saying `timeout_ms = 120000`
    /// would silently run on the 30-second default instead of the two minutes it
    /// asked for. Fail loudly with the converted value instead.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

pub(crate) fn default_hook_on() -> String {
    "*".to_string()
}

/// Whether post-edit LSP diagnostics run, and how their servers are kept alive
/// (`[lsp] mode`, `$HRDR_LSP_MODE`).
///
/// The policy is one axis — how much a session pays for a language server it is
/// not using — so it is one value rather than an `enabled` flag plus a lazy flag
/// that could disagree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LspMode {
    /// Nothing at all: no registry, no servers, no diagnostics. The shipped
    /// default.
    #[default]
    Off,
    /// Servers start on first use for a language and are stopped after
    /// [`lsp_idle_secs`](AgentConfig::lsp_idle_secs) without a diagnostics
    /// request, restarting on the next edit.
    ///
    /// That restart is the retry path, and it covers a server that degraded: one
    /// the idle sweeper stopped is replaced by a fresh process on the next edit.
    /// [`On`](Self::On) has no sweeper, so its next request retires a degraded
    /// server as failed and it stays that way for the session.
    Auto,
    /// The project's main servers are pre-warmed at session start and stay up
    /// for the whole session.
    On,
}

impl LspMode {
    /// Parse the config/env spelling: `"off"`, `"auto"` or `"on"`, trimmed and
    /// case-insensitive. Anything else is `None`.
    pub fn from_config(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "on" => Some(Self::On),
            _ => None,
        }
    }

    /// The config spelling, round-tripping [`from_config`](Self::from_config).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::On => "on",
        }
    }

    /// Whether diagnostics run at all — i.e. anything but [`Off`](Self::Off).
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// The legacy `[lsp] enabled` / `$HRDR_LSP` toggle as a mode: `true` is
/// [`LspMode::On`], `false` is [`LspMode::Off`]. Sole owner of that mapping, so
/// the file and env paths cannot disagree; there is no legacy spelling for
/// `auto`.
pub(crate) fn legacy_lsp_mode(enabled: bool) -> LspMode {
    if enabled { LspMode::On } else { LspMode::Off }
}

/// The `[lsp]` config table: post-edit diagnostics from language servers.
#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LspFileConfig {
    /// The policy: `"off"`, `"auto"` or `"on"` (see [`LspMode`]).
    pub mode: Option<String>,
    /// The legacy master switch, kept so an existing config keeps working:
    /// `true` means [`LspMode::On`], `false` [`LspMode::Off`]. Setting both it
    /// and `mode` is accepted only when they say the same thing — a
    /// contradiction is refused at load.
    pub enabled: Option<bool>,
    /// Per-edit wait for diagnostics, in seconds (default 2). `0` skips the
    /// wait entirely.
    pub wait_secs: Option<u64>,
    /// How long an `auto`-mode server may sit unused before it is stopped, in
    /// seconds (default [`DEFAULT_LSP_IDLE_SECS`]); `0` never stops one.
    pub idle_secs: Option<u64>,
    /// **Removed**, kept only to reject it — see [`HookConfig::timeout_ms`].
    pub wait_ms: Option<u64>,
    /// Custom servers (`[[lsp.servers]]`), consulted before the built-ins so
    /// they win for their extensions.
    #[serde(default)]
    pub servers: Vec<LspServerEntry>,
}

/// One custom language server from `[[lsp.servers]]`.
#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LspServerEntry {
    /// Executable on PATH.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// File extensions (no dot) routed to it.
    pub extensions: Vec<String>,
    /// Server-specific settings sent as `initializationOptions` in the LSP
    /// `initialize` request — the server's own config object (e.g.
    /// `{ cargo = { targetDir = true } }` for rust-analyzer). Omitted: none.
    #[serde(default)]
    pub initialization_options: Option<serde_json::Value>,
}

/// `[tool_output]` config table: per-tool truncation thresholds. Mirrors
/// opencode's `tool_output`. Output over either limit is truncated and (for
/// `bash`/`grep`) the full text is saved to disk.
#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolOutputConfig {
    /// Max output lines before truncation (default 2000).
    #[serde(default)]
    pub max_lines: Option<usize>,
    /// Max output bytes before truncation (default 51200).
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// One MCP server from a `[[mcp]]` config entry, registered with its tools
/// namespaced `<name>_<tool>`. Three transports: **stdio** (set `command`)
/// spawns `command args…` with `env`; **HTTP** (set `url`) POSTs to a
/// Streamable-HTTP endpoint with `headers` (e.g. auth); **legacy HTTP+SSE**
/// (set `url` and `transport = "sse"`) opens a persistent SSE stream and POSTs
/// to the server-advertised endpoint. Exactly one of `command`/`url` is
/// required. `disabled = true` keeps the entry but skips it.
#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Short name; namespaces the server's tools and labels its errors.
    pub name: String,
    /// stdio transport: executable to spawn (found on `PATH`).
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for the `command` process.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// HTTP transport: the endpoint URL. Streamable-HTTP by default; legacy
    /// two-endpoint HTTP+SSE when `transport = "sse"`.
    #[serde(default)]
    pub url: Option<String>,
    /// HTTP transport selector: `"http"` (Streamable-HTTP, default) or `"sse"`
    /// (legacy HTTP+SSE). Ignored for the stdio transport.
    #[serde(default)]
    pub transport: Option<String>,
    /// Extra HTTP headers sent with every request (e.g. `Authorization`).
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Keep the entry but don't connect.
    #[serde(default)]
    pub disabled: bool,
}

impl McpServerConfig {
    /// Whether this stdio entry would launch hrdr's own MCP server (or the
    /// detached session owner it spawns), which an MCP-started session must
    /// never do recursively.
    pub fn invokes_hrdr_mcp(&self) -> bool {
        if self.url.is_some() {
            return false;
        }
        let Some(command) = self.command.as_deref() else {
            return false;
        };
        let file = command
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(command)
            .to_ascii_lowercase();
        if !matches!(file.as_str(), "hrdr" | "hrdr.exe" | "hrdr.cmd" | "hrdr.bat") {
            return false;
        }
        let positionals = positional_args(&self.args);
        match positionals.as_slice() {
            [first, ..] if *first == "mcp" => true,
            [first, second, ..] if *first == "__session" && *second == "serve" => true,
            _ => false,
        }
    }
}

/// The non-flag arguments after the `hrdr` executable, skipping known
/// global value-taking flags so `hrdr --model x mcp` is still recognised.
/// Arguments after `--` are a startup command for the TUI, never a subcommand.
fn positional_args(args: &[String]) -> Vec<&str> {
    const VALUE_FLAGS: &[&str] = &[
        "--model",
        "--theme",
        "--effort",
        "--subagent-model",
        "--agent",
        "--memory-dir",
        "--auto-compact",
        "--auto-compact-size",
        "--compaction-reserved",
        "--max-readonly-subagents",
        "--max-write-subagents",
        "--sandbox",
        "--sandbox-writable-root",
        "--prompt-cache",
        "--peer-listen-addr",
        "--icons",
        "--glyph-mode",
        "--color",
        "--statusbar",
        "--statusbar-renderer",
        "--statusline-command",
        "--statusline-interval-secs",
        "--todo-ttl",
        "--todo-panel-max-items",
        "--retention-session-compress-after",
        "--retention-session-purge-after",
        "--retention-subagent-compress-after",
        "--retention-subagent-purge-after",
        "--retention-command-purge-after",
        "--retention-sweep-start-after",
        "--retention-sweep-idle-after",
        "--retention-sweep-interval",
        "--retention-purge-named-sessions",
        "--retention-keep-recent",
    ];
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') {
            if !arg.contains('=') && VALUE_FLAGS.contains(&arg) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        out.push(arg);
        index += 1;
    }
    out
}

/// Validate the `[nurture]` defaults table's bounds and shapes: a zero interval
/// or cap would disable the tool or wedge a watch, and an owned repo entry is
/// an `owner/name` slug.
pub(super) fn validate_nurture(nurture: &NurtureConfig) -> Vec<String> {
    let mut errors = Vec::new();
    if nurture.poll_interval_secs == 0 {
        errors.push(
            "nurture.poll_interval_secs = 0 is invalid; it must be at least 1 second".to_string(),
        );
    }
    if nurture.max_targets_per_watch == 0 {
        errors.push(
            "nurture.max_targets_per_watch = 0 is invalid; a watch with no targets polls nothing"
                .to_string(),
        );
    }
    if nurture.max_requests_per_poll < hrdr_tools::MIN_NURTURE_MAX_REQUESTS {
        errors.push(format!(
            "nurture.max_requests_per_poll = {} is invalid; it must be at least {} requests so \
             a PR target, including a fork head commit lookup, can reach its CI status stage",
            nurture.max_requests_per_poll,
            hrdr_tools::MIN_NURTURE_MAX_REQUESTS
        ));
    }
    if nurture.org_repo_cache_refresh_secs == 0 {
        errors.push(
            "nurture.org_repo_cache_refresh_secs = 0 is invalid; it must be at least 1 second"
                .to_string(),
        );
    }
    for repo in &nurture.owned_repos {
        if !crate::nurture::is_repo_name(repo) {
            errors.push(format!(
                "nurture.owned_repos entry {repo:?} is invalid; expected \"owner/name\""
            ));
        }
    }
    errors
}
