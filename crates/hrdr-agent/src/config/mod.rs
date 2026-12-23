//! Configuration types and loading for `hrdr-agent`.
//!
//! Defines [`AgentConfig`], [`FileConfig`], and all supporting config types
//! (e.g. [`ProviderConfig`], [`ResolvedProvider`]), plus the full config-loading
//! pipeline: built-in defaults, config-file parsing, environment-variable
//! application, and the validation checks that refuse stale config forms.
//!
//! # Validation policy — error vs. warn
//!
//! Config problems are *accumulated* into a [`ConfigDiagnostics`] and surfaced
//! together, so a user fixes everything in one pass rather than one boot at a
//! time. The loader never panics on bad input and never silently substitutes a
//! default for a value the user wrote — every rejected value produces a
//! diagnostic that names the field, the value, and the accepted range.
//!
//! Whether a bad value is a hard **error** (refuse to start) or a **warning**
//! (report, then fall back to the default) turns on *where the user wrote it*:
//!
//! - **Config-file values are hard errors.** A value in `config.toml` is a
//!   deliberate statement of intent; a nonsensical one (a malformed table, a
//!   zero sub-agent cap, a compaction reserve larger than the context window) is
//!   a mistake worth stopping for — as is a key hrdr does not have, which
//!   [`FileConfig`]'s `deny_unknown_fields` refuses outright. These are collected
//!   by [`FileConfig::validate`] (per-field bounds) and
//!   [`AgentConfig::validate_semantics`] (cross-field checks on the merged
//!   result). `main` prints them and exits non-zero.
//! - **Environment-variable values are warnings.** A `HRDR_*` override is an
//!   ad-hoc tweak, often exported for one run or inherited from a shell; a typo
//!   there should not brick a session. An unparseable or out-of-range env value
//!   is reported and the current value is kept. These are collected by
//!   [`AgentConfig::apply_env`].
//!
//! Deliberate exceptions to "zero is nonsense": `request_timeout = 0` is the
//! documented sentinel for *disable the timeout* (see
//! [`AgentConfig::request_timeout`]), `goal_nudge_timeout_secs = 0` disables
//! mid-turn goal reminders (see [`AgentConfig::goal_nudge_timeout_secs`]), and
//! `compaction_reserved = 0` / `preserve_recent_tokens = 0` mean *no buffer /
//! no verbatim tail* — all valid choices, so they are accepted. The semantic
//! check only fires when a reserve exceeds the window it is carved out of.
//!
//! (Typed non-zero fields like `NonZeroUsize` were considered, but the caps and
//! limits are plain `usize`/`u32` threaded through many call sites; converting
//! them would churn far past the silent-failure paths this hardening targets, so
//! validation guards the values instead.)

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::auth::auth_token;
pub use crate::messaging::{PeerConfig, PeerTransport};
use crate::model_ref::{ModelRef, ModelSpec, ProviderName};
use crate::models::model_for_provider;
use crate::oauth::has_oauth_credentials;
use crate::session::SessionNaming;

use hrdr_llm::CacheMode;
use hrdr_llm::{RetryPolicy, is_anthropic_backend, url_host};
use hrdr_tools::{
    DEFAULT_MAX_ASK_OPTIONS, DEFAULT_MAX_OUTPUT, DEFAULT_MAX_OUTPUT_LINES, SandboxMode,
};

// ── Constants ───────────────────────────────────────────────────────────────

/// Expose the `ask` tool to the interactive main agent by default.
pub const DEFAULT_ASK_USER: bool = true;

/// Default cap on concurrently running read-only sub-agents.
///
/// **Two.** They change nothing, so they cannot race each other — but they are
/// not free: every one holds a model context, spends tokens, and lands a report
/// the parent has to read and verify. Five at once was a fan-out the parent
/// could not review carefully, which is the failure that makes a wide read
/// fan-out worse than a narrow one. Raise it deliberately.
pub const DEFAULT_MAX_READONLY_SUBAGENTS: usize = 2;
/// Default cap on concurrently running write-capable sub-agents.
///
/// **One.** Every sub-agent shares the parent's working tree, so two writers are
/// two processes editing the same files with nothing between them — one's
/// formatter run or `git checkout` can undo the other's work mid-flight. The cap
/// is the only mechanism enforcing that; the disjoint-write-set rule in
/// `delegate.md` is a brief-writing convention, and a convention is not a lock.
///
/// Raise it (`max_write_subagents`, `HRDR_MAX_WRITE_SUBAGENTS`, or the CLI flag)
/// when the work genuinely partitions and you want the parallelism — that is the
/// user's call to make, not the model's.
pub const DEFAULT_MAX_WRITE_SUBAGENTS: usize = 1;

/// Turns a completed TODO stays in the agent's list before it ages out.
pub const DEFAULT_TODO_TTL_TURNS: u64 = 5;

/// Seconds between mid-turn goal reminders: how often a long tool-calling turn
/// is prompted to report progress toward the active goal(s).
pub const DEFAULT_GOAL_NUDGE_TIMEOUT_SECS: u64 = 1800;

/// How long an `[lsp] mode = "auto"` language server may sit without a
/// diagnostics request before it is stopped (`idle_secs`, `$HRDR_LSP_IDLE_SECS`).
/// Five minutes: long enough to ride out a pause between two edits in the same
/// language, short enough that a language you moved away from stops paying for
/// itself. `idle_secs = 0` is the documented "never stop" sentinel.
pub const DEFAULT_LSP_IDLE_SECS: u64 = 300;

/// Session-retention defaults (seconds): compress idle sessions after a week,
/// purge eligible sessions after a month (see
/// [`sweep_sessions_with_policy`](crate::sweep_sessions_with_policy)).
pub const DEFAULT_RETENTION_SESSION_COMPRESS_AFTER: u64 = 7 * 24 * 60 * 60;
pub const DEFAULT_RETENTION_SESSION_PURGE_AFTER: u64 = 30 * 24 * 60 * 60;
/// Sub-agent transcript retention defaults (seconds): compress after a day,
/// purge after a week.
pub const DEFAULT_RETENTION_SUBAGENT_COMPRESS_AFTER: u64 = 24 * 60 * 60;
pub const DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER: u64 = 7 * 24 * 60 * 60;
/// Background command retention default (seconds): a finished background `shell`
/// command keeps its registry row so `/background` can still show its output for
/// a week after it settles.
pub const DEFAULT_RETENTION_COMMAND_PURGE_AFTER: u64 = 7 * 24 * 60 * 60;
/// Background retention sweep timing defaults (wall-clock seconds):
/// wait 10 minutes after launch before the first sweep, require 2 minutes
/// without user input to count as idle, and re-check hourly.
pub const DEFAULT_RETENTION_SWEEP_START_AFTER: u64 = 600;
pub const DEFAULT_RETENTION_SWEEP_IDLE_AFTER: u64 = 120;
pub const DEFAULT_RETENTION_SWEEP_INTERVAL_SECS: u64 = 3600;
/// Whether retention purges user-named sessions (`false` keeps them forever,
/// though they may still be compressed).
pub const DEFAULT_RETENTION_PURGE_NAMED_SESSIONS: bool = false;
/// Minimum number of most recently updated sessions kept regardless of age
/// (`0` disables the floor).
pub const DEFAULT_RETENTION_KEEP_RECENT: usize = 10;

/// Auto-compaction on by default. The *trigger point* is set by
/// [`AgentConfig::compaction_reserved`], not by this toggle.
pub const DEFAULT_AUTO_COMPACT: bool = true;

/// Default token buffer reserved below the context window before auto-compaction
/// fires — compaction triggers once usage reaches `context_window − reserved`,
/// leaving room for the next turn's output. Matches pi's `reserveTokens` default.
pub const DEFAULT_COMPACTION_RESERVED: u32 = 16_384;

