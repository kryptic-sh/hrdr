//! The types of `config.toml`'s structured tables: hub, sub-agents, guardrails,
//! hooks, language servers, tool output and MCP servers.

use super::*;

/// Remote-control hub configuration (`[hub]` in `config.toml`; opt-in).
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
}

pub(super) fn is_valid_sha256_fingerprint(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

impl HubConfig {
    /// Validate any populated `[hub]` fields, returning human-readable errors.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let any_set = self.addr.is_some()
            || self.public_key.is_some()
            || self.noise_public_key.is_some()
            || self.fingerprint.is_some()
            || self.auto_connect;
        if !any_set {
            return errors;
        }
        if self.addr.is_none() {
            errors.push("hub.addr is required when [hub] is configured".to_string());
        }
        if self.public_key.is_none() {
            errors.push("hub.public_key is required when [hub] is configured".to_string());
        }
        if self.noise_public_key.is_none() {
            errors.push("hub.noise_public_key is required when [hub] is configured".to_string());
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
    /// sandbox (`SandboxMode::Read` grants no writable root at all), not the absence
    /// of a shell. Without one, an `explore` or `review` agent could not run the
    /// thing reviewing a change is mostly made of: `git log`, `git diff`, a linter,
    /// a test. Ignored when `tools` is set explicitly.
    ///
    /// `None` means "not specified by this profile" — distinct from `Some(false)` —
    /// so overlaying a profile onto a built-in (e.g. pinning `review`'s model)
    /// doesn't silently clear a built-in's `read_only = true`. Use
    /// [`is_read_only`](Self::is_read_only) to read the effective value.
    #[serde(default)]
    pub read_only: Option<bool>,
    /// Filesystem confinement this agent runs under.
    ///
    /// **A declared mode beats the session's config and environment**, because
    /// an agent that exists to be contained must not be uncontained by a
    /// session setting. A declared mode also beats a command-line sandbox flag
    /// only when it is at least as confined: between a flag (`--sandbox X`,
    /// `--no-sandbox`, `--yolo`) and a declared mode, the more confined one
    /// wins (`jail`, `read`, `write`, `none` from most to least), so a profile
    /// cannot loosen what the user typed on the command line. Without a flag the
    /// declaration stands, as before; an untrusted directory's forced jail still
    /// comes last. Delegated sub-agents have no command-line flags, so a
    /// declared mode keeps winning over the session there.
    ///
    /// `jail` and `read` need a read-only agent: a profile declaring one without
    /// `read_only: true` floors at `write`, and the notice names the mode in
    /// effect. Not "strictest of both" or "loosest of both": a write-capable
    /// agent cannot run under `jail` or `read` (the write floor in
    /// [`effective_sandbox`] exists for good reason), and a session flag must
    /// not undo containment an agent was spawned for — `--agent prisoner` keeps
    /// its declared `jail`, and the override is announced with a notice naming
    /// both modes.
    ///
    /// Therefore: **declare a mode only when containment is part of the agent's
    /// identity.** `prisoner` declares `jail`. `coder`, `explore`, `review`, `plan`
    /// and `general` declare nothing and keep deriving, so `--yolo` still means yolo
    /// for them.
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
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
    /// The effective read-only-ness: unset (`None`) means not restricted.
    pub fn is_read_only(&self) -> bool {
        self.read_only.unwrap_or(false)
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
