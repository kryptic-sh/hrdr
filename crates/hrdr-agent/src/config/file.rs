//! `FileConfig`, the subset of `config.toml` the agent parses, and its per-field
//! checks.

use super::auto_compact_size::de_auto_compact_size;
use super::tables::validate_nurture;
use super::*;

/// Subset of config.toml we parse; all fields are optional.
///
/// The model identity is ONE key — `model = "openrouter://deepseek/deepseek-chat"`
/// — deserialized as a [`ModelSpec`] (a bare id is that model on the provider in
/// effect). There is no top-level `provider = …` selector and no free-floating
/// `base_url = …`: **the endpoint belongs to the provider**, and lives in the
/// `[providers.<name>]` table that defines it (or in a built-in preset). Either
/// would be a second, independent way to say where a request goes, free to
/// disagree with the provider actually in force — and a free-floating endpoint
/// relocated whichever provider was in effect, taking that provider's API key with
/// it.
///
/// Neither has a bespoke "you wrote the old form" message: `deny_unknown_fields`
/// refuses them as the unknown keys they are. hrdr is pre-1.0 and carries no
/// back-compat.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileConfig {
    pub(crate) api_key: Option<String>,
    pub(crate) model: Option<ModelSpec>,
    pub(crate) unix_style_paths: Option<bool>,
    pub(crate) temperature: Option<f32>,
    pub(crate) context_window: Option<u32>,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) top_p: Option<f32>,
    pub(crate) seed: Option<i64>,
    #[serde(default)]
    pub(crate) stop: Vec<String>,
    pub(crate) stream_usage: Option<bool>,
    pub(crate) request_timeout: Option<u64>,
    pub(crate) stream_ttfb_timeout_secs: Option<u64>,
    pub(crate) stream_idle_timeout_secs: Option<u64>,
    pub(crate) goal_nudge_timeout_secs: Option<u64>,
    pub(crate) memory_nudge_timeout_secs: Option<u64>,
    pub(crate) idle_nudge_timeout_secs: Option<u64>,
    pub(crate) retention_session_compress_after: Option<u64>,
    pub(crate) retention_session_purge_after: Option<u64>,
    pub(crate) retention_subagent_compress_after: Option<u64>,
    pub(crate) retention_subagent_purge_after: Option<u64>,
    pub(crate) retention_command_purge_after: Option<u64>,
    pub(crate) retention_sweep_start_after: Option<u64>,
    pub(crate) retention_sweep_idle_after: Option<u64>,
    pub(crate) retention_sweep_interval: Option<u64>,
    pub(crate) retention_purge_named_sessions: Option<bool>,
    pub(crate) retention_keep_recent: Option<usize>,
    pub(crate) prompt_cache_ttl: Option<String>,
    pub(crate) max_cost: Option<f64>,
    pub(crate) allow_unpriced: Option<bool>,
    pub(crate) subagents: Option<bool>,
    pub(crate) memory: Option<bool>,
    pub(crate) session_messaging: Option<bool>,
    pub(crate) peer_listen_addr: Option<String>,
    pub(crate) ask_user: Option<bool>,
    pub(crate) max_ask_options: Option<usize>,
    /// `session_naming = "cwd" | "msg"`; see [`AgentConfig::session_naming`].
    pub(crate) session_naming: Option<String>,
    pub(crate) memory_dir: Option<String>,
    pub(crate) subagent_model: Option<ModelSpec>,
    #[serde(default)]
    pub(crate) subagent: Vec<SubagentProfile>,
    pub(crate) effort: Option<String>,
    #[serde(default, deserialize_with = "de_bool_or_num")]
    pub(crate) auto_compact: Option<bool>,
    pub(crate) compaction_reserved: Option<u32>,
    #[serde(default, deserialize_with = "de_auto_compact_size")]
    pub(crate) auto_compact_size: Option<AutoCompactSize>,
    pub(crate) max_readonly_subagents: Option<usize>,
    pub(crate) max_write_subagents: Option<usize>,
    /// Per-attachment ceiling in base64-encoded bytes; see
    /// [`AgentConfig::max_attachment_bytes`].
    pub(crate) max_attachment_bytes: Option<usize>,
    /// `sandbox = "write" | "read" | "none"`. A misspelling is a hard TOML parse
    /// error (the enum's serde derive), matching the file-values-are-errors rule.
    pub(crate) sandbox: Option<SandboxMode>,
    #[serde(default)]
    pub(crate) sandbox_writable_roots: Vec<String>,
    /// `wrap_tool_results` — mark every tool result as untrusted content.
    /// Unset follows the default (`true`); `false` opts out outside `jail`.
    pub(crate) wrap_tool_results: Option<bool>,
    #[serde(default)]
    pub(crate) providers: HashMap<String, ProviderConfig>,
    #[serde(default)]
    pub(crate) guardrails: Vec<GuardrailConfig>,
    #[serde(default)]
    pub(crate) hooks: Vec<HookConfig>,
    pub(crate) tool_output: Option<ToolOutputConfig>,
    pub(crate) compaction_tail_turns: Option<usize>,
    pub(crate) preserve_recent_tokens: Option<u32>,
    #[serde(default)]
    pub(crate) mcp: Vec<McpServerConfig>,
    pub(crate) mcp_max_cost_total: Option<f64>,
    pub(crate) mcp_max_sessions: Option<usize>,
    pub(crate) mcp_linger_secs: Option<u64>,
    #[serde(default)]
    pub(crate) peers: Vec<PeerConfig>,
    pub(crate) hub: Option<HubConfig>,
    pub(crate) prompt_cache: Option<String>,
    pub(crate) lsp: Option<LspFileConfig>,
    /// `[nurture]` defaults for the `nurture_*` GitHub watch tools.
    pub(crate) nurture: Option<NurtureConfig>,

    // ── The FRONTEND's keys ─────────────────────────────────────────────────
    //
    // One `config.toml`, two readers: the agent parses this struct, and the
    // frontend parses `hrdr_app::UiFileConfig` from the same file. Each has
    // always ignored the other's keys — but `deny_unknown_fields` cannot tell
    // "a key that belongs to the other layer" from "a typo", and turning it on
    // made every display setting a fatal startup error: a config with
    // `statusbar = "truncate"` in it refused to start, naming a list of valid
    // keys that did not include the one the user had written.
    //
    // So they are declared, and ignored. That keeps `deny_unknown_fields`
    // meaning what it says — a key neither layer knows is still refused — and
    // the split stays honest rather than lenient. `hrdr-app` cannot be a
    // dependency here (the dependency runs the other way), so
    // `hrdr_app::config`'s `the_agent_accepts_every_ui_key` test pins the two
    // lists together: add a UI key without adding it here and it fails.
    #[serde(default, rename = "vim")]
    pub(crate) _ui_vim: Option<toml::Value>,
    #[serde(default, rename = "theme")]
    pub(crate) _ui_theme: Option<toml::Value>,
    #[serde(default, rename = "follow_model_theme")]
    pub(crate) _ui_follow_model_theme: Option<toml::Value>,
    /// The `[model_themes]` table is the UI reader's too (the agent only has to
    /// accept it).
    #[serde(default, rename = "model_themes")]
    pub(crate) _ui_model_themes: Option<toml::Value>,
    #[serde(default, rename = "icons")]
    pub(crate) _ui_icons: Option<toml::Value>,
    #[serde(default, rename = "glyph_mode")]
    pub(crate) _ui_glyph_mode: Option<toml::Value>,
    #[serde(default, rename = "color")]
    pub(crate) _ui_color: Option<toml::Value>,
    #[serde(default, rename = "statusbar")]
    pub(crate) _ui_statusbar: Option<toml::Value>,
    #[serde(default, rename = "statusbar_renderer")]
    pub(crate) _ui_statusbar_renderer: Option<toml::Value>,
    /// hrdr's `[hudr]` table is the UI reader's; the agent only has to accept it.
    #[serde(default, rename = "hudr")]
    pub(crate) _ui_hudr: Option<toml::Value>,
    #[serde(default, rename = "statusline_command")]
    pub(crate) _ui_statusline_command: Option<toml::Value>,
    #[serde(default, rename = "statusline_interval_secs")]
    pub(crate) _ui_statusline_interval_secs: Option<toml::Value>,
    #[serde(default, rename = "statusline_padded")]
    pub(crate) _ui_statusline_padded: Option<toml::Value>,
    #[serde(default, rename = "layout")]
    pub(crate) _ui_layout: Option<toml::Value>,
    #[serde(default, rename = "bell")]
    pub(crate) _ui_bell: Option<toml::Value>,
    #[serde(default, rename = "thinking")]
    pub(crate) _ui_thinking: Option<toml::Value>,
    #[serde(default, rename = "auto_resume")]
    pub(crate) _ui_auto_resume: Option<toml::Value>,
    #[serde(default, rename = "todo_ttl")]
    pub(crate) _ui_todo_ttl: Option<toml::Value>,
    #[serde(default, rename = "todo_panel_max_items")]
    pub(crate) _ui_todo_panel_max_items: Option<toml::Value>,
    #[serde(default, rename = "scrollback")]
    pub(crate) _ui_scrollback: Option<toml::Value>,
}