/// The smallest proactive-compaction threshold hrdr will accept
/// (`auto_compact_size`). Below this a proactive pass has too little room to
/// produce a worthwhile summary — and, on a small window, would fire almost
/// every round.
pub const DEFAULT_AUTO_COMPACT_SIZE_FLOOR: u32 = 16_384;

/// The floor for a configured proactive-compaction size: at least
/// [`DEFAULT_AUTO_COMPACT_SIZE_FLOOR`], and never below the verbatim tail the
/// compaction would have to keep (`preserve_recent_tokens`).
pub fn auto_compact_floor(preserve_recent_tokens: u32) -> u32 {
    DEFAULT_AUTO_COMPACT_SIZE_FLOOR.max(preserve_recent_tokens)
}

/// The identity a config with nothing set runs on: an OpenAI-compatible server
/// the user runs themselves (`http://localhost:8080/v1`), serving whatever model
/// it was started with (`default` — let the endpoint pick).
pub const DEFAULT_MODEL_REF: &str = "local://default";

/// The endpoint a config with nothing set talks to — the `local` provider's, since
/// `local` IS "the OpenAI-compatible server I run".
pub const DEFAULT_BASE_URL: &str = "http://localhost:8080/v1";

/// The model id meaning "whatever this endpoint serves" — not a model name.
/// A remote provider needs a real id; this sentinel is only ever right for a
/// local server that serves one model.
pub const DEFAULT_MODEL: &str = "default";

mod env;
mod persist;
mod providers;
mod sandbox_notice;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use env::ENV_SETTERS;
pub(crate) use env::de_bool_or_num;
#[cfg(feature = "fuzzing")]
pub(crate) use env::fuzz_config_env_scalars;
pub use env::{env_model_spec, parse_env_bool, parse_toggle_or_num};
#[cfg(feature = "fuzzing")]
pub(crate) use persist::fuzz_config_toml;
pub use persist::{
    check_config_compat, config_dir, config_file_errors, config_file_path, named_model_specs,
    persist_setting, read_config_file, remove_setting,
};
pub(crate) use persist::{read_config_doc, write_config_doc};
pub use providers::{
    BUILTIN_PROVIDERS, CHATGPT_CODEX_BASE_URL, CHATGPT_DEFAULT_CONTEXT_WINDOW,
    CHATGPT_DEFAULT_MODEL, CHATGPT_PROVIDER_ALIASES, api_key_env_source, builtin_provider,
    canonical_providers, is_chatgpt_provider_name, is_codex_oauth, is_local_endpoint,
    is_openai_oauth_capable, provider_alias_collision_error, provider_auth_state, public_api_key,
    resolve_api_key, resolve_api_key_or_public, resolve_cache_mode, resolve_provider_in,
};
pub(crate) use providers::{BuiltinUsageFacts, builtin_usage_facts, provider_auth_state_with};
pub(crate) use sandbox_notice::sandbox_notice;

/// Default recent turns kept verbatim through compaction (`tail_turns`).
/// Matches opencode's `DEFAULT_TAIL_TURNS`.
pub const DEFAULT_TAIL_TURNS: usize = 2;
/// Default token budget for the verbatim tail kept through compaction
/// (`preserve_recent_tokens`). Matches opencode's `MAX_PRESERVE_RECENT_TOKENS`.
pub const DEFAULT_PRESERVE_RECENT_TOKENS: u32 = 8_000;

// ── Diagnostics ───────────────────────────────────────────────────────────────

/// Every problem found while loading config, accumulated so the user can fix
/// them all at once instead of one boot at a time.
///
/// See the config module docs for the error-vs-warning policy: `errors` come
/// from config-file values (refuse to start), `warnings` from `HRDR_*` env
/// overrides (report, then keep the current value).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostics {
    /// Config-file problems. Each is a full line naming the field, the offending
    /// value, and the accepted range. A non-empty list should refuse startup.
    pub errors: Vec<String>,
    /// Environment-variable problems. Each names the var and value; the current
    /// value was kept. Reported but non-fatal.
    pub warnings: Vec<String>,
}

impl ConfigDiagnostics {
    /// No errors and no warnings.
    pub fn is_empty(&self) -> bool {
        self.errors.is_empty() && self.warnings.is_empty()
    }

    /// The accumulated errors as one multi-line message, or `None` when there
    /// are none. Suitable for a single `bail!`/`eprintln!` that lists everything.
    pub fn error_message(&self) -> Option<String> {
        if self.errors.is_empty() {
            return None;
        }
        Some(format!(
            "hrdr: invalid configuration:\n  {}",
            self.errors.join("\n  ")
        ))
    }

    /// The accumulated warnings as one multi-line message, or `None` when there
    /// are none.
    pub fn warning_message(&self) -> Option<String> {
        if self.warnings.is_empty() {
            return None;
        }
        Some(format!(
            "hrdr: configuration warnings:\n  {}",
            self.warnings.join("\n  ")
        ))
    }
}

// ── Config structs ──────────────────────────────────────────────────────────

/// A proactive-compaction size (`auto_compact_size`): a share of the model's
/// context window (`"50%"`) or an absolute token count (`100000`).
///
/// Not persisted in a session and not part of [`crate::SessionState`] — it is config,
/// re-parsed on every load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCompactSize {
    /// A percentage of the context window, `1..=100`.
    Percent(u8),
    /// An absolute token count, at least 1.
    Tokens(u32),
}

/// The one error text for a malformed [`AutoCompactSize`], in either accepted
/// form — used by the parser and the config-file deserializer.
const AUTO_COMPACT_SIZE_EXPECTED: &str =
    "auto_compact_size must be a percentage like \"50%\" or a token count like 100000";

impl AutoCompactSize {
    /// Parse the config/env spelling: an integer percentage (`"50%"`) or a
    /// whole token count (`"100000"`), surrounding whitespace trimmed. Floats,
    /// booleans, arrays and the empty string are refused.
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if let Some(percent) = value.strip_suffix('%') {
            let percent: u8 = percent
                .parse()
                .map_err(|_| AUTO_COMPACT_SIZE_EXPECTED.to_string())?;
            if !(1..=100).contains(&percent) {
                return Err(AUTO_COMPACT_SIZE_EXPECTED.to_string());
            }
            return Ok(Self::Percent(percent));
        }
        let tokens: u32 = value
            .parse()
            .map_err(|_| AUTO_COMPACT_SIZE_EXPECTED.to_string())?;
        if tokens == 0 {
            return Err(AUTO_COMPACT_SIZE_EXPECTED.to_string());
        }
        Ok(Self::Tokens(tokens))
    }

    /// The token count this setting means, when it can be resolved: an absolute
    /// count always can; a share needs the model's context window.
    pub fn tokens(self, window: Option<u32>) -> Option<u32> {
        match self {
            Self::Percent(percent) => {
                window.map(|w| ((u64::from(w) * u64::from(percent)) / 100) as u32)
            }
            Self::Tokens(tokens) => Some(tokens),
        }
    }

    /// The config spelling, round-tripping [`parse`](Self::parse).
    pub fn as_str(self) -> String {
        match self {
            Self::Percent(percent) => format!("{percent}%"),
            Self::Tokens(tokens) => tokens.to_string(),
        }
    }
}

