use super::*;

/// The model spec `$HRDR_MODEL` names, if it parses — the lenient reader, for
/// callers that only need the value (`named_model_specs`). The warning for a
/// value that does not parse comes from [`AgentConfig::load_diagnosed`], which
/// both `main` and the TUI call before this; starting silently on a different
/// identity than the one the user asked for is the failure this key exists to
/// avoid.
pub fn env_model_spec() -> Option<ModelSpec> {
    env_model_spec_result().ok().flatten()
}

/// `$HRDR_MODEL`, parsed: `Ok(None)` when unset, `Err` with the warning to show
/// when it names a spec hrdr cannot read — including a value that is not UTF-8,
/// which used to read as "unset".
pub(super) fn env_model_spec_result() -> Result<Option<ModelSpec>, String> {
    match std::env::var_os("HRDR_MODEL") {
        None => Ok(None),
        Some(raw) => match raw.to_str() {
            Some(raw) => parse_env_model(Some(raw)),
            None => Err("HRDR_MODEL is not valid UTF-8 — keeping the configured model".to_string()),
        },
    }
}

/// The parse behind [`env_model_spec_result`], pure so it can be tested without
/// touching the process environment.
pub(super) fn parse_env_model(raw: Option<&str>) -> Result<Option<ModelSpec>, String> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    raw.parse()
        .map(Some)
        .map_err(|e| format!("HRDR_MODEL={raw}: {e} — keeping the configured model"))
}

impl AgentConfig {
    /// Layer environment variables over the current config, returning a warning
    /// for each `HRDR_*` value that could not be applied (unparseable or out of
    /// range) — the current value is kept in that case (see the module docs:
    /// env tweaks are warnings, not hard errors). Every knob is one row in
    /// [`ENV_SETTERS`]; adding a new env var means adding a row there, not
    /// another `if let` here. `HRDR_API_KEY` is special-cased (it has a fallback
    /// var) below.
    pub(crate) fn apply_env(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        for (name, set) in ENV_SETTERS {
            if let Ok(v) = std::env::var(name)
                && let Err(reason) = set(self, &v)
            {
                warnings.push(env_warning(name, &v, &reason));
            }
        }
        // HRDR_API_KEY always wins. OPENAI_API_KEY — commonly exported for
        // unrelated tools — is only a last-resort fallback when nothing else
        // set a key; it must not override a config-file key destined for a
        // non-OpenAI endpoint.
        if let Ok(k) = std::env::var("HRDR_API_KEY") {
            self.api_key = Some(k);
        } else if self.api_key.is_none()
            && let Ok(k) = std::env::var("OPENAI_API_KEY")
        {
            self.api_key = Some(k);
        }
        warnings
    }
}

// ── Env-var parsing ─────────────────────────────────────────────────────────

/// Parse a boolean setting from a config/CLI/env string, accepting the common
/// spellings (`1`/`0`, `true`/`false`, `on`/`off`, `yes`/`no`,
/// case-insensitive). Returns `None` for anything unrecognized so callers can
/// leave the current value unchanged.
pub fn parse_env_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => Some(false),
        "1" | "true" | "on" | "yes" => Some(true),
        _ => None,
    }
}

/// Parse a toggle that historically accepted a fraction (`auto_compact = 0.85`)
/// and now reads as a bool: the standard bool spellings, or any number where
/// `> 0` means enabled. Returns `None` for anything unrecognized.
pub fn parse_toggle_or_num(v: &str) -> Option<bool> {
    parse_env_bool(v).or_else(|| v.trim().parse::<f64>().ok().map(|n| n > 0.0))
}

/// Deserialize a config toggle that may be spelled as a bool (`true`) or, for
/// backward compatibility, as the old fractional number (`0.85` → `true`,
/// `0` → `false`). Used for `auto_compact`.
pub(crate) fn de_bool_or_num<'de, D>(d: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum BoolOrNum {
        Bool(bool),
        Num(f64),
    }
    Ok(Option::<BoolOrNum>::deserialize(d)?.map(|v| match v {
        BoolOrNum::Bool(b) => b,
        BoolOrNum::Num(n) => n > 0.0,
    }))
}