impl FileConfig {
    /// Per-field bounds check on the raw config-file values, accumulating a hard
    /// error for each one that is out of range (see the [module docs](super) for
    /// why file values are errors, not warnings). Values the file does not set
    /// (`None`) and values in range produce nothing.
    ///
    /// Only the *nonsense* boundaries are rejected — a zero that silently
    /// disables a whole subsystem. Documented sentinels (`request_timeout = 0`
    /// disables the connect timeout; `stream_ttfb_timeout_secs = 0` and
    /// `stream_idle_timeout_secs = 0` disable the stream TTFB and idle timers;
    /// `goal_nudge_timeout_secs = 0` disables mid-turn
    /// reminders; `memory_nudge_timeout_secs = 0` disables mid-turn memory
    /// reminders; `idle_nudge_timeout_secs = 0` disables idle-wait nudges; a
    /// zero compaction reserve / preserve budget) are left to
    /// [`AgentConfig::validate_semantics`] or accepted outright.
    pub(crate) fn validate(&self, unix_style_paths: bool) -> Vec<String> {
        let mut errors = Vec::new();
        // A file value is a deliberate statement, so an unknown naming policy is
        // refused rather than silently falling back (which is only the guard for
        // an env value or a value that reached `apply_file` some other way).
        if let Some(naming) = &self.session_naming
            && SessionNaming::from_config(naming).is_none()
        {
            errors.push(format!(
                "session_naming = {naming:?} is invalid; use \"cwd\" or \"msg\""
            ));
        }
        let mut require_min1 = |value: Option<u64>, field: &str, what: &str| {
            if value == Some(0) {
                errors.push(format!(
                    "{field} = 0 is invalid ({what}); it must be at least 1"
                ));
            }
        };
        require_min1(
            self.max_readonly_subagents.map(|v| v as u64),
            "max_readonly_subagents",
            "it would refuse every read-only sub-agent",
        );
        require_min1(
            self.max_write_subagents.map(|v| v as u64),
            "max_write_subagents",
            "it would refuse every write-capable sub-agent",
        );
        require_min1(
            self.max_attachment_bytes.map(|v| v as u64),
            "max_attachment_bytes",
            "it would refuse every attachment",
        );
        if let Some(to) = &self.tool_output {
            require_min1(
                to.max_lines.map(|v| v as u64),
                "tool_output.max_lines",
                "it would truncate all tool output to nothing",
            );
            require_min1(
                to.max_bytes.map(|v| v as u64),
                "tool_output.max_bytes",
                "it would truncate all tool output to nothing",
            );
        }
        require_min1(
            self.context_window.map(|v| v as u64),
            "context_window",
            "the model would have no room to run",
        );
        require_min1(
            self.max_tokens.map(|v| v as u64),
            "max_tokens",
            "the model could emit no output",
        );
        require_min1(
            self.mcp_max_sessions.map(|v| v as u64),
            "mcp_max_sessions",
            "it would refuse every session",
        );
        if let Some(cap) = self.mcp_max_cost_total
            && !crate::valid_max_cost(cap)
        {
            errors.push(format!(
                "mcp_max_cost_total = {cap} is invalid; it must be a finite, non-negative number"
            ));
        }
        if let Some(secs) = self.mcp_linger_secs
            && secs > MAX_MCP_LINGER_SECS
        {
            errors.push(format!(
                "mcp_linger_secs = {secs} is invalid; it must be at most {MAX_MCP_LINGER_SECS} seconds"
            ));
        }
        if let Some(cap) = self.max_cost
            && !crate::valid_max_cost(cap)
        {
            errors.push(format!(
                "max_cost = {cap} is invalid; it must be a finite, non-negative number"
            ));
        }
        // A relative writable root cannot be checked against a canonicalized
        // path, and `~` never expands here — both would silently widen or
        // narrow the sandbox, so they are refused outright.
        for root in &self.sandbox_writable_roots {
            if !std::path::Path::new(root).is_absolute() {
                let root = hrdr_tools::display_path(std::path::Path::new(root), unix_style_paths);
                errors.push(format!(
                    "sandbox_writable_roots entries must be absolute paths: {root:?}"
                ));
            }
        }
        // The millisecond spellings are gone. Serde ignores unknown fields, so
        // leaving them unmentioned would silently run a config that asked for two
        // minutes on the 30-second default — the exact hazard the model-facing
        // `timeout_ms` guard exists for. Name the field and do the division, so the
        // fix is the message.
        let ms_gone = |value: Option<u64>, old: &str, new: &str| -> Option<String> {
            value.map(|ms| {
                format!(
                    "`{old}` is gone — timeouts are seconds now; use `{new} = {}`",
                    (ms / 1000).max(1)
                )
            })
        };
        for hook in &self.hooks {
            errors.extend(ms_gone(hook.timeout_ms, "hooks.timeout_ms", "timeout_secs"));
        }
        if let Some(lsp) = &self.lsp {
            errors.extend(ms_gone(lsp.wait_ms, "lsp.wait_ms", "wait_secs"));
            // The policy is a file value like `session_naming`: an unknown
            // spelling is refused rather than left to fall back.
            let mode = match lsp.mode.as_deref() {
                None => None,
                Some(raw) => match LspMode::from_config(raw) {
                    Some(mode) => Some(mode),
                    None => {
                        errors.push(format!(
                            "lsp.mode = {raw:?} is invalid; use \"off\", \"auto\" or \"on\""
                        ));
                        None
                    }
                },
            };
            // `mode` and the legacy `enabled` are two ways to say the same
            // thing, so a pair that disagrees would silently pick a winner.
            // `enabled` only carries on/off, so it cannot agree with "auto".
            if let (Some(mode), Some(enabled)) = (mode, lsp.enabled)
                && mode != legacy_lsp_mode(enabled)
            {
                errors.push(format!(
                    "lsp.enabled = {enabled} contradicts lsp.mode = {:?}; `enabled` is the \
                     legacy on/off switch, so it agrees only with mode = \"on\" (enabled = true) \
                     or mode = \"off\" (enabled = false) — keep one of the two keys",
                    mode.as_str(),
                ));
            }
        }
        // An absolute proactive-compaction size below the floor would fire
        // almost every round (and leave less room than the verbatim tail keeps).
        // A share has no floor until a window is known, so it is not checked
        // here — it is resolved against the window at run time.
        if let Some(AutoCompactSize::Tokens(tokens)) = self.auto_compact_size {
            let floor = auto_compact_floor(
                self.preserve_recent_tokens
                    .unwrap_or(DEFAULT_PRESERVE_RECENT_TOKENS),
            );
            if tokens < floor {
                errors.push(format!(
                    "auto_compact_size = {tokens} is below the {floor}-token minimum \
                     (preserve_recent_tokens = {}); it must be at least {floor} tokens",
                    self.preserve_recent_tokens
                        .unwrap_or(DEFAULT_PRESERVE_RECENT_TOKENS),
                ));
            }
        }
        if let Some(addr) = &self.peer_listen_addr
            && addr.parse::<std::net::SocketAddr>().is_err()
        {
            errors.push(format!(
                "peer_listen_addr = {addr:?} is invalid; expected a socket address like \"0.0.0.0:9876\" or \"127.0.0.1:9876\""
            ));
        }
        errors.extend(crate::messaging::validate_peers(&self.peers));
        if let Some(hub) = &self.hub {
            errors.extend(hub.validate());
        }
        if let Some(nurture) = &self.nurture {
            errors.extend(validate_nurture(nurture));
        }
        let mut provider_names: Vec<&String> = self.providers.keys().collect();
        provider_names.sort();
        for name in provider_names {
            let p = &self.providers[name];
            if p.is_preset_override(name) {
                for field in p.fields_beyond_preset() {
                    errors.push(format!(
                        "providers.{name}.{field} cannot be set here: an entry without `command` \
                         overrides the built-in `{name}` preset and takes only `billing` and \
                         `auth_methods`; set `command` to replace the preset, or `kind = \"openai\"` \
                         for an HTTP provider under this name"
                    ));
                }
                continue;
            }
            match p.protocol(name) {
                ProviderProtocol::Openai => {
                    if p.base_url.trim().is_empty() {
                        errors.push(format!(
                            "providers.{name}.base_url must be non-empty for kind = \"openai\""
                        ));
                    }
                    if p.command.is_some() {
                        errors.push(format!(
                            "providers.{name}.command is only valid for kind = \"acp\""
                        ));
                    }
                    if !p.args.is_empty() {
                        errors.push(format!(
                            "providers.{name}.args is only valid for kind = \"acp\""
                        ));
                    }
                    if !p.env.is_empty() {
                        errors.push(format!(
                            "providers.{name}.env is only valid for kind = \"acp\""
                        ));
                    }
                    if p.billing.is_some() {
                        errors.push(format!(
                            "providers.{name}.billing is only valid for kind = \"acp\""
                        ));
                    }
                    if p.auth_methods.is_some() {
                        errors.push(format!(
                            "providers.{name}.auth_methods is only valid for kind = \"acp\""
                        ));
                    }
                    if p.rate_limit_requests_per_minute == Some(0) {
                        errors.push(format!(
                            "providers.{name}.rate_limit_requests_per_minute must be at least 1"
                        ));
                    }
                }
                ProviderProtocol::Acp => {
                    match p.command.as_deref() {
                        Some(cmd) if !cmd.trim().is_empty() && !cmd.contains('\0') => {}
                        Some(cmd) if cmd.contains('\0') => {
                            errors.push(format!(
                                "providers.{name}.command must not contain null bytes"
                            ));
                        }
                        _ => {
                            errors.push(format!(
                                "providers.{name}.command must be a non-empty executable name or path for kind = \"acp\""
                            ));
                        }
                    }
                    if !p.base_url.trim().is_empty() {
                        errors.push(format!(
                            "providers.{name}.base_url is not valid for kind = \"acp\""
                        ));
                    }
                    if p.key_env.is_some() {
                        errors.push(format!(
                            "providers.{name}.key_env is not valid for kind = \"acp\" (ACP harnesses handle their own auth)"
                        ));
                    }
                    if p.api_key.is_some() {
                        errors.push(format!(
                            "providers.{name}.api_key is not valid for kind = \"acp\" (ACP harnesses handle their own auth)"
                        ));
                    }
                    if p.api_version.is_some() {
                        errors.push(format!(
                            "providers.{name}.api_version is not valid for kind = \"acp\""
                        ));
                    }
                    if !p.headers.is_empty() {
                        errors.push(format!(
                            "providers.{name}.headers is not valid for kind = \"acp\""
                        ));
                    }
                    for (field, is_set) in [
                        (
                            "max_concurrent_requests",
                            p.max_concurrent_requests.is_some(),
                        ),
                        (
                            "rate_limit_min_spacing_ms",
                            p.rate_limit_min_spacing_ms.is_some(),
                        ),
                        (
                            "rate_limit_requests_per_minute",
                            p.rate_limit_requests_per_minute.is_some(),
                        ),
                    ] {
                        if is_set {
                            errors.push(format!(
                                "providers.{name}.{field} is not valid for kind = \"acp\" (ACP harnesses make their own requests)"
                            ));
                        }
                    }
                }
            }
        }
        errors
    }
}

pub(super) fn diagnostic_path_style(root: &toml::Table) -> bool {
    root.get("unix_style_paths")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true)
}