/// Deserialize `auto_compact_size` from the file: a string (`"50%"`) or an
/// unsigned integer (`100000`), routed through [`AutoCompactSize::parse`] so a
/// bad value reports the parser's one message. Every other TOML type is refused
/// with that same text.
pub(crate) fn de_auto_compact_size<'de, D>(d: D) -> Result<Option<AutoCompactSize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error as _, Visitor};

    struct SizeVisitor;

    impl<'de> Visitor<'de> for SizeVisitor {
        type Value = AutoCompactSize;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(AUTO_COMPACT_SIZE_EXPECTED)
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            AutoCompactSize::parse(v).map_err(E::custom)
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            AutoCompactSize::parse(&v.to_string()).map_err(E::custom)
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            AutoCompactSize::parse(&v.to_string()).map_err(E::custom)
        }

        // `16384.0` stringifies to "16384", so routing it through the parser
        // would accept a TOML float as a token count. The docs promise floats
        // are refused; refuse them here.
        fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
            Err(E::custom(AUTO_COMPACT_SIZE_EXPECTED))
        }

        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
            AutoCompactSize::parse(&v.to_string()).map_err(E::custom)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, _seq: A) -> Result<Self::Value, A::Error> {
            Err(A::Error::custom(AUTO_COMPACT_SIZE_EXPECTED))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, _map: A) -> Result<Self::Value, A::Error> {
            Err(A::Error::custom(AUTO_COMPACT_SIZE_EXPECTED))
        }
    }

    d.deserialize_any(SizeVisitor).map(Some)
}

/// Launch-time values that outrank a config reload. A CLI flag is an explicit
/// choice for this run, so editing the config file must not silently replace it;
/// only the knobs the runtime config path re-applies are carried here.
#[derive(Debug, Clone, Default)]
pub struct LaunchOverrides {
    pub effort: Option<String>,
    pub auto_compact: Option<bool>,
    pub auto_compact_size: Option<AutoCompactSize>,
    pub compaction_reserved: Option<u32>,
}

impl LaunchOverrides {
    /// Re-layer the launch flags onto a freshly reloaded config.
    pub fn apply(&self, config: &mut AgentConfig) {
        if let Some(effort) = &self.effort {
            config.effort = Some(effort.clone());
        }
        if let Some(on) = self.auto_compact {
            config.auto_compact = on;
        }
        if let Some(size) = self.auto_compact_size {
            config.auto_compact_size = Some(size);
        }
        if let Some(reserved) = self.compaction_reserved {
            config.compaction_reserved = reserved;
        }
    }
}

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