/// The standard warning line for an env var that could not be applied: names
/// the var, echoes the value, gives the reason, and states the current value was
/// kept. One owner so every env diagnostic reads the same.
fn env_warning(name: &str, value: &str, reason: &str) -> String {
    format!("${name} = \"{value}\": {reason}; keeping the current value")
}

/// Parse an env value into `T`, mapping a parse failure to a warning reason that
/// names what was expected.
fn env_parse<T: std::str::FromStr>(v: &str, expected: &str) -> Result<T, String> {
    v.trim()
        .parse::<T>()
        .map_err(|_| format!("expected {expected}"))
}

/// Parse a boolean env value, mapping an unrecognized spelling to a warning
/// reason listing the accepted forms.
fn env_bool(v: &str) -> Result<bool, String> {
    parse_env_bool(v)
        .ok_or_else(|| "expected a boolean (true/false, on/off, yes/no, 1/0)".to_string())
}

/// Applies an env var's string value to the config, returning `Err(reason)` when
/// the value was invalid so [`AgentConfig::apply_env`] can warn and keep the
/// current value.
pub(crate) type EnvSetter = fn(&mut AgentConfig, &str) -> Result<(), String>;

/// Env var → setter table used by [`AgentConfig::apply_env`]. Adding a knob is a
/// single row here (non-capturing closures coerce to `fn` pointers). A setter
/// returns `Err(reason)` for an unparseable or out-of-range value; the caller
/// keeps the current value and reports the reason as a warning.
///
/// `$HRDR_MODEL` is deliberately NOT here: it names the one identity, as a
/// [`ModelSpec`] layered against config.toml's `model` (see
/// [`AgentConfig::load_checked`]), rather than a field assigned in isolation.
///
/// Nor is `$HRDR_BASE_URL` — there is no such var. [`AgentConfig::base_url`] is
/// DERIVED from the identity's provider, and an environment variable that could
/// move it would be an endpoint that belongs to nobody.
pub(crate) const ENV_SETTERS: &[(&str, EnvSetter)] = &[
    ("HRDR_AUTO_COMPACT", |c, v| {
        c.auto_compact = parse_toggle_or_num(v)
            .ok_or_else(|| "expected a boolean (or a number, > 0 = on)".to_string())?;
        Ok(())
    }),
    ("HRDR_AUTO_COMPACT_SIZE", |c, v| {
        let size = AutoCompactSize::parse(v)?;
        // A share has no floor until the model's window is known; an absolute
        // count can be checked here, against the verbatim tail it must clear.
        if let AutoCompactSize::Tokens(tokens) = size {
            let floor = auto_compact_floor(c.preserve_recent_tokens);
            if tokens < floor {
                return Err(format!(
                    "resolves to {tokens} tokens, below the {floor}-token minimum \
                     (preserve_recent_tokens = {}); must be at least {floor}",
                    c.preserve_recent_tokens
                ));
            }
        }
        c.auto_compact_size = Some(size);
        Ok(())
    }),
    ("HRDR_MCP_MAX_COST_TOTAL", |c, v| {
        let cap: f64 = env_parse(v, "a finite, non-negative USD amount")?;
        if !crate::valid_max_cost(cap) {
            return Err("must be a finite, non-negative number".to_string());
        }
        c.mcp_max_cost_total = Some(cap);
        Ok(())
    }),
    ("HRDR_MCP_MAX_SESSIONS", |c, v| {
        let n: usize = env_parse(v, "a whole number ≥ 1")?;
        if n == 0 {
            return Err("must be at least 1 (0 would refuse every session)".to_string());
        }
        c.mcp_max_sessions = Some(n);
        Ok(())
    }),
    ("HRDR_MCP_LINGER_SECS", |c, v| {
        let expected = format!("a whole number of seconds (at most {MAX_MCP_LINGER_SECS})");
        let secs: u64 = env_parse(v, &expected)?;
        if secs > MAX_MCP_LINGER_SECS {
            return Err(format!("must be at most {MAX_MCP_LINGER_SECS} seconds"));
        }
        c.mcp_linger_secs = secs;
        Ok(())
    }),
    ("HRDR_MAX_READONLY_SUBAGENTS", |c, v| {
        let n: usize = env_parse(v, "a whole number ≥ 1")?;
        if n == 0 {
            return Err(
                "must be at least 1 (0 would refuse every read-only sub-agent)".to_string(),
            );
        }
        c.max_readonly_subagents = Some(n);
        Ok(())
    }),
    ("HRDR_MAX_WRITE_SUBAGENTS", |c, v| {
        let n: usize = env_parse(v, "a whole number ≥ 1")?;
        if n == 0 {
            return Err(
                "must be at least 1 (0 would refuse every write-capable sub-agent)".to_string(),
            );
        }
        c.max_write_subagents = Some(n);
        Ok(())
    }),
    ("HRDR_MAX_ATTACHMENT_BYTES", |c, v| {
        let n: usize = env_parse(v, "a whole number of base64 bytes ≥ 1")?;
        if n == 0 {
            return Err("must be at least 1 (0 would refuse every attachment)".to_string());
        }
        c.max_attachment_bytes = Some(n);
        Ok(())
    }),
    ("HRDR_COMPACTION_RESERVED", |c, v| {
        c.compaction_reserved = env_parse(v, "a whole number of tokens")?;
        Ok(())
    }),
    ("HRDR_SANDBOX", |c, v| {
        // `SandboxMode::from_str`'s error is already the warning reason.
        c.sandbox = v.parse()?;
        Ok(())
    }),
    ("HRDR_LSP", |c, v| {
        // The legacy toggle: on/off only, no `auto`. `$HRDR_LSP_MODE` is the
        // spelling that carries a mode, and it wins when both are exported
        // (rows apply in order).
        c.lsp = legacy_lsp_mode(env_bool(v)?);
        Ok(())
    }),
    ("HRDR_LSP_MODE", |c, v| {
        c.lsp = LspMode::from_config(v)
            .ok_or_else(|| "expected \"off\", \"auto\" or \"on\"".to_string())?;
        Ok(())
    }),
    ("HRDR_LSP_IDLE_SECS", |c, v| {
        // 0 is the documented "never stop" sentinel — accepted.
        c.lsp_idle_secs = env_parse(v, "a whole number of seconds (0 never stops)")?;
        Ok(())
    }),
    ("HRDR_PROMPT_CACHE", |c, v| {
        c.prompt_cache = Some(v.to_string());
        Ok(())
    }),
    ("HRDR_MAX_TOKENS", |c, v| {
        let n: u32 = env_parse(v, "a whole number ≥ 1")?;
        if n == 0 {
            return Err("must be at least 1 (0 would allow no output)".to_string());
        }
        c.max_tokens = Some(n);
        Ok(())
    }),
    ("HRDR_TOP_P", |c, v| {
        c.top_p = Some(env_parse(v, "a number")?);
        Ok(())
    }),
    ("HRDR_SEED", |c, v| {
        c.seed = Some(env_parse(v, "a whole number")?);
        Ok(())
    }),
    ("HRDR_STREAM_USAGE", |c, v| {
        c.stream_usage = env_bool(v)?;
        Ok(())
    }),
    ("HRDR_RETRY_ATTEMPTS", |c, v| {
        // The one part of the retry policy worth exposing: how long a failing
        // provider is worth waiting for is a property of the operator's
        // patience, not of the code. The *schedule* stays fixed (5s doubling to
        // 60s) — a tunable backoff is how you get a retry storm.
        let n: usize = env_parse(v, "a whole number ≥ 1 (1 disables retrying)")?;
        if n == 0 {
            return Err("must be at least 1 (the first attempt is not a retry)".to_string());
        }
        c.retry.max_attempts = n;
        Ok(())
    }),
    ("HRDR_REQUEST_TIMEOUT", |c, v| {
        // 0 is the documented "disable the connect timeout" sentinel — accepted.
        c.request_timeout = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_STREAM_TTFB_TIMEOUT_SECS", |c, v| {
        // 0 is the documented "disable the TTFB timeout" sentinel — accepted.
        c.stream_ttfb_timeout_secs = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_STREAM_IDLE_TIMEOUT_SECS", |c, v| {
        // 0 is the documented "disable the idle-stream timeout" sentinel — accepted.
        c.stream_idle_timeout_secs = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_GOAL_NUDGE_TIMEOUT_SECS", |c, v| {
        // 0 is the documented "disable mid-turn reminders" sentinel — accepted.
        c.goal_nudge_timeout_secs = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_MEMORY_NUDGE_TIMEOUT_SECS", |c, v| {
        // 0 is the documented "disable mid-turn memory reminders" sentinel — accepted.
        c.memory_nudge_timeout_secs = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_IDLE_NUDGE_TIMEOUT_SECS", |c, v| {
        // 0 is the documented "disable idle nudges" sentinel — accepted.
        c.idle_nudge_timeout_secs = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_SESSION_COMPRESS_AFTER", |c, v| {
        c.retention_session_compress_after =
            Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_SESSION_PURGE_AFTER", |c, v| {
        c.retention_session_purge_after =
            Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_SUBAGENT_COMPRESS_AFTER", |c, v| {
        c.retention_subagent_compress_after =
            Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_SUBAGENT_PURGE_AFTER", |c, v| {
        c.retention_subagent_purge_after =
            Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_COMMAND_PURGE_AFTER", |c, v| {
        c.retention_command_purge_after =
            Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_SWEEP_START_AFTER", |c, v| {
        c.retention_sweep_start_after =
            Some(env_parse(v, "a whole number of seconds (0 = immediate)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_SWEEP_IDLE_AFTER", |c, v| {
        c.retention_sweep_idle_after =
            Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_SWEEP_INTERVAL", |c, v| {
        c.retention_sweep_interval = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_RETENTION_PURGE_NAMED_SESSIONS", |c, v| {
        c.retention_purge_named_sessions = env_bool(v)?;
        Ok(())
    }),
    ("HRDR_RETENTION_KEEP_RECENT", |c, v| {
        c.retention_keep_recent = env_parse(v, "a whole number (0 disables)")?;
        Ok(())
    }),
    ("HRDR_PROMPT_CACHE_TTL", |c, v| {
        c.prompt_cache_ttl = Some(v.to_string());
        Ok(())
    }),
    ("HRDR_SUBAGENT_MODEL", |c, v| {
        c.subagent_model = Some(env_parse(v, "a provider://model or bare model id")?);
        Ok(())
    }),
    ("HRDR_SUBAGENTS", |c, v| {
        c.subagents = env_bool(v)?;
        Ok(())
    }),
    ("HRDR_MEMORY", |c, v| {
        c.memory = env_bool(v)?;
        Ok(())
    }),
    ("HRDR_SESSION_MESSAGING", |c, v| {
        c.session_messaging = env_bool(v)?;
        Ok(())
    }),
    ("HRDR_NURTURE_POLL_INTERVAL_SECS", |c, v| {
        let secs: u64 = env_parse(v, "a whole number of seconds ≥ 1")?;
        if secs == 0 {
            return Err("must be at least 1 second".to_string());
        }
        c.nurture.poll_interval_secs = secs;
        Ok(())
    }),
    ("HRDR_NURTURE_MAX_TARGETS_PER_WATCH", |c, v| {
        let n: usize = env_parse(v, "a whole number ≥ 1")?;
        if n == 0 {
            return Err("must be at least 1 target".to_string());
        }
        c.nurture.max_targets_per_watch = n;
        Ok(())
    }),
    ("HRDR_NURTURE_MAX_REQUESTS_PER_POLL", |c, v| {
        let expected = format!("a whole number ≥ {}", hrdr_tools::MIN_NURTURE_MAX_REQUESTS);
        let n: usize = env_parse(v, &expected)?;
        if n < hrdr_tools::MIN_NURTURE_MAX_REQUESTS {
            return Err(format!(
                "must be at least {} requests",
                hrdr_tools::MIN_NURTURE_MAX_REQUESTS
            ));
        }
        c.nurture.max_requests_per_poll = n;
        Ok(())
    }),
    ("HRDR_NURTURE_ORG_REPO_CACHE_REFRESH_SECS", |c, v| {
        let secs: u64 = env_parse(v, "a whole number of seconds ≥ 1")?;
        if secs == 0 {
            return Err("must be at least 1 second".to_string());
        }
        c.nurture.org_repo_cache_refresh_secs = secs;
        Ok(())
    }),
    ("HRDR_NURTURE_OWNED_REPOS", |c, v| {
        let repos: Vec<String> = v
            .split(',')
            .map(str::trim)
            .filter(|repo| !repo.is_empty())
            .map(str::to_string)
            .collect();
        for repo in &repos {
            if !crate::nurture::is_repo_name(repo) {
                return Err(format!("{repo:?} is not \"owner/name\""));
            }
        }
        c.nurture.owned_repos = repos;
        Ok(())
    }),
    ("HRDR_PEER_LISTEN_ADDR", |c, v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            c.peer_listen_addr = None;
        } else {
            let _: std::net::SocketAddr = env_parse(
                trimmed,
                "a socket address like 0.0.0.0:9876 or 127.0.0.1:9876",
            )?;
            c.peer_listen_addr = Some(trimmed.to_string());
        }
        Ok(())
    }),
    ("HRDR_HUB_ADDR", |c, v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            c.hub.addr = None;
        } else {
            c.hub.addr = Some(crate::hub::validate_hub_node_addr(trimmed)?);
        }
        Ok(())
    }),
    ("HRDR_HUB_PUBLIC_KEY", |c, v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            c.hub.public_key = None;
        } else {
            crate::messaging::peers::decode_ed25519_public_key(trimmed)?;
            c.hub.public_key = Some(trimmed.to_string());
        }
        Ok(())
    }),
    ("HRDR_HUB_NOISE_PUBLIC_KEY", |c, v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            c.hub.noise_public_key = None;
        } else {
            crate::messaging::peers::decode_noise_public_key(trimmed)?;
            c.hub.noise_public_key = Some(trimmed.to_string());
        }
        Ok(())
    }),
    ("HRDR_HUB_FINGERPRINT", |c, v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            c.hub.fingerprint = None;
        } else if !is_valid_sha256_fingerprint(trimmed) {
            return Err("expected \"sha256:<64 lowercase hex chars>\"".to_string());
        } else {
            c.hub.fingerprint = Some(trimmed.to_string());
        }
        Ok(())
    }),
    ("HRDR_REMOTE_CONTROL", |c, v| {
        c.hub.auto_connect = env_bool(v)?;
        Ok(())
    }),
    ("HRDR_ASK_USER", |c, v| {
        c.ask_user = env_bool(v)?;
        Ok(())
    }),
    ("HRDR_MAX_ASK_OPTIONS", |c, v| {
        c.max_ask_options = env_parse(v, "a whole number")?;
        Ok(())
    }),
    ("HRDR_SESSION_NAMING", |c, v| {
        c.session_naming = SessionNaming::from_config(v)
            .ok_or_else(|| "expected \"cwd\" or \"msg\"".to_string())?;
        Ok(())
    }),
    ("HRDR_MEMORY_DIR", |c, v| {
        if !v.trim().is_empty() {
            c.memory_dir = Some(PathBuf::from(v));
        }
        Ok(())
    }),
];

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_config_env_scalars(raw: &str) {
    if let Ok(sz) = AutoCompactSize::parse(raw) {
        assert_eq!(AutoCompactSize::parse(&sz.as_str()), Ok(sz));
        match sz {
            AutoCompactSize::Percent(p) => assert!((1..=100).contains(&p)),
            AutoCompactSize::Tokens(t) => assert!(t >= 1),
        }
        let _ = sz.tokens(Some(128_000));
        let _ = sz.tokens(Some(u32::MAX));
        let _ = sz.tokens(None);
    }
    let _ = parse_env_bool(raw);
    let _ = parse_toggle_or_num(raw);
    let _ = parse_env_model(Some(raw));

    let mut cfg = AgentConfig::default();
    for (_, setter) in ENV_SETTERS {
        let _ = setter(&mut cfg, raw);
    }
}

#[cfg(test)]
mod tests;