fn is_valid_sha256_fingerprint(s: &str) -> bool {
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

/// The model identity — WHICH model at WHICH provider — is the single
/// [`model`](Self::model) field. `base_url` / `api_key` / `api_version` /
/// `headers` are **derived** from it: they are the cached output of
/// [`crate::resolve`] for that identity, not four independently-authoritative settings.
/// Writing one of them by hand does not change which model is in force; changing
/// the identity re-derives all of them together.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// DERIVED from [`model`](Self::model) (see the struct docs): the endpoint
    /// [`crate::resolve`] produced for its provider — a built-in preset, or the
    /// `[providers.<name>]` table that defines the provider. Nothing outside a
    /// provider definition can set it: there is no `--base-url`, no
    /// `$HRDR_BASE_URL`, and no free-floating `base_url` in config.toml. That is
    /// what makes it impossible for a provider's API key to travel to an endpoint
    /// that is not its own.
    pub base_url: String,
    /// DERIVED from [`model`](Self::model): the credential [`resolve_api_key`]
    /// found for its provider (inline → `key_env` → the `/login` store).
    pub api_key: Option<String>,
    /// The model identity: the provider AND the model id, as ONE value. A
    /// mismatched pair (an OpenRouter model id against the Anthropic endpoint) is
    /// not representable. Defaults to `local://default` — "the OpenAI-compatible
    /// server I run, and whatever model it serves".
    pub model: ModelRef,
    pub cwd: PathBuf,
    /// Windows path-label separators; ignored on Unix. Defaults to `true`.
    pub unix_style_paths: bool,
    pub temperature: Option<f32>,
    /// Safety bound on tool-call iterations per user turn. A long legitimate
    /// run — a backlog sweep, a large migration — can spend hundreds of calls
    /// before one user message is answered; the USD budget and the repeat-loop
    /// nudge are the cost and progress guards, so this default stays high
    /// enough not to truncate real work.
    pub max_steps: usize,
    /// How hard to retry a failing model call: ten attempts over ~6¼ minutes.
    ///
    /// Only the attempt count is exposed, and only through
    /// `$HRDR_RETRY_ATTEMPTS` — the backoff schedule is not a knob, because a
    /// tunable one is how a fleet of agents turns a provider's bad minute into
    /// a retry storm. It is a field rather than a constant so tests (unit and
    /// process-level alike) can drive the real retry loops without sleeping
    /// through minutes of backoff.
    pub retry: RetryPolicy,
    /// Cost budget in USD: the turn loop stops before the next model call once
    /// the session's estimated spend (incl. sub-agents) reaches it. `None` =
    /// unlimited. Estimates come from the models.dev catalog; a capped run
    /// refuses an unpriced model because its ceiling cannot be enforced.
    pub max_cost: Option<f64>,
    /// Opt-in escape hatch for [`max_cost`](Self::max_cost) on an unpriced model
    /// (a local server the catalog can't price). Default `false` keeps the
    /// fail-closed behavior: a capped run refuses an unpriced model. When
    /// `true`, calls on an unpriced model proceed and are simply *not counted*
    /// toward the cap — priced usage still counts and the cap still enforces on
    /// it. Any run that skipped unpriced calls this way reports its cost total
    /// as a floor ("≥ $X"), never a complete-looking figure.
    pub allow_unpriced: bool,
    /// The USER-CONFIGURED context window (`context_window` in config.toml, or a
    /// `[providers.<name>].context_window`), in tokens — for the status bar's
    /// "X of Y" and the auto-compaction trigger.
    ///
    /// An override, and the top of the precedence: it wins over the window derived
    /// from `(endpoint, model)` (see [`crate::ResolvedModel::context_window`]) and over an
    /// endpoint probe. `None` = nothing configured; the agent derives or probes one.
    pub context_window: Option<u32>,
    /// Output-token cap (`max_tokens`). Required by the native Anthropic backend
    /// (`None` uses its 8192 default); on the OpenAI path it's sent only when set.
    pub max_tokens: Option<u32>,
    /// Nucleus-sampling `top_p`, sent only when set.
    pub top_p: Option<f32>,
    /// Determinism `seed`, sent only when set (provider support varies).
    pub seed: Option<i64>,
    /// Stop sequences, sent only when non-empty.
    pub stop: Vec<String>,
    /// Ask for streamed token usage (`stream_options.include_usage`); default
    /// `true`. A few strict/old servers reject it — set `false` to omit.
    pub stream_usage: bool,
    /// Connect + idle-read timeout in seconds for model requests. Defaults to
    /// five minutes; each received stream chunk resets the idle deadline.
    /// Configure `0` to disable the timeout explicitly.
    pub request_timeout: Option<u64>,
    /// Seconds between mid-turn goal reminders (`goal_nudge_timeout_secs`,
    /// `HRDR_GOAL_NUDGE_TIMEOUT_SECS`). While a turn is still running and a goal
    /// is active, the model is reminded of the goal(s) and asked for a
    /// two-sentence progress update once this much wall-clock time has passed
    /// since the turn started or the last reminder. The check runs between
    /// rounds (before each request), so a turn blocked inside one long tool call
    /// is not reminded until that round returns. `None` or `0` disables the
    /// mid-turn reminder; the turn-end goal nudge is unaffected. Default 30
    /// minutes ([`DEFAULT_GOAL_NUDGE_TIMEOUT_SECS`]).
    pub goal_nudge_timeout_secs: Option<u64>,
    /// Session retention: compress a session file whose stored `updated`
    /// timestamp is older than this many seconds (zstd). `None` or `0`
    /// disables compression. Default one week.
    pub retention_session_compress_after: Option<u64>,
    /// Session retention: purge an eligible session whose stored `updated`
    /// timestamp is older than this many seconds. `None` or `0` disables
    /// purging. Default one month.
    pub retention_session_purge_after: Option<u64>,
    /// Sub-agent transcript retention: compress a sub-agent transcript older
    /// than this many seconds. `None` or `0` disables compression. Default one
    /// day.
    pub retention_subagent_compress_after: Option<u64>,
    /// Sub-agent transcript retention: purge a sub-agent transcript older than
    /// this many seconds. `None` or `0` disables purging. Default one week.
    ///
    /// The same setting is the live steer window
    /// ([`subagent_retention_window`](Self::subagent_retention_window)): a finished
    /// delegated run stays addressable, and one more prompt steers it, for this
    /// long after it settles. A small value therefore shortens steering as well as
    /// retention, and `None` or `0` also means **never release the run** — it stays
    /// steerable until the process ends.
    pub retention_subagent_purge_after: Option<u64>,
    /// Background command retention: how long a finished background `shell`
    /// command keeps its registry row so `/background` can still show its
    /// output, in seconds. `None` or `0` disables the purge, so the row stays
    /// until the process ends. Default one week
    /// ([`DEFAULT_RETENTION_COMMAND_PURGE_AFTER`]).
    pub retention_command_purge_after: Option<u64>,
    /// Background retention sweep: wall-clock seconds after launch before the
    /// first sweep (`0` = immediate). Default 600 (10 minutes).
    pub retention_sweep_start_after: Option<u64>,
    /// Background retention sweep: wall-clock seconds without user input to
    /// count as idle (`0` disables idle grace). Default 120 (2 minutes).
    pub retention_sweep_idle_after: Option<u64>,
    /// Background retention sweep: wall-clock seconds between sweep re-checks
    /// (`0` disables the background sweep). Default 3600 (1 hour).
    pub retention_sweep_interval: Option<u64>,
    /// Session retention: whether user-named sessions (`named_by_user == true`)
    /// may be purged when older than `retention_session_purge_after`. Default
    /// `false` (never purge user-named sessions, though they may still be
    /// compressed).
    pub retention_purge_named_sessions: bool,
    /// Session retention: always keep the N most recently updated sessions
    /// across all directories regardless of age (`0` disables the floor).
    /// Protected sessions may still be compressed. Default 10.
    pub retention_keep_recent: usize,
    /// Prompt-cache TTL: `5m` (default) or `1h`. `1h` emits a longer
    /// `cache_control` TTL (Anthropic native + OpenRouter) — cheaper for stable
    /// prompts reused across a longer window. Only meaningful when caching is on.
    pub prompt_cache_ttl: Option<String>,
    /// Reasoning-effort label shown in the status bar (e.g. `low`/`medium`/`high`).
    pub effort: Option<String>,
    /// Whether auto-compaction is enabled. Default [`DEFAULT_AUTO_COMPACT`].
    /// The *trigger point* is set by
    /// [`auto_compact_size`](Self::auto_compact_size) (a configured share or
    /// token count) or, when that is `None`, by
    /// [`compaction_reserved`](Self::compaction_reserved) — this is a plain
    /// on/off toggle. For backward compatibility the config parser still
    /// accepts the old fractional spelling (`auto_compact = 0.85`): any number
    /// `> 0` reads as `true`, `0` as `false`.
    pub auto_compact: bool,
    /// Token buffer reserved below the context window: auto-compaction fires when
    /// usage reaches `context_window − compaction_reserved` (opencode's reserved
    /// model). Default [`DEFAULT_COMPACTION_RESERVED`].
    pub compaction_reserved: u32,
    /// Where proactive compaction fires: a share of the context window (`"50%"`)
    /// or an absolute token count (`100000`). `None` — the default — keeps the
    /// context-full trigger from
    /// [`compaction_reserved`](Self::compaction_reserved). A configured size is
    /// clamped to that trigger, and any value below [`auto_compact_floor`] is
    /// ignored with a notice (compaction then keeps the context-full trigger).
    pub auto_compact_size: Option<AutoCompactSize>,
    /// Most read-only sub-agents that may run at once (`max_readonly_subagents`,
    /// `HRDR_MAX_READONLY_SUBAGENTS`, `--max-readonly-subagents`). A `task` beyond
    /// the cap is refused with a message telling the model to wait.
    pub max_readonly_subagents: usize,
    /// Most write-capable sub-agents that may run at once
    /// (`max_write_subagents`, `HRDR_MAX_WRITE_SUBAGENTS`,
    /// `--max-write-subagents`). Lower than the read-only cap: they share the
    /// main agent's working tree.
    pub max_write_subagents: usize,
    /// Ceiling on ONE attachment (image or PDF), in **base64-encoded** bytes —
    /// the unit every provider states its own limits in, and roughly 4/3 the
    /// size of the file on disk (`max_attachment_bytes`,
    /// `HRDR_MAX_ATTACHMENT_BYTES`).
    ///
    /// `None` — the default — gives each type the cap of the provider hrdr's
    /// dialects are tightest against: 10 MB for an image (Anthropic's per-image
    /// limit), the 32 MB request budget for a PDF (which Anthropic does not cap
    /// separately). Set it for an endpoint with different limits — OpenAI allows
    /// 50 MB per file, a self-hosted server whatever it was built for — and it
    /// then applies to images and PDFs alike, because it is a ceiling the user
    /// stated rather than one hrdr inferred.
    ///
    /// Enforced in `hrdr_llm::media::check_attachments`, the gate every request
    /// passes through. A tiny value is legal and does mean "effectively no
    /// attachments"; `0` is refused, since it reads as a forgotten field rather
    /// than a choice.
    pub max_attachment_bytes: Option<usize>,
    /// User-defined providers from `[providers.<name>]` in config, keyed by name.
    pub providers: HashMap<String, ProviderConfig>,
    /// Extra shell guardrails from `[[guardrails]]` in config, applied on top
    /// of the built-in rules.
    pub guardrails: Vec<GuardrailConfig>,
    /// Post-edit hooks from `[[hooks]]` in config (formatters, mostly).
    pub hooks: Vec<HookConfig>,
    /// Configured remote peers (`[[peers]]` in `config.toml`; off by default).
    pub peers: Vec<PeerConfig>,
    /// Remote-control hub configuration (`[hub]` in `config.toml`; opt-in).
    pub hub: HubConfig,
    /// Optional TCP socket address (`host:port`, e.g. `0.0.0.0:9876` or
    /// `127.0.0.1:9876`) for the opportunistic peer network listener
    /// (`peer_listen_addr`, `$HRDR_PEER_LISTEN_ADDR`, `--peer-listen-addr`).
    /// `None` (default) disables the network listener.
    pub peer_listen_addr: Option<String>,
    /// Post-edit LSP diagnostics (`[lsp] mode`, `$HRDR_LSP_MODE`; default
    /// [`LspMode::Off`]): after a mutating tool writes a file, its language
    /// server (only if installed) checks it and any errors ride back with the
    /// tool result.
    ///
    /// [`LspMode::Auto`] starts a language's server on first use and stops it
    /// once [`lsp_idle_secs`](Self::lsp_idle_secs) pass without a diagnostics
    /// request; [`LspMode::On`] pre-warms the project's main servers at session
    /// start and keeps them up. The legacy `[lsp] enabled = true` /
    /// `$HRDR_LSP=1` spelling is [`LspMode::On`], `false`/`0` is
    /// [`LspMode::Off`] — there is no legacy spelling for `auto`.
    pub lsp: LspMode,
    /// Per-edit diagnostics wait in seconds (`[lsp] wait_secs`; default 2).
    pub lsp_wait_secs: Option<u64>,
    /// Idle window for [`LspMode::Auto`], in seconds (`[lsp] idle_secs`,
    /// `$HRDR_LSP_IDLE_SECS`; default [`DEFAULT_LSP_IDLE_SECS`]). `0` never
    /// stops a server. Ignored by the other modes — see
    /// [`lsp_idle_stop`](Self::lsp_idle_stop).
    pub lsp_idle_secs: u64,
    /// Custom `[[lsp.servers]]`, consulted before the built-in registry.
    pub lsp_servers: Vec<LspServerEntry>,
    /// Per-tool output byte cap before truncation (`[tool_output] max_bytes`).
    /// Larger `bash`/`grep` output is truncated and the full text saved to disk.
    pub tool_max_bytes: usize,
    /// Per-tool output line cap before truncation (`[tool_output] max_lines`),
    /// applied alongside [`tool_max_bytes`](Self::tool_max_bytes).
    pub tool_max_lines: usize,
    /// Recent turns kept verbatim through compaction (`compaction_tail_turns`).
    /// Default [`DEFAULT_TAIL_TURNS`].
    pub compaction_tail_turns: usize,
    /// Token budget for the verbatim tail kept through compaction
    /// (`preserve_recent_tokens`). Default [`DEFAULT_PRESERVE_RECENT_TOKENS`].
    pub preserve_recent_tokens: u32,
    /// MCP servers from `[[mcp]]` config; connected by [`crate::Agent::connect_mcp`].
    pub mcp: Vec<McpServerConfig>,
    /// Prompt-caching mode: `off`, `on` (alias `ephemeral`), or `auto` (default).
    /// `auto` emits `cache_control` breakpoints for remote endpoints and skips
    /// them for a local server (which may reject the content-parts form). `None`
    /// means `auto`. See [`resolve_cache_mode`].
    pub prompt_cache: Option<String>,
    /// DERIVED from [`model`](Self::model): the extra HTTP headers of its provider
    /// (from `[providers.<name>].headers`), sent with every request.
    pub headers: Vec<(String, String)>,
    /// DERIVED from [`model`](Self::model): its provider's Azure OpenAI API version
    /// (see [`ProviderConfig::api_version`]); enables the Azure URL + auth quirks.
    pub api_version: Option<String>,
    /// Expose the `task` tool so the model can delegate self-contained sub-tasks
    /// to a fresh sub-agent. Default `true`; forced `false` inside a sub-agent so
    /// it can't spawn its own (bounding recursion to one level).
    pub subagents: bool,
    /// Expose the memory tools and auto-load saved notes into the system prompt.
    /// Default `true`; `$HRDR_MEMORY`. Storage lives under the XDG data dir
    /// (project-scoped by cwd, plus a shared global scope).
    pub memory: bool,
    /// Let other hrdr sessions run by the same OS user discover this session and
    /// send its agent messages, which arrive marked as peer messages rather than
    /// human input. Default `true`; `session_messaging = false` or
    /// `$HRDR_SESSION_MESSAGING=0` turns it off.
    pub session_messaging: bool,
    /// Expose the `ask` tool so the interactive main agent can put a blocking
    /// question with options in front of the user. Default [`DEFAULT_ASK_USER`];
    /// `ask_user = false` or `$HRDR_ASK_USER=0` leaves the tool out entirely.
    /// Never given to delegated sub-agents.
    pub ask_user: bool,
    /// Maximum number of options the `ask` tool accepts and advertises in its
    /// schema (`max_ask_options`, `$HRDR_MAX_ASK_OPTIONS`). Default
    /// [`DEFAULT_MAX_ASK_OPTIONS`]; clamped to
    /// [`hrdr_tools::MIN_ASK_OPTIONS`]..=[`hrdr_tools::MAX_ASK_OPTIONS`] (2..=9)
    /// by `AskTool`.
    pub max_ask_options: usize,
    /// How an unnamed session is auto-named (`session_naming`,
    /// `$HRDR_SESSION_NAMING`): [`SessionNaming::Cwd`] (default) names it after
    /// the working directory's basename, [`SessionNaming::Msg`] after the first
    /// user turn (falling back to the directory). A name set with `/rename` or
    /// `/new <name>` is never replaced.
    pub session_naming: SessionNaming,
    /// Turns a completed TODO stays in the list before it is aged out. The list is
    /// agent state the model re-reads every turn, so this is the agent's business:
    /// without it a headless run (or any sub-agent) accumulates finished items
    /// forever and pays for them in context.
    pub todo_ttl: u64,
    /// This agent is a **delegated sub-agent**, not the session's own agent.
    ///
    /// The seam between the two. A sub-agent is transient and task-scoped: it
    /// exists to answer one question and be released. Anything that belongs to
    /// the *session* — durable memory that outlives it, lifecycle hooks that mark
    /// the user's turn, proactive compaction of a conversation it does not own —
    /// is gated on this and must not fire for it. Safety-scoped machinery
    /// (guardrails, pre/post-tool hooks, the cost ceiling) deliberately still
    /// applies: those constrain *tool calls*, and a sub-agent makes those too.
    ///
    /// Set only by `subagent_base_config`; never configurable.
    pub delegated: bool,
    /// Override the base memory directory (default `<XDG data>/memory`) — point
    /// hrdr at another tool's memory store. The `projects/<cwd-slug>/` and
    /// `global/` scope subdirectories still apply beneath it. Config
    /// `memory_dir`, `--memory-dir`, `$HRDR_MEMORY_DIR`.
    pub memory_dir: Option<PathBuf>,
    /// Explicit `(project, global)` memory roots that override the cwd-derived
    /// ones. Set for a delegated sub-agent so it shares the **parent's** project
    /// memory rather than keying the project scope by its own cwd — a write
    /// sub-agent may run in a narrower `cwd` than the parent, whose slug would
    /// otherwise resolve to a
    /// throwaway, empty project scope instead of the repo's. `None` = derive from
    /// cwd (the main agent's path). Runtime-only; not read from config.
    pub memory_roots: Option<(PathBuf, PathBuf)>,
    /// Default model for delegated sub-agents. A bare id is that model on the main
    /// agent's provider/endpoint — the "Opus drives, Sonnet implements" knob; a
    /// `provider://model` moves them to another provider entirely. `None` reuses the
    /// main agent's identity; the `task` tool's `model` argument overrides per call.
    pub subagent_model: Option<ModelSpec>,
    /// Named sub-agent profiles from `[[subagent]]` config, each pinning a
    /// provider + model. The `task` tool's `agent` argument selects one, letting
    /// a sub-agent run on a **different provider** than the main agent.
    pub subagent_profiles: Vec<SubagentProfile>,
    /// Persona appended to this (sub-)agent's system prompt (its role). Set from
    /// a sub-agent profile's `prompt`; `None` for the main agent.
    pub agent_prompt: Option<String>,
    /// Tool allow-list scoping this (sub-)agent's registry. `None` = the full
    /// default set. Takes precedence over [`read_only`](Self::read_only).
    pub allowed_tools: Option<Vec<String>>,
    /// Scope this (sub-)agent to the read-only tools (see
    /// [`hrdr_tools::ToolRegistry::read_only_names`]). Ignored when `allowed_tools` is set.
    pub read_only: bool,
    /// Filesystem confinement for this *session* (`sandbox`, `$HRDR_SANDBOX`,
    /// `--sandbox`/`--no-sandbox`). This is the session **default**, not the mode
    /// any one agent runs under: each agent — main or sub — derives its own from
    /// this plus its [`read_only`](Self::read_only) flag via
    /// [`effective_sandbox`], once, in `Agent::new`.
    pub sandbox: SandboxMode,
    /// The mode this agent's **profile declared**, if it declared one — the
    /// displaced session mode is in [`session_sandbox`](Self::session_sandbox) —
    /// kept only so `Agent::new` can say what governed the agent and what the
    /// declaration met.
    ///
    /// A pair rather than a bool, because the notice has to name both: "declares
    /// `jail`, overriding the session's `none`" is actionable where "sandbox
    /// overridden" is a puzzle. `None` for every agent that declared nothing;
    /// any profile with a `sandbox:` sets it, not only `prisoner`.
    pub declared_sandbox: Option<SandboxMode>,
    /// The session's own mode, including a command-line sandbox flag
    /// (`--sandbox`/`--no-sandbox`/`--yolo`), before a profile's declaration
    /// displaced it — see [`declared_sandbox`](Self::declared_sandbox).
    pub session_sandbox: SandboxMode,
    /// Whether the working directory's project agent files may be discovered:
    /// the trust gate's answer. Only `resolve_agent_profiles` reads it; when
    /// `false`, that function reads user-level agent files instead of the
    /// project's. Project commands, skills and `AGENTS.md` are skipped by the
    /// effective `jail` mode instead. `true` for a trusted directory (including
    /// one trusted for this process by `--trust`/`--trust-always`) and for
    /// defaults that never came through the gate.
    pub project_trusted: bool,
    /// Extra directories a confined agent may write to on top of the built-in
    /// writable roots (cwd, temp, scratch, tool-output, git metadata, the
    /// package-manager caches) — the escape hatch for a **bespoke** layout the
    /// defaults do not cover, not the mechanism by which mainstream tooling works.
    /// Absolute paths only; a relative entry is a config-file error.
    pub sandbox_writable_roots: Vec<PathBuf>,
    /// Wrap every tool result in an untrusted-content envelope
    /// (`wrap_tool_results = true`). Default `false`; always on in
    /// [`SandboxMode::Jail`] regardless, where the content under audit is the thing
    /// being distrusted.
    ///
    /// One bool rather than a mode, because wanting provenance markers on tool
    /// output does not mean wanting a read-only agent with no shell. The cost is
    /// tokens and a little noise on every result, which is why it is off by
    /// default.
    pub wrap_tool_results: bool,
    /// Shared cell holding the parent session's sub-agent transcript directory
    /// (`sessions/<slug>/subagents/<id>/`), resolved lazily because the session
    /// id is assigned on first autosave, not at construction. The `task` tool
    /// reads it at spawn: `None` (outer) = feature off; `Some` with an inner
    /// `None` = id not yet assigned (pre-first-save) so that spawn is not
    /// persisted. Cleared for sub-agent base configs (subs don't spawn subs).
    pub child_transcript_dir: Option<std::sync::Arc<std::sync::Mutex<Option<std::path::PathBuf>>>>,
    /// The `/usage` page's provider cards as the frontend last collected them,
    /// shared with the `agent_usage` tool. Empty until a frontend stores a
    /// refresh (a headless run never does); sub-agents share the parent's,
    /// since their configs are cloned from it.
    pub provider_usage_cache: crate::ProviderUsageCache,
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

/// Wire protocol spoken by a `[providers.<name>]` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    /// Standard OpenAI-compatible (or native Anthropic) HTTP API.
    Openai,
    /// Agent Client Protocol (ACP) v1 JSON-RPC 2.0 over stdio.
    Acp,
}

/// A user-defined provider from `[providers.<name>]` in config.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Wire protocol: `"openai"` or `"acp"`. Absent means `openai`, except
    /// under a built-in ACP preset's name with no `command`, where the entry
    /// overrides that preset ([`Self::is_preset_override`]). Read it through
    /// [`Self::protocol`].
    #[serde(default)]
    pub kind: Option<ProviderProtocol>,
    /// OpenAI-compatible base URL (including the `/v1` suffix). Required and
    /// non-empty for `kind = "openai"`; must be omitted/empty for `kind = "acp"`.
    #[serde(default)]
    pub base_url: String,
    /// ACP subprocess executable (invoked directly without a shell). Required
    /// and non-empty for `kind = "acp"`; forbidden for `kind = "openai"`.
    #[serde(default)]
    pub command: Option<String>,
    /// Fixed arguments passed to `command` when `kind = "acp"`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables passed to the ACP subprocess when `kind = "acp"`.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Environment variable holding the API key (preferred over an inline key).
    #[serde(default)]
    pub key_env: Option<String>,
    /// Inline API key (avoid in shared config; prefer `key_env`).
    #[serde(default)]
    pub api_key: Option<String>,
    /// Default model for this provider.
    #[serde(default)]
    pub model: Option<String>,
    /// Whether this is a remote/hosted provider that needs an API key
    /// (default: true). A local/self-hosted endpoint sets `false` to silence
    /// the missing-key and missing-model warnings.
    #[serde(default)]
    pub remote: Option<bool>,
    /// Model context window (for the status bar's "X of Y").
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Extra HTTP headers sent with every request to this provider (e.g.
    /// OpenRouter's `HTTP-Referer`/`X-Title`, or a custom auth/routing header).
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Azure OpenAI API version. When set, requests append `?api-version=<v>` and
    /// auth via an `api-key` header instead of `Bearer` (point `base_url` at
    /// `https://<resource>.openai.azure.com/openai/deployments/<deployment>`).
    #[serde(default)]
    pub api_version: Option<String>,
    /// How an ACP provider bills, which decides where the cost its agent
    /// reports goes. ACP only; absent means the preset's default, or
    /// [`crate::acp::PROVISIONAL_ACP_BILLING`] for a custom provider
    /// ([`crate::acp::AcpBilling::default_for`]).
    #[serde(default)]
    pub billing: Option<crate::acp::AcpBilling>,
}

impl ProviderConfig {
    /// Whether this entry, under `name`, only overrides a built-in ACP
    /// preset: `name` is a preset's, and the entry sets no `command` and no
    /// `kind` other than `acp`. Such an entry may set only `billing`, and it
    /// changes the preset rather than replacing it.
    pub fn is_preset_override(&self, name: &str) -> bool {
        self.kind != Some(ProviderProtocol::Openai)
            && self.command.is_none()
            && crate::acp::builtin_acp_preset(ProviderName::new(name).as_str()).is_some()
    }

    /// The wire protocol this entry speaks under `name`: its `kind`, else
    /// `acp` for a preset override, else `openai`.
    pub fn protocol(&self, name: &str) -> ProviderProtocol {
        match self.kind {
            Some(kind) => kind,
            None if self.is_preset_override(name) => ProviderProtocol::Acp,
            None => ProviderProtocol::Openai,
        }
    }

    /// The fields a preset override (see [`Self::is_preset_override`]) may
    /// not set, by their config names.
    fn fields_beyond_billing(&self) -> Vec<&'static str> {
        let set = [
            ("base_url", !self.base_url.is_empty()),
            ("args", !self.args.is_empty()),
            ("env", !self.env.is_empty()),
            ("key_env", self.key_env.is_some()),
            ("api_key", self.api_key.is_some()),
            ("model", self.model.is_some()),
            ("remote", self.remote.is_some()),
            ("context_window", self.context_window.is_some()),
            ("headers", !self.headers.is_empty()),
            ("api_version", self.api_version.is_some()),
        ];
        set.into_iter()
            .filter_map(|(field, is_set)| is_set.then_some(field))
            .collect()
    }

    /// The spawn spec of a custom `kind = "acp"` entry running `command`,
    /// named `canonical`.
    fn custom_acp_spec(&self, canonical: &str, command: String) -> crate::acp::AcpServerSpec {
        crate::acp::AcpServerSpec {
            name: canonical.to_string(),
            command,
            args: self.args.clone(),
            env: self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            billing: self
                .billing
                .unwrap_or_else(|| crate::acp::AcpBilling::default_for(None)),
        }
    }

    /// `preset` with this override's `billing` applied, when it sets one.
    fn override_preset(&self, mut preset: crate::acp::AcpServerSpec) -> crate::acp::AcpServerSpec {
        if let Some(billing) = self.billing {
            preset.billing = billing;
        }
        preset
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

/// Trust identity stamped onto a [`ResolvedProvider`] by
/// [`AgentConfig::resolve_provider`] — the SOLE trust gate. A provider that
/// matches a user's `[providers.<name>]` entry resolves to `Custom` BEFORE the
/// built-in fallback runs, so a custom provider spelled `chatgpt`/`codex`/
/// `openai-oauth` can never earn `ChatGptOAuth` trust by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedProviderKind {
    /// A user-defined `[providers.<name>]` entry. Never OAuth-trusted.
    Custom,
    /// A built-in preset that authenticates with an API key.
    BuiltIn,
    /// The built-in ChatGPT subscription login (Codex OAuth). The only kind that
    /// may read the canonical `chatgpt` OAuth credential slot or receive the
    /// `Authorization`/`ChatGPT-Account-Id` header injection.
    ChatGptOAuth,
}

/// Whether a resolved provider is ready to use, and how it authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAuthState {
    /// An API key is available (inline, env, saved `/login`, or shared parent).
    Key,
    /// Trusted ChatGPT OAuth with usable or refreshable credentials.
    OAuth,
    /// A remote provider that serves *some* of its models to callers with no
    /// account at all — today only OpenCode Zen, which takes the literal key
    /// `public` and answers for its zero-cost models (see [`public_api_key`]).
    /// Usable, but only for the free subset: [`crate::model_choices`] narrows
    /// the picker to those rows, since a priced one would 401.
    Anonymous,
    /// A keyless local endpoint (`remote = false`); no credential needed.
    Keyless,
    /// A remote provider with no key and no usable OAuth credential.
    Missing,
}

/// A fully-resolved provider preset.
#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub base_url: String,
    pub key_env: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub remote: bool,
    pub context_window: Option<u32>,
    /// Extra HTTP headers to send with every request to this provider.
    pub headers: HashMap<String, String>,
    /// Azure OpenAI API version, if this is an Azure endpoint.
    pub api_version: Option<String>,
    /// Trust identity — set only by [`AgentConfig::resolve_provider`]. See
    /// [`ResolvedProviderKind`].
    pub kind: ResolvedProviderKind,
    /// ACP server launch specification when this provider is backed by an ACP
    /// subprocess (a user `[providers.<name>]` with `kind = "acp"` or a
    /// built-in ACP preset).
    pub acp: Option<crate::acp::AcpServerSpec>,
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
    pub(crate) goal_nudge_timeout_secs: Option<u64>,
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
    /// `wrap_tool_results = true` — mark every tool result as untrusted content.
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
    #[serde(default)]
    pub(crate) peers: Vec<PeerConfig>,
    pub(crate) hub: Option<HubConfig>,
    pub(crate) prompt_cache: Option<String>,
    pub(crate) lsp: Option<LspFileConfig>,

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
    /// error for each one that is out of range (see the [module docs](self) for
    /// why file values are errors, not warnings). Values the file does not set
    /// (`None`) and values in range produce nothing.
    ///
    /// Only the *nonsense* boundaries are rejected — a zero that silently
    /// disables a whole subsystem. Documented sentinels (`request_timeout = 0`
    /// disables the timeout; `goal_nudge_timeout_secs = 0` disables mid-turn
    /// reminders; a zero compaction reserve / preserve budget) are left to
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
        let mut provider_names: Vec<&String> = self.providers.keys().collect();
        provider_names.sort();
        for name in provider_names {
            let p = &self.providers[name];
            if p.is_preset_override(name) {
                for field in p.fields_beyond_billing() {
                    errors.push(format!(
                        "providers.{name}.{field} cannot be set here: an entry without `command` \
                         overrides the built-in `{name}` preset and takes only `billing`; set \
                         `command` to replace the preset, or `kind = \"openai\"` for an HTTP \
                         provider under this name"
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
                }
            }
        }
        errors
    }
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

/// A value to persist into the user config file.
pub enum ConfigValue<'a> {
    Str(&'a str),
    Bool(bool),
    Float(f64),
    Int(i64),
}

// ── Defaults ────────────────────────────────────────────────────────────────

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: None,
            // `local` IS the default endpoint (`http://localhost:8080/v1`) and
            // `default` IS the default model id — the pair the two old fields
            // carried, now spelled as the one identity they always were.
            model: DEFAULT_MODEL_REF.parse().expect("a valid default identity"),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            unix_style_paths: true,
            temperature: None,
            max_steps: 1_000,
            retry: RetryPolicy::default(),
            max_cost: None,
            allow_unpriced: false,
            context_window: None,
            max_tokens: None,
            top_p: None,
            seed: None,
            stop: Vec::new(),
            stream_usage: true,
            request_timeout: Some(300),
            goal_nudge_timeout_secs: Some(DEFAULT_GOAL_NUDGE_TIMEOUT_SECS),
            retention_session_compress_after: Some(DEFAULT_RETENTION_SESSION_COMPRESS_AFTER),
            retention_session_purge_after: Some(DEFAULT_RETENTION_SESSION_PURGE_AFTER),
            retention_subagent_compress_after: Some(DEFAULT_RETENTION_SUBAGENT_COMPRESS_AFTER),
            retention_subagent_purge_after: Some(DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER),
            retention_command_purge_after: Some(DEFAULT_RETENTION_COMMAND_PURGE_AFTER),
            retention_sweep_start_after: Some(DEFAULT_RETENTION_SWEEP_START_AFTER),
            retention_sweep_idle_after: Some(DEFAULT_RETENTION_SWEEP_IDLE_AFTER),
            retention_sweep_interval: Some(DEFAULT_RETENTION_SWEEP_INTERVAL_SECS),
            retention_purge_named_sessions: DEFAULT_RETENTION_PURGE_NAMED_SESSIONS,
            retention_keep_recent: DEFAULT_RETENTION_KEEP_RECENT,
            prompt_cache_ttl: None,
            effort: None,
            auto_compact: DEFAULT_AUTO_COMPACT,
            compaction_reserved: DEFAULT_COMPACTION_RESERVED,
            auto_compact_size: None,
            max_readonly_subagents: DEFAULT_MAX_READONLY_SUBAGENTS,
            max_write_subagents: DEFAULT_MAX_WRITE_SUBAGENTS,
            max_attachment_bytes: None,
            providers: HashMap::new(),
            guardrails: Vec::new(),
            hooks: Vec::new(),
            peers: Vec::new(),
            hub: HubConfig::default(),
            peer_listen_addr: None,
            tool_max_bytes: DEFAULT_MAX_OUTPUT,
            tool_max_lines: DEFAULT_MAX_OUTPUT_LINES,
            compaction_tail_turns: DEFAULT_TAIL_TURNS,
            preserve_recent_tokens: DEFAULT_PRESERVE_RECENT_TOKENS,
            mcp: Vec::new(),
            prompt_cache: None,
            headers: Vec::new(),
            api_version: None,
            subagents: true,
            memory: true,
            session_messaging: true,
            ask_user: DEFAULT_ASK_USER,
            max_ask_options: DEFAULT_MAX_ASK_OPTIONS,
            session_naming: SessionNaming::default(),
            todo_ttl: DEFAULT_TODO_TTL_TURNS,
            delegated: false,
            memory_dir: None,
            memory_roots: None,
            subagent_model: None,
            subagent_profiles: Vec::new(),
            agent_prompt: None,
            allowed_tools: None,
            read_only: false,
            sandbox: SandboxMode::Write,
            declared_sandbox: None,
            session_sandbox: SandboxMode::Write,
            project_trusted: true,
            sandbox_writable_roots: Vec::new(),
            wrap_tool_results: false,
            child_transcript_dir: None,
            provider_usage_cache: crate::ProviderUsageCache::default(),
            lsp: LspMode::Off,
            lsp_wait_secs: None,
            lsp_idle_secs: DEFAULT_LSP_IDLE_SECS,
            lsp_servers: Vec::new(),
        }
    }
}

impl AgentConfig {
    /// Whether the identity in force is the `default` model sentinel — i.e. no
    /// real model id was ever named (see [`DEFAULT_MODEL`]).
    pub fn has_default_model(&self) -> bool {
        self.model.model() == DEFAULT_MODEL
    }

    /// Build the [`RetentionPolicy`](crate::RetentionPolicy) for session and
    /// sub-agent retention sweeps from this configuration.
    pub fn retention_policy(&self) -> crate::RetentionPolicy {
        crate::RetentionPolicy {
            session_compress_after: self.retention_session_compress_after,
            session_purge_after: self.retention_session_purge_after,
            subagent_compress_after: self.retention_subagent_compress_after,
            subagent_purge_after: self.retention_subagent_purge_after,
            command_purge_after: self.retention_command_purge_after,
            purge_named_sessions: self.retention_purge_named_sessions,
            keep_recent: self.retention_keep_recent,
        }
    }

    /// How long a finished delegated run stays addressable after it settles.
    ///
    /// The live window is the ordinary sub-agent retention setting,
    /// [`retention_subagent_purge_after`](Self::retention_subagent_purge_after):
    /// counted from the settle, so one more prompt (`session_message`, or a message
    /// typed into its pane) runs another turn on the same agent instead of
    /// starting a fresh one. `None` or `0` disables the purge, which for a live
    /// run means **never release**: it stays steerable until the process ends.
    /// The shipped default is
    /// [`DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER`](crate::DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER).
    ///
    /// `Duration::MAX` is the never-release sentinel: `retention_expired` never
    /// calls such a window expired, and `retention_remaining` reports it whole so
    /// `await_steer` arms no deadline.
    pub fn subagent_retention_window(&self) -> std::time::Duration {
        match self.retention_policy().subagent_purge_after {
            Some(secs) if secs > 0 => std::time::Duration::from_secs(secs),
            _ => std::time::Duration::MAX,
        }
    }

    /// How long a finished background `shell` command keeps its registry row, so
    /// `/background` can still show its output.
    ///
    /// The setting is [`retention_command_purge_after`](Self::retention_command_purge_after);
    /// `None` or `0` disables the purge, and for a row that means **never**: it
    /// stays until the process ends. The shipped default is
    /// [`DEFAULT_RETENTION_COMMAND_PURGE_AFTER`](crate::DEFAULT_RETENTION_COMMAND_PURGE_AFTER).
    ///
    /// `Duration::MAX` is the never-purge sentinel: `retention_expired` never
    /// calls such a window expired. It holds only rows that recorded a finish
    /// time, though — `retention_expired` reads a missing one as expired, so a
    /// hand-built entry with no stamp is still pruned on the next drain.
    pub fn command_retention_window(&self) -> std::time::Duration {
        match self.retention_policy().command_purge_after {
            Some(secs) if secs > 0 => std::time::Duration::from_secs(secs),
            _ => std::time::Duration::MAX,
        }
    }

    /// The idle window after which a language server is stopped, or `None` when
    /// nothing should ever stop one.
    ///
    /// That is `None` in [`LspMode::Off`] and [`LspMode::On`] — `on` keeps its
    /// pre-warmed servers up for the session — and for the documented
    /// `idle_secs = 0` "never stop" sentinel. Only [`LspMode::Auto`] with a
    /// non-zero window returns `Some`, which is what the LSP registry is built
    /// with.
    pub fn lsp_idle_stop(&self) -> Option<std::time::Duration> {
        (self.lsp == LspMode::Auto && self.lsp_idle_secs > 0)
            .then(|| std::time::Duration::from_secs(self.lsp_idle_secs))
    }

    /// Cross-field checks on the fully-merged config: a value that is fine alone
    /// but incompatible with another. Returns a hard error per incompatible pair
    /// (these reflect the user's config-file/CLI intent — see the
    /// [module docs](self)). Per-field bounds live in [`FileConfig::validate`].
    ///
    /// A reserve carved out of the context window must be *smaller* than it: the
    /// auto-compaction trigger is `context_window − compaction_reserved`, and a
    /// verbatim tail of `preserve_recent_tokens` has to fit too. When the window
    /// is unset (`None`) it is derived or probed later, so nothing is checked.
    pub(crate) fn validate_semantics(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if let Some(window) = self.context_window {
            if self.compaction_reserved >= window {
                errors.push(format!(
                    "compaction_reserved ({}) must be smaller than context_window ({window}); \
                     the auto-compaction trigger (context_window − compaction_reserved) would \
                     leave no room to run",
                    self.compaction_reserved,
                ));
            }
            if self.preserve_recent_tokens >= window {
                errors.push(format!(
                    "preserve_recent_tokens ({}) must be smaller than context_window ({window}); \
                     the verbatim tail kept through compaction cannot exceed the window",
                    self.preserve_recent_tokens,
                ));
            }
        }
        errors
    }
}

fn diagnostic_path_style(root: &toml::Table) -> bool {
    root.get("unix_style_paths")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true)
}

// ── Sandbox mode derivation ─────────────────────────────────────────────────

impl AgentConfig {
    /// Apply the untrusted-directory jail to this config: the checkout may not
    /// steer the session, and the session is made read-only so the jail holds
    /// for a write-capable main agent (which `jail` alone would floor to
    /// `write`). Keeps the declared/session pair consistent so `Agent::new`
    /// announces no override that did not happen.
    pub fn apply_untrusted_jail(&mut self) {
        self.project_trusted = false;
        self.sandbox = SandboxMode::Jail;
        self.read_only = true;
        self.session_sandbox = SandboxMode::Jail;
        self.declared_sandbox = None;
    }
}

/// The mode this agent actually runs under: the session default
/// ([`AgentConfig::sandbox`]), floored/capped by what the agent *is*.
///
/// Called ONCE, in `Agent::new`, for every agent — main or sub, since both come
/// through the same constructor and a sub-agent's config is a clone of the base
/// with `read_only` already final. There is deliberately no delegation-side
/// branch: a revived sub-agent, a `--agent explore` main agent, and a write
/// sub-agent all derive here, from the same two inputs.
///
/// - Session `none` (aka `yolo`) is an explicit global opt-out and wins
///   everywhere.
/// - A read-only agent takes `read`: broad reads, no writable root anywhere.
///   That is what makes it read-only now that it has a shell — the tool set no
///   longer does it.
/// - …unless the session asked for `jail`, which adds confined reads AND a
///   read-only tool set with no shell. Only a read-only agent can honour it; see
///   the next rule.
/// - A write-capable agent must be able to write, so it floors at `write` even
///   when the session default is `read` or `jail` — its writable roots are what
///   confine it. A `jail` session therefore means "jail for the agents that can
///   be, `write` for the ones that must write", not "nothing can run".
///
///   That floor is a real footgun for `jail` specifically, since somebody typing
///   it is asking to be contained and would otherwise be handed a full-write
///   session without being told. `Agent::new` emits a notice when it bites, and
///   points at the `prisoner` agent — whose own declared mode is absolute and
///   therefore never floored.
pub fn effective_sandbox(session: SandboxMode, read_only: bool) -> SandboxMode {
    match (session, read_only) {
        (SandboxMode::None, _) => SandboxMode::None,
        (SandboxMode::Jail, true) => SandboxMode::Jail,
        (_, true) => SandboxMode::Read,
        (_, false) => SandboxMode::Write,
    }
}

/// Shorthand: a config with no `[providers.*]` entries — every provider name
/// resolves to a built-in.
#[cfg(test)]
pub(crate) fn cfg() -> AgentConfig {
    AgentConfig::default()
}

/// Shorthand: a config carrying one `[providers.<name>]` entry.
#[cfg(test)]
pub(crate) fn cfg_with(name: &str, p: ProviderConfig) -> AgentConfig {
    let mut c = AgentConfig::default();
    c.providers.insert(name.to_string(), p);
    c
}

/// Shorthand: a `[providers.*]` entry that defines nothing but its endpoint.
#[cfg(test)]
pub(crate) fn provider_config(base_url: &str) -> ProviderConfig {
    ProviderConfig {
        base_url: base_url.to_string(),
        ..Default::default()
    }
}

/// Serializes every test that mutates process-global environment variables:
/// `std::env::set_var`/`remove_var` are `unsafe` because a concurrent reader
/// is undefined behaviour, and a lock private to each test would not
/// serialize the tests against one another.
#[cfg(test)]
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
