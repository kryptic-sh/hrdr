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

/// The canonical Codex OAuth endpoint for built-in ChatGPT subscription login.
/// Single owner of the endpoint literal — the auth-derived `openai` endpoint
/// switch, refresh trust gating, catalog requests, and tests all reference this
/// constant.
pub const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// The default ChatGPT (Codex) model slug — the one the account-catalog fallback
/// offers when the endpoint is unreachable or the account is not entitled.
pub const CHATGPT_DEFAULT_MODEL: &str = "gpt-5.5";

/// The account catalog's context window for the default ChatGPT model
/// ([`CHATGPT_DEFAULT_MODEL`]). A last-resort floor only: per-model windows are
/// resolved live from the account catalog cache
/// (`chatgpt_models::cached_context_window`) — the endpoint 401s on `/v1/models`
/// and models.dev lists the differently-windowed *API* models, so neither can be
/// trusted here.
pub const CHATGPT_DEFAULT_CONTEXT_WINDOW: u32 = 272_000;

/// Canonical built-in provider names, in the order the `/login` wizard offers
/// them. Each resolves through [`builtin_provider`]; `local` needs no API key.
/// `openai` is one provider: an API key talks to `api.openai.com`, an OpenAI
/// OAuth credential talks to the Codex endpoint (see the auth-derived switch in
/// [`resolve::oauth_derived`](crate::oauth_derived)).
pub const BUILTIN_PROVIDERS: &[&str] = &[
    "zen",
    "go",
    "openai",
    "openrouter",
    "claude",
    "deepseek",
    "command-code",
    "local",
];

/// The spellings that fold onto the built-in `openai` provider's OAuth/Codex
/// login. Sole owner of the alias set: the `/login` route and the `/model`
/// selector's catalog merge ask [`is_chatgpt_provider_name`] rather than
/// re-encoding the list, so they cannot drift apart. Resolution folds these onto
/// `openai` via [`ProviderName`](crate::ProviderName); this set only names the
/// spellings the OAuth-specific surfaces still recognise.
pub const CHATGPT_PROVIDER_ALIASES: &[&str] = &["chatgpt", "codex", "openai-oauth"];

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
    /// Expose the `memory` tool and auto-load saved notes into the system prompt.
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
    /// The mode this agent's **profile declared**, if it declared one, and the
    /// session mode it displaced — kept only so `Agent::new` can say that it did.
    ///
    /// A pair rather than a bool, because the notice has to name both: "declares
    /// `jail`, overriding the session's `none`" is actionable where "sandbox
    /// overridden" is a puzzle. `None` for every agent that derives normally, which
    /// is all of them but `prisoner`.
    pub declared_sandbox: Option<SandboxMode>,
    /// The session's own mode, before a profile's declaration displaced it — see
    /// [`declared_sandbox`](Self::declared_sandbox).
    pub session_sandbox: SandboxMode,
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
    /// Filesystem confinement this agent runs under, **regardless of the session's
    /// mode** — including `--yolo`.
    ///
    /// > **A declared mode is absolute; an undeclared one derives from the session
    /// > exactly as [`effective_sandbox`] does.**
    ///
    /// Not "strictest of both": a `--sandbox jail` session with a write-capable
    /// agent would resolve to jail and the agent could not write at all, and the
    /// write floor in `effective_sandbox` exists for good reason. And not
    /// "loosest of both" either, which is the consequence worth stating: **a
    /// declared mode ignores `--yolo`.** `--yolo` plus the `prisoner` agent gives
    /// you a contained prisoner, because containment is what that agent *is* — you
    /// spawned it precisely to contain something. That reverses "session `none` wins
    /// everywhere", so it is not done quietly: overriding the session emits a
    /// notice.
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
/// fail closed and block the action. Non-blocking events warn on failure. See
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

// ── Provider resolution ─────────────────────────────────────────────────────

impl AgentConfig {
    /// Resolve a provider name to a preset: a `[providers.<name>]` entry from
    /// config takes precedence over the built-ins (`zen`/`openai`/`local`) and
    /// built-in ACP presets (`agy`/`opencode-acp`/`gemini-acp`/`claude-acp`/
    /// `codex-acp`).
    pub fn resolve_provider(&self, name: &str) -> Option<ResolvedProvider> {
        resolve_provider_in(&self.providers, name)
    }

    /// Resolve `provider_name` to an [`crate::acp::AcpServerSpec`] when it is
    /// backed by an ACP provider (configured or built-in).
    pub fn resolve_acp_provider(&self, provider_name: &str) -> Option<crate::acp::AcpServerSpec> {
        self.resolve_provider(provider_name).and_then(|p| p.acp)
    }

    /// Return all configured `[providers.<name>]` ACP providers plus detected
    /// installed built-in ACP presets on `PATH` (user `[providers.<name>]`
    /// entries shadow any built-in preset of the same canonical name).
    ///
    /// When `HRDR_DISABLE_ACP_AUTODETECT` is set (as in the test suite), only
    /// explicitly configured `[providers.<name>]` ACP entries are returned.
    pub fn acp_server_specs(&self) -> Vec<crate::acp::AcpServerSpec> {
        let path = if std::env::var_os("HRDR_DISABLE_ACP_AUTODETECT").is_some() {
            None
        } else {
            std::env::var_os("PATH")
        };
        self.acp_server_specs_in_path(path.as_deref())
    }

    /// Pure core of [`Self::acp_server_specs`], searching `path` for installed
    /// built-in ACP presets.
    pub fn acp_server_specs_in_path(
        &self,
        path: Option<&std::ffi::OsStr>,
    ) -> Vec<crate::acp::AcpServerSpec> {
        let mut out = Vec::new();
        let mut shadowed: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Preset overrides change a detected preset instead of shadowing it.
        let mut overrides: HashMap<String, &ProviderConfig> = HashMap::new();

        let mut names: Vec<&String> = self.providers.keys().collect();
        names.sort();
        for name in names {
            let canonical = ProviderName::new(name).as_str().to_string();
            let c = &self.providers[name];
            if c.is_preset_override(name) {
                overrides.entry(canonical).or_insert(c);
                continue;
            }
            if !shadowed.insert(canonical.clone()) {
                continue;
            }
            if c.protocol(name) == ProviderProtocol::Acp
                && let Some(cmd) = c.command.as_deref().filter(|s| !s.trim().is_empty())
            {
                out.push(c.custom_acp_spec(&canonical, cmd.to_string()));
            }
        }

        for spec in crate::acp::detect_installed_acp_presets_in_path(path) {
            let canonical = ProviderName::new(&spec.name).as_str().to_string();
            if shadowed.insert(canonical.clone()) {
                out.push(match overrides.get(&canonical) {
                    Some(c) => c.override_preset(spec),
                    None => spec,
                });
            }
        }
        out
    }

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

/// [`AgentConfig::resolve_provider`] against a bare provider table — the form
/// [`crate::resolve_in`] and a live [`crate::Agent`] need (neither holds a whole config).
///
/// BOTH sides of the lookup go through [`ProviderName`], the one owner of what a
/// provider name *is*. The map is keyed canonically ([`canonical_providers`] rekeys
/// it at config load) and the name being looked up is folded here, so a
/// `[providers.anthropic]` entry is found by a `claude://…` identity — and, the
/// other way, a `[providers.codex]` entry SHADOWS the built-in ChatGPT preset
/// instead of missing the map and handing the user's own endpoint the account's
/// OAuth bearer. Folding on only one side is exactly that bug.
pub fn resolve_provider_in(
    providers: &HashMap<String, ProviderConfig>,
    name: &str,
) -> Option<ResolvedProvider> {
    let canonical = ProviderName::new(name);
    if let Some((_, c)) = providers
        .iter()
        .find(|(k, _)| ProviderName::new(k) == canonical)
    {
        if c.is_preset_override(canonical.as_str()) {
            // Not a replacement: the preset as built in, with this entry's
            // `billing`.
            let mut resolved = builtin_provider(canonical.as_str())?;
            resolved.acp = resolved.acp.map(|spec| c.override_preset(spec));
            return Some(resolved);
        }
        if c.protocol(canonical.as_str()) == ProviderProtocol::Acp {
            let spec = c.custom_acp_spec(canonical.as_str(), c.command.clone().unwrap_or_default());
            return Some(ResolvedProvider {
                base_url: String::new(),
                key_env: None,
                api_key: None,
                model: c.model.clone(),
                remote: false,
                context_window: c.context_window,
                headers: HashMap::new(),
                api_version: None,
                kind: ResolvedProviderKind::Custom,
                acp: Some(spec),
            });
        }
        return Some(ResolvedProvider {
            base_url: c.base_url.clone(),
            key_env: c.key_env.clone(),
            api_key: c.api_key.clone(),
            model: c.model.clone(),
            remote: c.remote.unwrap_or(true),
            context_window: c.context_window,
            headers: c.headers.clone(),
            api_version: c.api_version.clone(),
            // A user-defined entry is Custom — never OAuth-trusted, even when
            // spelled `chatgpt`/`codex`/`openai-oauth`. This branch runs
            // BEFORE `builtin_provider`, so it shadows the built-in name.
            kind: ResolvedProviderKind::Custom,
            acp: None,
        });
    }
    builtin_provider(name)
}

/// Rekey a raw `[providers.*]` map by the CANONICAL provider name, so the table
/// and every lookup into it live in the same namespace.
///
/// The TOML keys are whatever the user typed (`anthropic`, `Codex`, `opencode`);
/// every identity that reaches the table is a [`ProviderName`], which has already
/// folded those onto `claude` / `chatgpt` / `zen`. Rekeying here is the other half
/// of the fold in [`resolve_provider_in`] — with both, no consumer of the map (the
/// `/model` picker, `subagent_usage`, the auth gate) can disagree with `resolve()`
/// about which entry a name means.
///
/// Two spellings of ONE provider are a collision, and are refused at startup by
/// [`provider_alias_collision_error`]; this function is total, so it settles them
/// deterministically (first by original key order) rather than by `HashMap` luck.
pub fn canonical_providers(
    raw: HashMap<String, ProviderConfig>,
) -> HashMap<String, ProviderConfig> {
    let mut keys: Vec<String> = raw.keys().cloned().collect();
    keys.sort();
    let mut out: HashMap<String, ProviderConfig> = HashMap::new();
    for k in keys {
        let canonical = ProviderName::new(&k).as_str().to_string();
        let Some(c) = raw.get(&k) else { continue };
        out.entry(canonical).or_insert_with(|| c.clone());
    }
    out
}

fn diagnostic_path_style(root: &toml::Table) -> bool {
    root.get("unix_style_paths")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true)
}

/// The startup refusal for a config naming ONE provider twice — `[providers.anthropic]`
/// beside `[providers.claude]`, `[providers.codex]` beside `[providers.chatgpt]`, and
/// so on. `Some(message)` names both spellings and the one name they fold onto.
///
/// The aliases are not two providers; they are two ways to write one. Before the
/// fold, a table could carry both and hrdr would pick whichever the `HashMap`
/// handed it. Now they are the same key — so the config is asking for two different
/// endpoints under one identity, and the only honest answer is to stop and say so.
pub fn provider_alias_collision_error(text: &str, path: &std::path::Path) -> Option<String> {
    // `toml::Table`, not `toml::Value`: since toml 1.0 a `Value`'s `FromStr`
    // parses a single VALUE, so a whole document fails at the first table header
    // ("unexpected content, expected nothing"). That failure is silent here — the
    // `.ok()?` would turn it into "no collision found" and this refusal would stop
    // refusing anything.
    let root = text.parse::<toml::Table>().ok()?;
    let providers = root.get("providers")?.as_table()?;
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut names: Vec<&String> = providers.keys().collect();
    names.sort();
    for name in names {
        let canonical = ProviderName::new(name).as_str().to_string();
        if let Some(first) = seen.get(&canonical) {
            return Some(format!(
                "hrdr: {} defines the same provider twice.\n  \
                 [providers.{first}] and [providers.{name}] are both `{canonical}` — \
                 they are two spellings of one provider, not two providers.\n  \
                 Keep one of them (`[providers.{canonical}]` is the canonical spelling) \
                 and delete the other.",
                hrdr_tools::display_path(path, diagnostic_path_style(&root)),
            ));
        }
        seen.insert(canonical, name.clone());
    }
    None
}

/// **The** Codex OAuth gate: the trusted [`ResolvedProviderKind::ChatGptOAuth`]
/// kind AND the canonical [`CHATGPT_CODEX_BASE_URL`] endpoint.
///
/// Both halves are required, and this is the only place the conjunction is
/// written. The kind alone is not enough — a `chatgpt` identity sitting at any
/// other URL must not have the OAuth bearer or the `ChatGPT-Account-Id` header
/// injected into it. The URL alone is not enough — a `[providers.*]` entry aimed
/// at the Codex URL resolves `Custom` and never earns the account's credentials.
///
/// [`crate::ResolvedModel::is_codex_oauth`] is the same test, asked of a resolved model.
pub fn is_codex_oauth(kind: ResolvedProviderKind, base_url: &str) -> bool {
    kind == ResolvedProviderKind::ChatGptOAuth && base_url == CHATGPT_CODEX_BASE_URL
}

/// Resolve the API key for a provider: an inline key wins, then the provider's
/// `key_env` variable, then a credential saved by `/login`, then (only when
/// `parent_base_url` names the *same* endpoint as `p.base_url`) the calling
/// agent's own key. `None` when none is available (a keyless local endpoint, or
/// a remote that hasn't been set up).
///
/// The `parent_base_url` guard matters for sub-agent profiles: a profile can
/// name a *different* provider than the main agent's. Falling back to the
/// parent's key unconditionally would send that credential to a different
/// host's endpoint — a cross-provider key leak. The fallback is only safe when
/// the sub-agent resolves to the same base URL the parent is already
/// authenticated against (e.g. an unprofiled/default sub-agent, or a profile
/// that just changes the model on the same provider).
pub fn resolve_api_key(
    provider: &str,
    p: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
) -> Option<String> {
    if p.acp.is_some() {
        return None;
    }
    p.api_key
        .clone()
        .or_else(|| p.key_env.as_ref().and_then(|e| std::env::var(e).ok()))
        .or_else(|| auth_token(provider))
        .or_else(|| {
            let same_endpoint = parent_base_url
                .is_some_and(|u| u.trim_end_matches('/') == p.base_url.trim_end_matches('/'));
            if same_endpoint {
                parent_key.map(String::from)
            } else {
                None
            }
        })
}

/// The key OpenCode Zen reads as "no account": the literal string `public`.
///
/// Zen's gateway maps this to an anonymous, IP-rate-limited caller and serves it
/// every model flagged for anonymous use — which is exactly its zero-cost ones
/// ([`hrdr_llm::catalog::is_free_model`]); a priced model answers 401 "Missing
/// API key". opencode's own client does the same thing (`if (!hasKey)
/// provider.request.body.apiKey = "public"`, then it disables the priced rows),
/// and this is hrdr's half of that arrangement.
const ZEN_PUBLIC_API_KEY: &str = "public";

/// The anonymous key `provider` accepts in place of a credential, if it accepts
/// one. `Some` only for the BUILT-IN `zen` preset: a user-defined
/// `[providers.zen]` shadow (kind `Custom`) points somewhere else entirely and
/// must never be handed a key it did not ask for, and `go` — which shares Zen's
/// account — has no anonymous tier.
pub fn public_api_key(provider: &str, p: &ResolvedProvider) -> Option<&'static str> {
    (p.kind == ResolvedProviderKind::BuiltIn && ProviderName::new(provider).as_str() == "zen")
        .then_some(ZEN_PUBLIC_API_KEY)
}

/// [`resolve_api_key`], falling back to the provider's anonymous key
/// ([`public_api_key`]) when no real credential resolves.
///
/// This is what goes ON THE WIRE; `resolve_api_key` stays "a credential this user
/// holds", which is what [`provider_auth_state`] must ask about (otherwise every
/// logged-out Zen session would report itself as authenticated and the picker
/// would offer it models it cannot run).
pub fn resolve_api_key_or_public(
    provider: &str,
    p: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
) -> Option<String> {
    resolve_api_key(provider, p, parent_key, parent_base_url)
        .or_else(|| public_api_key(provider, p).map(str::to_string))
}

/// The environment variable the effective API key is drawn FROM, if any — i.e.
/// no inline preset key shadows it and `key_env`'s variable is set in the
/// environment. `None` when the key is inline, from the `/login` store, a
/// parent, or absent. Mirrors [`resolve_api_key`]'s precedence (inline beats
/// env beats store), so a `Some` here means the key hrdr will actually use came
/// from the environment — worth surfacing so a stray `OPENAI_API_KEY` silently
/// overriding a `/login` credential is visible rather than mysterious.
pub fn api_key_env_source(p: &ResolvedProvider) -> Option<String> {
    if p.api_key.is_some() {
        return None; // an inline key wins over the environment
    }
    let var = p.key_env.as_ref()?;
    std::env::var(var).ok().map(|_| var.clone())
}

/// Whether `(kind, name)` may authenticate via the OpenAI OAuth (Codex) store —
/// the ONLY providers allowed to report [`ProviderAuthState::OAuth`] or receive
/// the auth-derived Codex endpoint switch:
///
/// * a resolved [`ResolvedProviderKind::ChatGptOAuth`] (already the trusted kind,
///   e.g. after [`oauth_derived`](crate::oauth_derived) fired), or
/// * the built-in `openai` provider — [`ResolvedProviderKind::BuiltIn`] whose
///   canonical name is `openai` — BEFORE the switch has run.
///
/// A user-defined `[providers.*]` entry (kind `Custom`), however it is spelled
/// (`openai`, `chatgpt`, `codex`), is excluded: it can never read the account's
/// OAuth credential.
pub fn is_openai_oauth_capable(kind: ResolvedProviderKind, name: &str) -> bool {
    kind == ResolvedProviderKind::ChatGptOAuth
        || (kind == ResolvedProviderKind::BuiltIn && ProviderName::new(name).as_str() == "openai")
}

/// Unified readiness for a resolved provider: how it authenticates, or that it
/// is unconfigured. Precedence, matching the existing key resolution:
///
/// 1. an API key ([`resolve_api_key`]) → [`ProviderAuthState::Key`];
/// 2. an OpenAI OAuth credential on an OAuth-capable provider
///    ([`is_openai_oauth_capable`] + [`has_oauth_credentials`]) →
///    [`ProviderAuthState::OAuth`];
/// 3. a keyless local endpoint (`remote = false`) → [`ProviderAuthState::Keyless`];
/// 4. otherwise → [`ProviderAuthState::Missing`].
///
/// A `key` beats `oauth`: a resolvable API key wins even if an OAuth credential
/// is also stored (the `/login` flow keeps them mutually exclusive). OAuth is
/// gated on [`is_openai_oauth_capable`], so a custom provider spelled `openai`
/// (kind `Custom`) can never report `OAuth`.
pub fn provider_auth_state(
    name: &str,
    resolved: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
) -> ProviderAuthState {
    // The OAuth store is only consulted for an OAuth-capable provider; passing
    // the real store result into the pure core keeps the core deterministically
    // testable (no HOME dependency). The credential lives in the fixed `openai`
    // slot, so `has_oauth_credentials` is asked with the trusted kind.
    let oauth_ready = is_openai_oauth_capable(resolved.kind, name)
        && has_oauth_credentials(ResolvedProviderKind::ChatGptOAuth, name);
    provider_auth_state_with(name, resolved, parent_key, parent_base_url, oauth_ready)
}

/// Pure core of [`provider_auth_state`]: `oauth_ready` is the caller-supplied
/// OpenAI-OAuth readiness bit (see [`has_oauth_credentials`]). Only honored when
/// [`is_openai_oauth_capable`], so a custom shadow can never report `OAuth` even
/// if a caller passed `true`.
pub(crate) fn provider_auth_state_with(
    name: &str,
    resolved: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
    oauth_ready: bool,
) -> ProviderAuthState {
    if resolved.acp.is_some() {
        return ProviderAuthState::Keyless;
    }
    if resolve_api_key(name, resolved, parent_key, parent_base_url).is_some() {
        return ProviderAuthState::Key;
    }
    if is_openai_oauth_capable(resolved.kind, name) && oauth_ready {
        return ProviderAuthState::OAuth;
    }
    // Below a real credential, above "unconfigured": a provider that serves part
    // of its catalog to anonymous callers is *usable*, and saying `Missing` here
    // is what hid free Zen from a user who had not logged in to anything.
    if public_api_key(name, resolved).is_some() {
        return ProviderAuthState::Anonymous;
    }
    if !resolved.remote {
        return ProviderAuthState::Keyless;
    }
    ProviderAuthState::Missing
}

/// Whether `name` is one of the known ChatGPT-provider spellings (`chatgpt`,
/// `codex`, `openai-oauth`).
pub fn is_chatgpt_provider_name(name: &str) -> bool {
    CHATGPT_PROVIDER_ALIASES
        .iter()
        .any(|a| a.eq_ignore_ascii_case(name))
}

/// Resolve a built-in provider name (no config file) to its endpoint and env key.
///
/// `openai` (and its OAuth spellings, which fold onto it) resolves to the
/// STANDARD OpenAI endpoint: `api.openai.com` + `OPENAI_API_KEY` +
/// [`ResolvedProviderKind::BuiltIn`]. The Codex/OAuth endpoint and
/// [`ResolvedProviderKind::ChatGptOAuth`] kind are NOT a static preset any more —
/// they are produced by the auth-derived switch
/// [`oauth_derived`](crate::oauth_derived), which fires only when the built-in
/// `openai` has no resolvable API key but a stored OpenAI OAuth credential.
pub fn builtin_provider(name: &str) -> Option<ResolvedProvider> {
    let lowered = name.trim().to_ascii_lowercase();
    let Some(endpoint) = builtin_endpoint(&lowered) else {
        let spec = crate::acp::builtin_acp_preset(&lowered)?;
        return Some(ResolvedProvider {
            base_url: String::new(),
            key_env: None,
            api_key: None,
            model: None,
            remote: false,
            context_window: None,
            headers: HashMap::new(),
            api_version: None,
            kind: ResolvedProviderKind::BuiltIn,
            acp: Some(spec),
        });
    };
    Some(ResolvedProvider {
        base_url: endpoint.base_url.to_string(),
        key_env: Some(endpoint.key_env.to_string()),
        api_key: None,
        model: None,
        remote: endpoint.remote,
        context_window: None,
        headers: HashMap::new(),
        api_version: None,
        kind: ResolvedProviderKind::BuiltIn,
        acp: None,
    })
}

/// What `/usage` knows about a built-in provider hrdr reads no remote usage
/// from (sources in `docs/usage.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BuiltinUsageFacts {
    /// Where the provider's own console shows the account's usage.
    pub console_url: Option<&'static str>,
    /// What the provider documents about a usage route hrdr does not read.
    pub route: Option<crate::provider_usage::UsageRoute>,
}

/// [`BuiltinUsageFacts`] for a built-in name or alias; the default (nothing
/// known) for every other name, an ACP preset included.
pub(crate) fn builtin_usage_facts(name: &str) -> BuiltinUsageFacts {
    builtin_endpoint(&name.trim().to_ascii_lowercase())
        .map(|endpoint| endpoint.usage)
        .unwrap_or_default()
}

/// The fixed facts of one built-in HTTP provider: the table behind
/// [`builtin_provider`] and [`builtin_usage_facts`].
struct BuiltinEndpoint {
    base_url: &'static str,
    key_env: &'static str,
    remote: bool,
    usage: BuiltinUsageFacts,
}

/// [`BuiltinEndpoint`] for a lowercased built-in name or alias; `None` for an
/// ACP preset or an unknown name.
fn builtin_endpoint(lowered: &str) -> Option<BuiltinEndpoint> {
    use crate::provider_usage::UsageRoute;
    use std::borrow::Cow;
    const OPENCODE_CONSOLE_URL: &str = "https://opencode.ai/console";
    let (base_url, key_env, remote, usage) = match lowered {
        "zen" | "opencode" | "opencode-zen" => (
            "https://opencode.ai/zen/v1",
            "OPENCODE_API_KEY",
            true,
            BuiltinUsageFacts {
                console_url: Some(OPENCODE_CONSOLE_URL),
                route: Some(UsageRoute::Unread {
                    url: Cow::Borrowed("https://opencode.ai/console/api/v2/usage/export"),
                    note: Some(Cow::Borrowed(
                        "needs a key with Usage › Read (owner, admin or service account)",
                    )),
                }),
            },
        ),
        "go" | "opencode-go" => (
            "https://opencode.ai/zen/go/v1",
            "OPENCODE_API_KEY",
            true,
            BuiltinUsageFacts {
                console_url: Some(OPENCODE_CONSOLE_URL),
                route: Some(UsageRoute::Unread {
                    url: Cow::Borrowed("https://opencode.ai/inference/go/v1/usage"),
                    note: None,
                }),
            },
        ),
        "openai" | "chatgpt" | "codex" | "openai-oauth" => (
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        "openrouter" => (
            "https://openrouter.ai/api/v1",
            "OPENROUTER_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        // Anthropic's own host → hrdr uses the native Messages API (`x-api-key`),
        // which unlocks prompt caching (the OpenAI-compat endpoint can't cache).
        "claude" | "anthropic" => (
            "https://api.anthropic.com/v1",
            "ANTHROPIC_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        "deepseek" => (
            "https://api.deepseek.com",
            "DEEPSEEK_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        "command-code" => (
            "https://api.commandcode.ai/provider/v1",
            "COMMAND_CODE_API_KEY",
            true,
            BuiltinUsageFacts {
                console_url: Some("https://commandcode.ai/settings/usage"),
                route: Some(UsageRoute::NoneDocumented),
            },
        ),
        "local" | "infr" => (
            "http://localhost:8080/v1",
            "HRDR_API_KEY",
            false,
            BuiltinUsageFacts::default(),
        ),
        _ => return None,
    };
    Some(BuiltinEndpoint {
        base_url,
        key_env,
        remote,
        usage,
    })
}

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
fn env_model_spec_result() -> Result<Option<ModelSpec>, String> {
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
fn parse_env_model(raw: Option<&str>) -> Result<Option<ModelSpec>, String> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    raw.parse()
        .map(Some)
        .map_err(|e| format!("HRDR_MODEL={raw}: {e} — keeping the configured model"))
}

/// What config.toml and the environment NAMED for the model identity — ONE key
/// each, as [`ModelSpec`]s, **lowest precedence first** (config.toml, then
/// `$HRDR_MODEL`), for the ONE caller that needs them: the CLI startup edge, which
/// applies them in order onto the identity in effect and layers its own `--model`
/// on top (see the identity edge in `main.rs`).
///
/// They are a list, not one value, because they *compose*: a config naming
/// `openrouter://deepseek-chat` and a `$HRDR_MODEL=kimi-k2` mean "kimi-k2, on
/// openrouter" — a bare id rides on whatever provider is in effect, and only a
/// `provider://model` moves the provider.
///
/// [`AgentConfig::load`] has already applied both onto [`AgentConfig::model`]
/// (against the `local` default); this says what was actually *named*, which is what
/// the startup precedence turns on.
pub fn named_model_specs() -> Vec<ModelSpec> {
    read_config_file::<FileConfig>()
        .and_then(|fc| fc.model)
        .into_iter()
        .chain(env_model_spec())
        .collect()
}

/// [`provider_alias_collision_error`] against the user's real config file.
/// `Ok(())` when there is no config file, or it says one thing once: no provider
/// named twice under two spellings.
///
/// There is deliberately no check for *dead* config shapes here. hrdr is pre-1.0
/// and carries no back-compat: a key that no longer exists is refused by
/// `FileConfig`'s `deny_unknown_fields` like any other unknown key, and needs no
/// bespoke message explaining what it used to mean.
pub fn check_config_compat() -> Result<()> {
    let Some(path) = config_file_path() else {
        return Ok(());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    match provider_alias_collision_error(&text, &path) {
        Some(msg) => bail!(msg),
        None => Ok(()),
    }
}

/// `hrdr`'s config directory — `$XDG_CONFIG_HOME/hrdr`, default
/// `~/.config/hrdr` (cross-platform via home-dir detection). Shared by
/// `config.toml` loading and the global `AGENTS.md` lookup so the two can't
/// diverge.
pub fn config_dir() -> Option<std::path::PathBuf> {
    hjkl_xdg::config_dir("hrdr").ok()
}

/// Path to the user config file (`~/.config/hrdr/config.toml`), if `HOME` is set.
pub fn config_file_path() -> Option<std::path::PathBuf> {
    Some(config_dir()?.join("config.toml"))
}

/// Read the config TOML file and deserialize it into `T`. Returns `None` when
/// the file is missing or unreadable.
/// Every hard problem in the config file at `path` — a parse failure (which
/// includes a key no layer of hrdr knows, since the schema denies unknown
/// fields) and every out-of-range value. Empty when the file is absent, or
/// wholly valid.
///
/// [`AgentConfig::load_diagnosed`] is the same check against the file at the
/// default location; this one takes a path, for a caller validating a file it
/// names rather than the user's own. Env layering, and the cross-field checks
/// that need the merged result, are deliberately not run here — this answers
/// "would hrdr refuse THIS file?", nothing more.
pub fn config_file_errors(path: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let style = text
        .parse::<toml::Table>()
        .as_ref()
        .map(diagnostic_path_style)
        .unwrap_or(true);
    match toml::from_str::<FileConfig>(&text) {
        Ok(fc) => fc.validate(style),
        Err(e) => vec![format!(
            "{}: could not parse config file: {e}",
            hrdr_tools::display_path(path, style)
        )],
    }
}

pub fn read_config_file<T: serde::de::DeserializeOwned>() -> Option<T> {
    let path = config_file_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    toml::from_str(&text).ok()
}

// ── Config loading (file + env) ─────────────────────────────────────────────

impl AgentConfig {
    /// Load config with precedence: env > `~/.config/hrdr/config.toml` > built-in
    /// defaults. Lenient: any invalid value (a malformed file, an out-of-range
    /// number) is dropped and its default kept — see [`load_diagnosed`] to also
    /// receive the diagnostics. Does NOT auto-write a config file when missing.
    ///
    /// [`load_diagnosed`]: Self::load_diagnosed
    pub fn load() -> Self {
        Self::load_diagnosed().0
    }

    /// Like [`load`](Self::load) but returns an error listing every hard problem
    /// (a config-file value out of range, a malformed file, an incompatible
    /// pair) — accumulated into one message — so a caller that should refuse to
    /// run can. `Ok` when the file is absent or wholly valid. Env-var warnings
    /// are *not* errors; reach for [`load_diagnosed`](Self::load_diagnosed) to
    /// see those.
    pub fn load_checked() -> Result<Self> {
        let (cfg, diags) = Self::load_diagnosed();
        match diags.error_message() {
            Some(msg) => bail!(msg),
            None => Ok(cfg),
        }
    }

    /// Reload using the active config's path style for diagnostics, even when
    /// the incoming file requests a different style. Successful loads keep the
    /// incoming setting.
    pub fn reload_checked(unix_style_paths: bool) -> Result<Self> {
        let (cfg, diags) = Self::load_diagnosed_with_style(Some(unix_style_paths));
        match diags.error_message() {
            Some(msg) => bail!(msg),
            None => Ok(cfg),
        }
    }

    /// The one loader [`load`](Self::load) and [`load_checked`](Self::load_checked)
    /// delegate to: merge defaults ← file ← env and return the config alongside
    /// every problem found. Infallible — the config is always the best-effort
    /// merge (a rejected value keeps its default) — leaving the caller to decide
    /// what a hard [error](ConfigDiagnostics::errors) (refuse to start) versus a
    /// [warning](ConfigDiagnostics::warnings) (report and continue) should do.
    pub fn load_diagnosed() -> (Self, ConfigDiagnostics) {
        Self::load_diagnosed_with_style(None)
    }

    fn load_diagnosed_with_style(diagnostic_style: Option<bool>) -> (Self, ConfigDiagnostics) {
        let mut cfg = Self::default();
        let mut diags = ConfigDiagnostics::default();
        // Read + parse the file directly (not via `read_config_file`, which folds a
        // parse error into "no file"): a malformed config is a diagnostic, not
        // silence. A missing/unreadable file is genuinely absent — no error.
        let file_spec = match config_file_path()
            .and_then(|p| std::fs::read_to_string(&p).ok().map(|text| (p, text)))
        {
            Some((path, text)) => {
                let style = diagnostic_style.unwrap_or_else(|| {
                    text.parse::<toml::Table>()
                        .as_ref()
                        .map(diagnostic_path_style)
                        .unwrap_or(true)
                });
                match toml::from_str::<FileConfig>(&text) {
                    Ok(fc) => {
                        // Reject invalid fields but apply the rest for a complete report.
                        diags.errors.extend(fc.validate(style));
                        let spec = fc.model.clone();
                        cfg.apply_file(fc);
                        spec
                    }
                    Err(e) => {
                        diags.errors.push(format!(
                            "{}: could not parse config file: {e}",
                            hrdr_tools::display_path(&path, style)
                        ));
                        None
                    }
                }
            }
            None => None,
        };
        // Env overrides are warnings: an invalid one is reported and the current
        // value kept.
        diags.warnings.extend(cfg.apply_env());
        // ONE key, layered by precedence: `$HRDR_MODEL` over config.toml's `model`.
        // A `provider://model` names the whole identity; a bare id is that model on
        // the provider in effect — which, here, is whatever the layer below settled
        // (the `local` default, until the CLI edge folds in the last-used identity).
        let env_spec = match env_model_spec_result() {
            Ok(spec) => spec,
            Err(warning) => {
                diags.warnings.push(warning);
                None
            }
        };
        for spec in [file_spec, env_spec].into_iter().flatten() {
            // A `provider://` here is the INTERACTIVE chain's business (the model you
            // last used on that provider, else its declared one). The CLI edge settles
            // it against the last-used store; a config that cannot be answered at all
            // simply leaves the identity as it was, and the CLI reports it.
            if let Some(reference) = spec
                .apply(&cfg.model)
                .or_else(|| model_for_provider(spec.provider()?, &cfg).ok())
            {
                cfg.model = reference;
            }
        }
        // Cross-field checks run on the merged result (both halves may come from
        // the file), so they join the hard errors.
        diags.errors.extend(cfg.validate_semantics());
        (cfg, diags)
    }

    /// Layer file values over the current config. The identity's one key
    /// (`model = "provider://model"`) is picked up by
    /// [`load_checked`](Self::load_checked) and applied there, since it layers
    /// against the environment.
    pub(crate) fn apply_file(&mut self, fc: FileConfig) {
        if let Some(v) = fc.unix_style_paths {
            self.unix_style_paths = v;
        }
        if let Some(v) = fc.api_key {
            self.api_key = Some(v);
        }
        if let Some(v) = fc.temperature {
            self.temperature = Some(v);
        }
        if let Some(v) = fc.context_window {
            self.context_window = Some(v);
        }
        if let Some(v) = fc.max_tokens {
            self.max_tokens = Some(v);
        }
        if let Some(v) = fc.top_p {
            self.top_p = Some(v);
        }
        if let Some(v) = fc.seed {
            self.seed = Some(v);
        }
        if !fc.stop.is_empty() {
            self.stop = fc.stop;
        }
        if let Some(v) = fc.stream_usage {
            self.stream_usage = v;
        }
        if let Some(v) = fc.request_timeout {
            self.request_timeout = Some(v);
        }
        if let Some(v) = fc.goal_nudge_timeout_secs {
            self.goal_nudge_timeout_secs = Some(v);
        }
        if let Some(v) = fc.retention_session_compress_after {
            self.retention_session_compress_after = Some(v);
        }
        if let Some(v) = fc.retention_session_purge_after {
            self.retention_session_purge_after = Some(v);
        }
        if let Some(v) = fc.retention_subagent_compress_after {
            self.retention_subagent_compress_after = Some(v);
        }
        if let Some(v) = fc.retention_subagent_purge_after {
            self.retention_subagent_purge_after = Some(v);
        }
        if let Some(v) = fc.retention_command_purge_after {
            self.retention_command_purge_after = Some(v);
        }
        if let Some(v) = fc.retention_sweep_start_after {
            self.retention_sweep_start_after = Some(v);
        }
        if let Some(v) = fc.retention_sweep_idle_after {
            self.retention_sweep_idle_after = Some(v);
        }
        if let Some(v) = fc.retention_sweep_interval {
            self.retention_sweep_interval = Some(v);
        }
        if let Some(v) = fc.retention_purge_named_sessions {
            self.retention_purge_named_sessions = v;
        }
        if let Some(v) = fc.retention_keep_recent {
            self.retention_keep_recent = v;
        }
        if let Some(v) = fc.prompt_cache_ttl {
            self.prompt_cache_ttl = Some(v);
        }
        if let Some(v) = fc.max_cost {
            self.max_cost = Some(v);
        }
        if let Some(v) = fc.allow_unpriced {
            self.allow_unpriced = v;
        }
        if let Some(v) = fc.subagents {
            self.subagents = v;
        }
        if let Some(v) = fc.memory {
            self.memory = v;
        }
        if let Some(v) = fc.session_messaging {
            self.session_messaging = v;
        }
        if let Some(v) = fc.peer_listen_addr {
            self.peer_listen_addr = Some(v);
        }
        if let Some(v) = fc.ask_user {
            self.ask_user = v;
        }
        if let Some(v) = fc.max_ask_options {
            self.max_ask_options = v;
        }
        if let Some(v) = fc.session_naming {
            // Unknown values are refused by `FileConfig::validate`; if one ever
            // reaches here (an env overlay, a programmatic caller), keep the
            // default rather than propagating nonsense.
            self.session_naming = SessionNaming::from_config(&v).unwrap_or_default();
        }
        if let Some(v) = fc.memory_dir {
            self.memory_dir = Some(PathBuf::from(v));
        }
        if let Some(v) = fc.subagent_model {
            self.subagent_model = Some(v);
        }
        if !fc.subagent.is_empty() {
            self.subagent_profiles = fc.subagent;
        }
        if let Some(v) = fc.effort {
            self.effort = Some(v);
        }
        if let Some(v) = fc.auto_compact {
            self.auto_compact = v;
        }
        if let Some(v) = fc.compaction_reserved {
            self.compaction_reserved = v;
        }
        if let Some(v) = fc.auto_compact_size {
            self.auto_compact_size = Some(v);
        }
        if let Some(v) = fc.max_readonly_subagents {
            self.max_readonly_subagents = v;
        }
        if let Some(v) = fc.max_write_subagents {
            self.max_write_subagents = v;
        }
        if let Some(v) = fc.max_attachment_bytes {
            self.max_attachment_bytes = Some(v);
        }
        if let Some(v) = fc.sandbox {
            self.sandbox = v;
        }
        if let Some(wrap) = fc.wrap_tool_results {
            self.wrap_tool_results = wrap;
        }
        if !fc.sandbox_writable_roots.is_empty() {
            self.sandbox_writable_roots = fc
                .sandbox_writable_roots
                .into_iter()
                .map(PathBuf::from)
                .collect();
        }
        if !fc.providers.is_empty() {
            // Rekey by the canonical name: `[providers.anthropic]` IS `claude`'s
            // table, and every lookup arrives already folded.
            self.providers = canonical_providers(fc.providers);
        }
        if !fc.guardrails.is_empty() {
            self.guardrails = fc.guardrails;
        }
        if !fc.hooks.is_empty() {
            self.hooks = fc.hooks;
        }
        if let Some(to) = fc.tool_output {
            if let Some(v) = to.max_lines {
                self.tool_max_lines = v;
            }
            if let Some(v) = to.max_bytes {
                self.tool_max_bytes = v;
            }
        }
        if let Some(v) = fc.compaction_tail_turns {
            self.compaction_tail_turns = v;
        }
        if let Some(v) = fc.preserve_recent_tokens {
            self.preserve_recent_tokens = v;
        }
        if !fc.mcp.is_empty() {
            self.mcp = fc.mcp;
        }
        if !fc.peers.is_empty() {
            self.peers = fc.peers;
        }
        if let Some(hub) = fc.hub {
            self.hub = hub;
        }
        if let Some(v) = fc.prompt_cache {
            self.prompt_cache = Some(v);
        }
        if let Some(l) = fc.lsp {
            // `mode` wins over the legacy `enabled`; `FileConfig::validate`
            // already refused a pair that disagrees, and an unknown spelling
            // never reaches here from a config file. (An unvalidated caller —
            // a test building `FileConfig` by hand — just keeps the current
            // mode.)
            if let Some(mode) = l.mode.as_deref().and_then(LspMode::from_config) {
                self.lsp = mode;
            } else if let Some(enabled) = l.enabled {
                self.lsp = legacy_lsp_mode(enabled);
            }
            if l.wait_secs.is_some() {
                self.lsp_wait_secs = l.wait_secs;
            }
            if let Some(secs) = l.idle_secs {
                self.lsp_idle_secs = secs;
            }
            if !l.servers.is_empty() {
                self.lsp_servers = l.servers;
            }
        }
    }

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

// ── Sandbox mode derivation ─────────────────────────────────────────────────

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
    ("HRDR_MAX_READONLY_SUBAGENTS", |c, v| {
        let n: usize = env_parse(v, "a whole number ≥ 1")?;
        if n == 0 {
            return Err(
                "must be at least 1 (0 would refuse every read-only sub-agent)".to_string(),
            );
        }
        c.max_readonly_subagents = n;
        Ok(())
    }),
    ("HRDR_MAX_WRITE_SUBAGENTS", |c, v| {
        let n: usize = env_parse(v, "a whole number ≥ 1")?;
        if n == 0 {
            return Err(
                "must be at least 1 (0 would refuse every write-capable sub-agent)".to_string(),
            );
        }
        c.max_write_subagents = n;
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
        // 0 is the documented "disable the timeout" sentinel — accepted.
        c.request_timeout = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
        Ok(())
    }),
    ("HRDR_GOAL_NUDGE_TIMEOUT_SECS", |c, v| {
        // 0 is the documented "disable mid-turn reminders" sentinel — accepted.
        c.goal_nudge_timeout_secs = Some(env_parse(v, "a whole number of seconds (0 disables)")?);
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

// ── Cache-mode / endpoint helpers ───────────────────────────────────────────

/// Resolve the prompt-cache `setting` (`off`/`on`/`ephemeral`/`auto`; `None` =
/// `auto`) against the endpoint into a concrete [`CacheMode`].
///
/// `auto` enables `cache_control` breakpoints **only for endpoints that consume
/// them safely**:
/// - **OpenRouter**, which normalizes the marker and strips it for models that
///   don't accept it.
/// - **Anthropic's own host** (`api.anthropic.com`), which hrdr talks to over the
///   **native Messages API** — where `cache_control` is the real caching lever.
///
/// Detection here is **host-only** (`is_anthropic_native`), so Command Code's
/// Claude models — routed per model to `/messages` — do **not** auto-enable
/// caching; set `prompt_cache = "on"` explicitly if desired.
///
/// It stays **off** for every other endpoint because sending an unknown
/// `cache_control` field is not universally safe:
/// - **OpenAI, Groq, xAI** reject it with a `400` (strict field validation), so
///   a blanket default would break every request.
/// - **DeepSeek, Gemini, OpenAI, Groq, xAI** already cache automatically, so the
///   marker buys nothing.
/// - local servers may reject the content-parts form.
///
/// Force it anywhere with `prompt_cache = "on"` (the caller's responsibility to
/// know the endpoint accepts it).
pub fn resolve_cache_mode(setting: Option<&str>, base_url: &str) -> CacheMode {
    use hrdr_llm::CacheMode;
    match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("off") | Some("none") | Some("false") | Some("no") => CacheMode::Off,
        Some("on") | Some("ephemeral") | Some("true") | Some("yes") => CacheMode::Ephemeral,
        _ if is_openrouter(base_url) || is_anthropic_native(base_url) => CacheMode::Ephemeral,
        _ => CacheMode::Off,
    }
}

/// Whether `base_url` is Anthropic's own host — hrdr speaks the native Messages
/// API there, so `cache_control` breakpoints actually cache (unlike the
/// OpenAI-compat endpoint, which drops them). The host-matching itself belongs to
/// hrdr-llm, which decides the wire protocol; this only names what that decision
/// means for caching.
///
/// Host-only, not model-aware: Command Code's Claude models are routed to
/// `/messages` per model, but `auto` cache mode stays **off** there (an explicit
/// `prompt_cache = "on"` still works).
pub(crate) fn is_anthropic_native(base_url: &str) -> bool {
    is_anthropic_backend(base_url)
}

/// Whether `base_url` points at a server on this machine (or an explicitly
/// keyless one): a local `llama-server` / `infr serve` / vLLM needs no
/// credential, so having none there is normal and a probe is worth making.
///
/// A *remote* endpoint with no credential is the opposite: the request is
/// guaranteed to 401, and the 401 says nothing about whether the endpoint is up.
///
/// The host-matching itself belongs to hrdr-llm, which also uses it to decide
/// request shape (an OpenAI routing hint means nothing to a local server); this
/// only names what that decision means for credentials.
pub fn is_local_endpoint(base_url: &str) -> bool {
    hrdr_llm::is_local_host(base_url)
}

/// Whether `base_url` points at OpenRouter — the one endpoint hrdr enables
/// `cache_control` for in `auto` mode (it accepts the marker for the models that
/// benefit and strips it for the rest). Also matches a custom provider pointed
/// at OpenRouter.
pub(crate) fn is_openrouter(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

// ── Config file persistence ─────────────────────────────────────────────────

/// Set `key = value` in the user config file (creating it if needed), preserving
/// existing keys, ordering, and comments. Returns the file path.
///
/// Errors (and changes nothing on disk) when the existing file is not valid
/// TOML — see `persist_setting_at`.
pub fn persist_setting(
    key: &str,
    value: ConfigValue,
    unix_style_paths: bool,
) -> Result<std::path::PathBuf> {
    let path =
        config_file_path().ok_or_else(|| anyhow::anyhow!("no HOME to locate the config file"))?;
    persist_setting_at(&path, key, value, unix_style_paths)?;
    Ok(path)
}

/// Remove `key` from the user config file (if present). Returns the file path.
///
/// Errors (and changes nothing on disk) when the existing file is not valid
/// TOML — see `remove_setting_at`.
pub fn remove_setting(key: &str, unix_style_paths: bool) -> Result<std::path::PathBuf> {
    let path =
        config_file_path().ok_or_else(|| anyhow::anyhow!("no HOME to locate the config file"))?;
    remove_setting_at(&path, key, unix_style_paths)?;
    Ok(path)
}

/// [`persist_setting`] against an explicit path — the whole read-modify-write,
/// run under the cross-process config lock.
///
/// The lock is taken *before* the read and held past the rename, so a second
/// process re-reads the file the first one wrote instead of overwriting a stale
/// snapshot (the lost-update this used to have). Contention is bounded: see
/// [`StoreLock::acquire`](crate::store_lock::StoreLock::acquire), which retries
/// briefly and then errors rather than blocking forever.
pub(crate) fn persist_setting_at(
    path: &std::path::Path,
    key: &str,
    value: ConfigValue,
    unix_style_paths: bool,
) -> Result<()> {
    let _lock = lock_config(path, unix_style_paths)?;
    let mut doc = read_config_doc(path, unix_style_paths)?;
    match value {
        ConfigValue::Str(s) => doc[key] = toml_edit::value(s),
        ConfigValue::Bool(b) => doc[key] = toml_edit::value(b),
        ConfigValue::Float(f) => doc[key] = toml_edit::value(f),
        ConfigValue::Int(i) => doc[key] = toml_edit::value(i),
    }
    write_config_doc(path, &doc, unix_style_paths)
}

/// [`remove_setting`] against an explicit path, under the same lock and with the
/// same malformed-file refusal as [`persist_setting_at`].
pub(crate) fn remove_setting_at(
    path: &std::path::Path,
    key: &str,
    unix_style_paths: bool,
) -> Result<()> {
    let _lock = lock_config(path, unix_style_paths)?;
    let mut doc = read_config_doc(path, unix_style_paths)?;
    doc.remove(key);
    write_config_doc(path, &doc, unix_style_paths)
}

/// Take the cross-process write lock for the config file, creating its parent
/// directory first (the lock is a sibling file, so the directory must exist).
fn lock_config(
    path: &std::path::Path,
    unix_style_paths: bool,
) -> Result<crate::store_lock::StoreLock> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "creating {}",
                hrdr_tools::display_path(parent, unix_style_paths)
            )
        })?;
    }
    crate::store_lock::StoreLock::acquire(
        path,
        crate::store_lock::StoreKind::SmallFileRewrite,
        unix_style_paths,
    )
}

/// Parse the config file into an editable document, preserving comments and
/// ordering.
///
/// A missing file yields an empty document — that is how the first
/// `/theme`-style command creates one. Anything else is an **error**, never a
/// silently-empty document: a file we could not read or could not parse may
/// still hold every setting the user wrote, and returning a default here is what
/// let the next write erase it. The malformed file is copied to a `.bak` sibling
/// as a safety net, but the original is left exactly as it was and the caller is
/// told to fix it.
pub(crate) fn read_config_doc(
    path: &std::path::Path,
    unix_style_paths: bool,
) -> Result<toml_edit::DocumentMut> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(toml_edit::DocumentMut::default());
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "reading config file {}",
                    hrdr_tools::display_path(path, unix_style_paths)
                )
            });
        }
    };
    match content.parse::<toml_edit::DocumentMut>() {
        Ok(doc) => Ok(doc),
        Err(e) => {
            // Keep a copy so a hand-mangled file is still recoverable, then
            // refuse: overwriting it with a default document would drop every
            // setting it holds.
            let backup = hrdr_llm::sibling_with_suffix(path, ".bak");
            let saved = std::fs::copy(path, &backup).is_ok();
            let note = if saved {
                format!(
                    " (a copy was saved to {})",
                    hrdr_tools::display_path(&backup, unix_style_paths)
                )
            } else {
                String::new()
            };
            Err(anyhow::anyhow!(
                "config file {} is not valid TOML: {e}{note} — refusing to overwrite it; \
                 fix or remove the file and retry",
                hrdr_tools::display_path(path, unix_style_paths)
            ))
        }
    }
}

/// The `.bak` sibling a malformed config is copied to before we refuse to write.
/// Write `doc` over `path` atomically: build it in a unique sibling temp file,
/// then rename that onto the target.
///
/// The temp is created owner-only from the start ([`hrdr_llm::owner_only_options`],
/// `0600` on unix), like every other hrdr-owned store: `config.toml` can hold an
/// inline `api_key` (a `[providers.*]` entry or the legacy top-level key), so a
/// plain umask-default write renamed over the target would silently widen a
/// user's `chmod 600` back to `0644`.
///
/// The temp name comes from [`hrdr_llm::unique_sibling_path`] (PID + a
/// process-wide counter), so two writers racing on the same config never build
/// their new contents in the same scratch file — a fixed `.tmp` name let one
/// writer's half-written bytes get renamed into place by the other.
pub(crate) fn write_config_doc(
    path: &std::path::Path,
    doc: &toml_edit::DocumentMut,
    unix_style_paths: bool,
) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "creating {}",
                hrdr_tools::display_path(parent, unix_style_paths)
            )
        })?;
    }
    hrdr_llm::write_atomic(path, doc.to_string().as_bytes()).with_context(|| {
        format!(
            "writing {}",
            hrdr_tools::display_path(path, unix_style_paths)
        )
    })
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_config_toml(doc: &str) {
    let _ = provider_alias_collision_error(doc, std::path::Path::new("config.toml"));
    if let Ok(fc) = toml::from_str::<FileConfig>(doc) {
        let _ = fc.validate(true);
        let _ = fc.validate(false);
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        let _ = cfg.validate_semantics();
    }
}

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

#[cfg(test)]
mod cache_mode_tests {
    use super::*;

    /// The `auto` branch's Anthropic arm, pinned end to end. It is decided by
    /// hrdr-llm's backend detection (host-keyed), so the assertions below are the
    /// only thing that would notice if that seam stopped agreeing with what
    /// `is_anthropic_native` promises — `cache_control` breakpoints emitted only
    /// where the native Messages API will actually honour them.
    #[test]
    fn auto_enables_caching_on_the_anthropic_backend_only() {
        // Anthropic's own host, and a subdomain of it: native Messages API → on.
        assert_eq!(
            resolve_cache_mode(None, "https://api.anthropic.com/v1"),
            CacheMode::Ephemeral
        );
        assert_eq!(
            resolve_cache_mode(Some("auto"), "https://eu.anthropic.com/v1"),
            CacheMode::Ephemeral
        );
        assert!(is_anthropic_native("https://api.anthropic.com/v1"));

        // An OpenAI-compat gateway is not the Anthropic backend even when it
        // serves Claude models: the marker would be rejected or ignored → off.
        assert_eq!(
            resolve_cache_mode(None, "https://api.together.xyz/v1"),
            CacheMode::Off
        );
        assert_eq!(
            resolve_cache_mode(Some("auto"), "http://localhost:1234/v1"),
            CacheMode::Off
        );
        assert!(!is_anthropic_native("https://api.together.xyz/v1"));

        // DeepSeek caches automatically with no `cache_control` support — the
        // marker buys nothing, so the deliberate answer is `Off`: nothing sent.
        assert_eq!(
            resolve_cache_mode(None, "https://api.deepseek.com"),
            CacheMode::Off
        );

        // A lookalike host must not satisfy the `.anthropic.com` suffix check.
        assert_eq!(
            resolve_cache_mode(None, "https://notanthropic.com/v1"),
            CacheMode::Off
        );
    }
}

#[cfg(test)]
mod env_source_tests {
    use super::*;

    /// `api_key_env_source` reports the variable name only when the effective key
    /// is genuinely environment-sourced: `key_env` set to a variable that exists,
    /// and no inline key shadowing it. Uses `PATH` (always set) for the positive
    /// case and an unset name for the negative — no environment mutation, so this
    /// is hermetic and parallel-safe.
    #[test]
    fn api_key_env_source_reports_only_an_env_sourced_key() {
        let mut p = builtin_provider("openai").expect("built-in openai");

        // key_env → a set variable, no inline key: reported by its name.
        p.api_key = None;
        p.key_env = Some("PATH".to_string());
        assert_eq!(api_key_env_source(&p), Some("PATH".to_string()));

        // An inline key wins over the environment → not env-sourced.
        p.api_key = Some("sk-inline".to_string());
        assert_eq!(api_key_env_source(&p), None);

        // key_env naming an UNSET variable → not env-sourced.
        p.api_key = None;
        p.key_env = Some("HRDR_DEFINITELY_UNSET_VAR_XYZ".to_string());
        assert_eq!(api_key_env_source(&p), None);

        // No key_env at all → None.
        p.key_env = None;
        assert_eq!(api_key_env_source(&p), None);
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    #[test]
    fn config_diagnostic_path_style_preserves_parse_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(r"diagnostics\config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (setting, style) in [
            ("unix_style_paths = true\n", true),
            ("unix_style_paths = false\n", false),
            ("", true),
            ("unix_style_paths = 'false'\n", true),
            ("unix_style_paths = false\nbroken = [\n", true),
        ] {
            let text = format!("{setting}max_tokens = 'C:\\reason\\unchanged'\n");
            std::fs::write(&path, &text).unwrap();
            let reason = toml::from_str::<FileConfig>(&text)
                .err()
                .unwrap()
                .to_string();
            assert_eq!(
                config_file_errors(&path),
                vec![format!(
                    "{}: could not parse config file: {reason}",
                    hrdr_tools::display_path(&path, style)
                )],
                "{text}"
            );
        }
    }

    #[test]
    fn config_diagnostic_path_style_aliases_and_raw_roots() {
        let path = std::path::Path::new(r"C:\config\config.toml");
        for (setting, style) in [
            ("unix_style_paths = true\n", true),
            ("unix_style_paths = false\n", false),
            ("", true),
            ("unix_style_paths = 'false'\n", true),
        ] {
            let text = format!("{setting}[providers.claude]\n[providers.anthropic]\n");
            let error = provider_alias_collision_error(&text, path).unwrap();
            assert!(error.starts_with(&format!(
                "hrdr: {} defines the same provider twice.",
                hrdr_tools::display_path(path, style)
            )));
            assert!(
                error.contains("[providers.anthropic] and [providers.claude] are both `claude`")
            );
        }
        assert!(
            provider_alias_collision_error("unix_style_paths = false\nbroken = [", path).is_none()
        );
        for style in [true, false] {
            let root = r"relative\root";
            let fc = FileConfig {
                sandbox_writable_roots: vec![
                    root.into(),
                    std::env::current_dir()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                ],
                ..Default::default()
            };
            let label = hrdr_tools::display_path(std::path::Path::new(root), style);
            assert_eq!(
                fc.validate(style),
                vec![format!(
                    "sandbox_writable_roots entries must be absolute paths: {label:?}"
                )]
            );
            assert_eq!(fc.sandbox_writable_roots[0], root);
        }
    }

    #[test]
    fn config_mutation_path_style_create_failure() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("blocked");
        std::fs::write(&parent, b"not a directory").unwrap();
        let path = parent.join("config.toml");
        let reason = std::fs::create_dir_all(&parent).unwrap_err().to_string();
        let doc = toml_edit::DocumentMut::default();
        for style in [true, false] {
            for err in [
                persist_setting_at(
                    &path,
                    "theme",
                    ConfigValue::Str(r"C:\value\unchanged"),
                    style,
                )
                .unwrap_err(),
                remove_setting_at(&path, "theme", style).unwrap_err(),
                write_config_doc(&path, &doc, style).unwrap_err(),
            ] {
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "creating {}: {reason}",
                        hrdr_tools::display_path(&parent, style)
                    )
                );
            }
            assert_eq!(std::fs::read(&parent).unwrap(), b"not a directory");
        }
    }

    #[test]
    fn config_mutation_path_style_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let bytes = b"\xffC:\\reason\\unchanged";
        std::fs::write(&path, bytes).unwrap();
        let reason = std::fs::read_to_string(&path).unwrap_err().to_string();
        for style in [true, false] {
            for err in [
                persist_setting_at(&path, "theme", ConfigValue::Str("dark"), style).unwrap_err(),
                remove_setting_at(&path, "theme", style).unwrap_err(),
            ] {
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "reading config file {}: {reason}",
                        hrdr_tools::display_path(&path, style)
                    )
                );
            }
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn config_mutation_path_style_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::create_dir(&path).unwrap();
        let marker = path.join("kept");
        std::fs::write(&marker, b"unchanged").unwrap();
        let reason = hrdr_llm::write_atomic(&path, b"theme = 'dark'")
            .unwrap_err()
            .to_string();
        let doc = "theme = 'C:\\value\\unchanged'".parse().unwrap();
        for style in [true, false] {
            let err = write_config_doc(&path, &doc, style).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "writing {}: {reason}",
                    hrdr_tools::display_path(&path, style)
                )
            );
            assert_eq!(std::fs::read(&marker).unwrap(), b"unchanged");
        }
    }

    #[test]
    fn config_mutation_path_style_malformed_preserves_bytes_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let backup = hrdr_llm::sibling_with_suffix(&path, ".bak");
        let original = "theme = 'C:\\value\\unchanged'\nC:\\reason\\unchanged = =\n";
        let reason = original
            .parse::<toml_edit::DocumentMut>()
            .unwrap_err()
            .to_string();
        assert!(reason.contains(r"C:\reason\unchanged"));
        std::fs::write(&path, original).unwrap();
        for style in [true, false] {
            let expected = format!(
                "config file {} is not valid TOML: {reason} (a copy was saved to {}) — refusing to overwrite it; fix or remove the file and retry",
                hrdr_tools::display_path(&path, style),
                hrdr_tools::display_path(&backup, style)
            );
            for err in [
                persist_setting_at(&path, "theme", ConfigValue::Str("dark"), style).unwrap_err(),
                remove_setting_at(&path, "theme", style).unwrap_err(),
            ] {
                assert_eq!(err.to_string(), expected);
                assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
                assert_eq!(std::fs::read(&backup).unwrap(), original.as_bytes());
            }
        }
    }

    fn doc_of(path: &std::path::Path) -> toml_edit::DocumentMut {
        std::fs::read_to_string(path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap()
    }

    /// The lost-update this finding is about: two writers doing an unsynchronized
    /// read-modify-write each keep their own snapshot, and the later rename drops
    /// the earlier writer's key. Under the lock every key survives.
    #[test]
    fn concurrent_writers_do_not_lose_each_others_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "existing = \"kept\"\n").unwrap();

        let keys = ["theme", "model", "provider", "effort", "todo_ttl", "temp"];
        std::thread::scope(|s| {
            for key in keys {
                let path = path.clone();
                s.spawn(move || {
                    persist_setting_at(&path, key, ConfigValue::Str(key), false).unwrap();
                });
            }
        });

        let doc = doc_of(&path);
        for key in keys {
            assert_eq!(
                doc.get(key).and_then(|v| v.as_str()),
                Some(key),
                "writer for '{key}' was lost; file:\n{}",
                std::fs::read_to_string(&path).unwrap()
            );
        }
        assert_eq!(doc["existing"].as_str(), Some("kept"));
    }

    /// A removal is serialized against a concurrent write the same way, and both
    /// effects survive.
    #[test]
    fn concurrent_write_and_remove_both_take_effect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "theme = \"old\"\nkeep = 1\n").unwrap();

        std::thread::scope(|s| {
            let p = path.clone();
            s.spawn(move || persist_setting_at(&p, "model", ConfigValue::Str("m"), false).unwrap());
            let p = path.clone();
            s.spawn(move || remove_setting_at(&p, "theme", false).unwrap());
        });

        let doc = doc_of(&path);
        assert_eq!(doc["model"].as_str(), Some("m"));
        assert!(doc.get("theme").is_none(), "removal was lost");
        assert_eq!(doc["keep"].as_integer(), Some(1));
    }

    /// Two writers must never build their new contents in the same scratch file
    /// (the old fixed `*.toml.tmp`), and a completed write leaves none behind.
    #[test]
    fn temp_paths_are_unique_and_cleaned_up() {
        let path = std::path::Path::new("/cfg/config.toml");
        let a = hrdr_llm::unique_sibling_path(path, "hrdr-tmp");
        let b = hrdr_llm::unique_sibling_path(path, "hrdr-tmp");
        assert_ne!(a, b, "concurrent writers must not share a temp path");
        assert_eq!(a.parent(), path.parent(), "temp must be a sibling");
        assert_ne!(a, path.with_extension("toml.tmp"), "no fixed temp name");

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("config.toml");
        persist_setting_at(&real, "theme", ConfigValue::Str("dark"), false).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "config.toml")
            .collect();
        assert!(
            leftovers.is_empty(),
            "stray files after write: {leftovers:?}"
        );
    }

    /// A settings write must not widen a permission-tightened config: the doc is
    /// built in an owner-only temp (`0600` on unix) and renamed over the target,
    /// so the inode replacement never reverts a user's `chmod 600` back to the
    /// umask-default `0644` (the file can hold an inline `api_key`).
    #[cfg(unix)]
    #[test]
    fn persist_setting_writes_the_config_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        persist_setting_at(&path, "theme", ConfigValue::Str("dark"), false).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "a fresh config must be written 0600");
    }

    /// A malformed config is reported, not reset: the original bytes stay on
    /// disk and a `.bak` copy is left as a safety net.
    #[test]
    fn malformed_config_is_reported_and_left_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "theme = \"solarized\"\nthis is not = = toml\n";
        std::fs::write(&path, original).unwrap();

        let err = persist_setting_at(&path, "theme", ConfigValue::Str("dark"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not valid TOML"), "{err}");
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "the malformed config must be left byte-for-byte intact"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml.bak")).unwrap(),
            original,
            "a recoverable copy must be kept"
        );

        // A removal refuses the same way.
        assert!(remove_setting_at(&path, "theme", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    /// The happy paths still work: a missing file is created, and an existing
    /// file keeps its comments and unrelated keys.
    #[test]
    fn persist_creates_and_preserves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        persist_setting_at(&path, "theme", ConfigValue::Str("dark"), false).unwrap();
        assert_eq!(doc_of(&path)["theme"].as_str(), Some("dark"));

        std::fs::write(&path, "# keep me\nother = true\ntheme = \"dark\"\n").unwrap();
        persist_setting_at(&path, "theme", ConfigValue::Str("light"), false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        assert!(text.contains("other = true"), "{text}");
        assert_eq!(doc_of(&path)["theme"].as_str(), Some("light"));

        remove_setting_at(&path, "theme", false).unwrap();
        assert!(doc_of(&path).get("theme").is_none());
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("# keep me")
        );
    }
}

#[cfg(test)]
mod sandbox_tests {
    use super::*;

    /// Confinement is on unless the user turns it off: an unconfigured session
    /// runs `write`, so writes outside the working directory are refused by
    /// default. `--sandbox none` / `sandbox = "none"` is the opt-out.
    #[test]
    fn agent_config_defaults_to_write_sandbox() {
        let cfg = AgentConfig::default();
        assert_eq!(cfg.sandbox, SandboxMode::Write);
        assert!(cfg.sandbox_writable_roots.is_empty());
        // …and a write-capable agent derives `write` from it, a read-only one
        // `read` — the two rows an unconfigured session can produce.
        assert_eq!(effective_sandbox(cfg.sandbox, false), SandboxMode::Write);
        assert_eq!(effective_sandbox(cfg.sandbox, true), SandboxMode::Read);
        // A `strict` session hands its read-only agents the strict mode, and
        // still floors write-capable ones at `write` — otherwise a strict
        // session could not run a coder at all.
        assert_eq!(
            effective_sandbox(SandboxMode::Jail, true),
            SandboxMode::Jail
        );
        assert_eq!(
            effective_sandbox(SandboxMode::Jail, false),
            SandboxMode::Write
        );
        // `none`/`yolo` is the global opt-out and wins for every agent.
        assert_eq!(
            effective_sandbox(SandboxMode::None, true),
            SandboxMode::None
        );
        assert_eq!(
            effective_sandbox(SandboxMode::None, false),
            SandboxMode::None
        );
    }

    #[test]
    fn unix_style_paths_config() {
        let mut cfg = AgentConfig::default();
        assert!(cfg.unix_style_paths);
        let missing: FileConfig = toml::from_str("").unwrap();
        assert_eq!(missing.unix_style_paths, None);
        cfg.apply_file(missing);
        assert!(cfg.unix_style_paths);
        for value in [false, true] {
            let fc: FileConfig = toml::from_str(&format!("unix_style_paths = {value}")).unwrap();
            assert_eq!(fc.unix_style_paths, Some(value));
            cfg.apply_file(fc);
            assert_eq!(cfg.unix_style_paths, value);
            cfg.apply_file(toml::from_str("").unwrap());
            assert_eq!(cfg.unix_style_paths, value);
            assert_eq!(cfg.clone().unix_style_paths, value);
            assert_eq!(
                crate::delegation::subagent_base_config(&cfg).unix_style_paths,
                value
            );
        }
        for value in ["\"false\"", "1", "[]"] {
            assert!(toml::from_str::<FileConfig>(&format!("unix_style_paths = {value}")).is_err());
        }
    }

    /// The config-file key parses the three spellings, and a misspelling is a
    /// hard TOML error (file values are errors — see the module docs).
    #[test]
    fn sandbox_config_key_parses_and_bad_value_is_a_hard_error() {
        for (text, want) in [
            ("sandbox = \"write\"", SandboxMode::Write),
            ("sandbox = \"read\"", SandboxMode::Read),
            ("sandbox = \"none\"", SandboxMode::None),
        ] {
            let fc: FileConfig = toml::from_str(text).expect("a valid sandbox mode");
            assert_eq!(fc.sandbox, Some(want));
            // …and it layers onto the config.
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert_eq!(cfg.sandbox, want);
        }

        // Unset leaves the default alone.
        let fc: FileConfig = toml::from_str("").unwrap();
        assert_eq!(fc.sandbox, None);
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.sandbox, SandboxMode::Write, "the shipped default");

        // A misspelling never reaches the config: it fails to parse.
        let err = match toml::from_str::<FileConfig>("sandbox = \"wrote\"") {
            Ok(_) => panic!("a misspelled sandbox mode must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("wrote"), "{err}");

        // The extra writable roots come through as paths.
        let fc: FileConfig =
            toml::from_str("sandbox_writable_roots = [\"/home/me/.cargo\"]").unwrap();
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(
            cfg.sandbox_writable_roots,
            vec![PathBuf::from("/home/me/.cargo")]
        );
    }

    /// `session_naming` walks the whole ladder in one pass: the shipped default,
    /// then config.toml (case-insensitive, trimmed), then
    /// `$HRDR_SESSION_NAMING` over the file. `validate` refuses an unknown file
    /// value; an unknown env value is a warning that keeps the current value.
    #[test]
    fn session_naming_config_file_and_env() {
        assert_eq!(AgentConfig::default().session_naming, SessionNaming::Cwd);

        for (text, want) in [
            ("session_naming = \"cwd\"", SessionNaming::Cwd),
            ("session_naming = \"msg\"", SessionNaming::Msg),
            ("session_naming = \" MSG \"", SessionNaming::Msg),
        ] {
            let fc: FileConfig = toml::from_str(text).expect("a valid naming policy");
            assert_eq!(fc.validate(true), Vec::<String>::new(), "{text}");
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert_eq!(cfg.session_naming, want, "{text}");
        }

        // A file value is a deliberate statement: anything else is a hard error
        // naming both accepted spellings.
        let fc: FileConfig = toml::from_str("session_naming = \"first-line\"").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("session_naming"), "{}", errors[0]);
        assert!(errors[0].contains("cwd"), "{}", errors[0]);
        assert!(errors[0].contains("msg"), "{}", errors[0]);

        // An unknown value that bypassed validation keeps the default.
        let mut cfg = AgentConfig::default();
        cfg.apply_file(FileConfig {
            session_naming: Some("bogus".to_string()),
            ..Default::default()
        });
        assert_eq!(cfg.session_naming, SessionNaming::Cwd);

        // The env override wins over the file, and garbage keeps its current value.
        let setter = ENV_SETTERS
            .iter()
            .find(|(n, _)| *n == "HRDR_SESSION_NAMING")
            .map(|(_, f)| *f)
            .expect("HRDR_SESSION_NAMING is wired into ENV_SETTERS");
        let mut cfg = AgentConfig::default();
        setter(&mut cfg, "msg").unwrap();
        assert_eq!(cfg.session_naming, SessionNaming::Msg);
        setter(&mut cfg, " CWD ").unwrap();
        assert_eq!(
            cfg.session_naming,
            SessionNaming::Cwd,
            "trimmed, case-insensitive"
        );
        // Leave a non-default value in place so "keeps the current value" can
        // fail: reverting to the default would otherwise look identical.
        setter(&mut cfg, "msg").unwrap();
        assert_eq!(cfg.session_naming, SessionNaming::Msg);
        let err = setter(&mut cfg, "directory").unwrap_err();
        assert!(err.contains("cwd"), "{err}");
        assert!(err.contains("msg"), "{err}");
        assert_eq!(
            cfg.session_naming,
            SessionNaming::Msg,
            "a bad env value keeps the current value"
        );
    }

    /// `$HRDR_SANDBOX` sets the mode; garbage is a warning that keeps the
    /// current value (env values are warnings, not errors).
    #[test]
    fn hrdr_sandbox_env_sets_mode_and_garbage_warns() {
        let setter = ENV_SETTERS
            .iter()
            .find(|(n, _)| *n == "HRDR_SANDBOX")
            .map(|(_, f)| *f)
            .expect("HRDR_SANDBOX is wired into ENV_SETTERS");

        let mut cfg = AgentConfig::default();
        setter(&mut cfg, "write").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::Write);
        setter(&mut cfg, " READ ").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::Read, "trimmed, case-insensitive");
        setter(&mut cfg, "none").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::None);
        setter(&mut cfg, "jail").unwrap();
        assert_eq!(cfg.sandbox, SandboxMode::Jail);
        // `yolo` and `off` are spellings of `none`, not modes of their own —
        // turning the sandbox off is one behavior, and it renders back as `none`.
        for spelling in ["yolo", "off", "YOLO"] {
            setter(&mut cfg, spelling).unwrap();
            assert_eq!(cfg.sandbox, SandboxMode::None, "{spelling}");
            assert_eq!(
                cfg.sandbox.as_str(),
                "none",
                "{spelling} renders canonically"
            );
        }

        setter(&mut cfg, "write").unwrap();
        let reason = setter(&mut cfg, "wrote").expect_err("garbage is reported");
        assert!(reason.contains("write, read, jail, or none"), "{reason}");
        assert_eq!(
            cfg.sandbox,
            SandboxMode::Write,
            "an unparseable value leaves the mode alone"
        );
    }

    /// A relative extra writable root cannot be matched against canonicalized
    /// paths, so the config file is refused rather than silently mis-scoped.
    ///
    /// The "valid" fixture has to be absolute *for the platform running the
    /// test*: `validate` asks [`std::path::Path::is_absolute`], and a config
    /// file is platform-local, so a drive-letter-less `/abs/ok` is correctly
    /// **not** absolute on Windows. Spelling it per-platform keeps the subject
    /// of the test the rejection of relative roots, not path syntax.
    #[cfg(windows)]
    const ABSOLUTE_ROOT: &str = r"C:\abs\ok";
    #[cfg(not(windows))]
    const ABSOLUTE_ROOT: &str = "/abs/ok";

    #[test]
    fn relative_sandbox_writable_roots_are_rejected() {
        let fc = FileConfig {
            sandbox_writable_roots: vec![
                ABSOLUTE_ROOT.to_string(),
                "relative/path".to_string(),
                "~/.cargo".to_string(),
            ],
            ..Default::default()
        };
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 2, "{errors:?}");
        for entry in ["relative/path", "~/.cargo"] {
            assert!(
                errors.iter().any(|e| e
                    .contains("sandbox_writable_roots entries must be absolute paths")
                    && e.contains(entry)),
                "expected a diagnostic naming {entry}; got {errors:?}"
            );
        }

        // Absolute-only roots pass.
        let fc = FileConfig {
            sandbox_writable_roots: vec![ABSOLUTE_ROOT.to_string()],
            ..Default::default()
        };
        assert!(fc.validate(true).is_empty());
    }

    /// **A key nobody recognises is an error, not a shrug.** Serde ignores
    /// unknown fields by default, so a typo'd or stale key silently did nothing —
    /// the user's setting was simply absent, and the only clue was behaviour that
    /// did not match the file. Every table deserialized from the config now denies
    /// unknown fields, and the parse error names both the bad key and the
    /// alternatives.
    #[test]
    fn an_unknown_config_key_is_a_parse_error() {
        for (toml_text, bad_key) in [
            ("modle = \"claude://x\"\n", "modle"),
            ("[lsp]\nwiat_secs = 2\n", "wiat_secs"),
            (
                "[[hooks]]\nrun = \"x\"\nglob_pattern = \"*.rs\"\n",
                "glob_pattern",
            ),
            ("[tool_output]\nmax_line = 10\n", "max_line"),
        ] {
            let err = match toml::from_str::<FileConfig>(toml_text) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{bad_key} must be rejected"),
            };
            assert!(
                err.contains(bad_key),
                "the error names the offending key: {err}"
            );
        }

        // A valid file still parses — strictness must not reject what it documents.
        assert!(
            toml::from_str::<FileConfig>(
                "model = \"claude://x\"\n[lsp]\nwait_secs = 2\n[[hooks]]\nrun = \"fmt {path}\"\ntimeout_secs = 5\n",
            )
            .is_ok(),
            "documented keys must still parse"
        );
    }

    /// The millisecond spellings are *known* fields kept solely to reject them, so
    /// the message can do the division rather than leaving the user to notice their
    /// two-minute hook timeout had quietly become thirty seconds.
    #[test]
    fn the_millisecond_spellings_are_rejected_with_the_converted_value() {
        let fc: FileConfig =
            toml::from_str("[[hooks]]\nrun = \"x\"\ntimeout_ms = 120000\n").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("hooks.timeout_ms"), "{}", errors[0]);
        assert!(
            errors[0].contains("timeout_secs = 120"),
            "the fix is the message: {}",
            errors[0]
        );

        let fc: FileConfig = toml::from_str("[lsp]\nwait_ms = 2000\n").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("wait_secs = 2"), "{}", errors[0]);

        // Sub-second values still name a usable floor rather than `= 0`.
        let fc: FileConfig = toml::from_str("[lsp]\nwait_ms = 500\n").unwrap();
        assert!(
            fc.validate(true)[0].contains("wait_secs = 1"),
            "{:?}",
            fc.validate(true)
        );
    }

    /// The mode's spellings round-trip, trimmed and case-insensitively, and
    /// `is_enabled` is exactly "not off". `off` is the shipped default.
    #[test]
    fn lsp_mode_parses_and_round_trips() {
        assert_eq!(
            LspMode::default(),
            LspMode::Off,
            "the shipped default is off"
        );
        for mode in [LspMode::Off, LspMode::Auto, LspMode::On] {
            assert_eq!(LspMode::from_config(mode.as_str()), Some(mode));
            assert_eq!(
                LspMode::from_config(&format!(" {} ", mode.as_str().to_uppercase())),
                Some(mode)
            );
            assert_eq!(mode.is_enabled(), mode != LspMode::Off);
        }
        assert_eq!(LspMode::from_config("sometimes"), None);
        assert_eq!(LspMode::from_config(""), None);
    }

    /// `mode` (the new spelling) and `enabled` (the legacy one) are two ways to
    /// say the same half of the policy, so a pair that agrees is accepted and a
    /// pair that disagrees is refused with a message naming both — including
    /// `enabled = true` with `mode = "auto"`, since `enabled` only carries
    /// on/off.
    #[test]
    fn lsp_mode_and_the_legacy_enabled_must_agree() {
        let apply = |toml_text: &str| {
            let fc: FileConfig = toml::from_str(toml_text).unwrap();
            let errors = fc.validate(true);
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            (errors, cfg)
        };

        for (text, mode) in [
            ("[lsp]\nmode = \"off\"\n", LspMode::Off),
            ("[lsp]\nmode = \"auto\"\n", LspMode::Auto),
            ("[lsp]\nmode = \"on\"\n", LspMode::On),
            ("[lsp]\nenabled = true\n", LspMode::On),
            ("[lsp]\nenabled = false\n", LspMode::Off),
            ("[lsp]\nmode = \"on\"\nenabled = true\n", LspMode::On),
            ("[lsp]\nmode = \"off\"\nenabled = false\n", LspMode::Off),
        ] {
            let (errors, cfg) = apply(text);
            assert!(errors.is_empty(), "{text}: {errors:?}");
            assert_eq!(cfg.lsp, mode, "{text}");
        }

        for text in [
            "[lsp]\nmode = \"auto\"\nenabled = true\n",
            "[lsp]\nmode = \"on\"\nenabled = false\n",
            "[lsp]\nmode = \"auto\"\nenabled = false\n",
        ] {
            let (errors, _) = apply(text);
            assert_eq!(errors.len(), 1, "{text}: {errors:?}");
            assert!(errors[0].contains("lsp.enabled"), "{}", errors[0]);
            assert!(errors[0].contains("lsp.mode"), "{}", errors[0]);
        }

        // An unknown spelling is refused like every other file value.
        let (errors, _) = apply("[lsp]\nmode = \"sometimes\"\n");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("lsp.mode"), "{}", errors[0]);
        assert!(
            errors[0].contains("\"off\", \"auto\" or \"on\""),
            "{}",
            errors[0]
        );
    }

    /// An idle window exists only for `auto` with a non-zero `idle_secs`: `off`
    /// has no servers, `on` keeps its pre-warmed ones up, and `0` is the
    /// documented "never stop" sentinel.
    #[test]
    fn lsp_idle_stop_only_applies_to_auto_with_a_window() {
        for (mode, idle, wanted) in [
            (LspMode::Off, 300, None),
            (LspMode::On, 300, None),
            (LspMode::Auto, 0, None),
            (LspMode::Auto, 300, Some(300)),
            (LspMode::Auto, 45, Some(45)),
        ] {
            let cfg = AgentConfig {
                lsp: mode,
                lsp_idle_secs: idle,
                ..AgentConfig::default()
            };
            assert_eq!(
                cfg.lsp_idle_stop(),
                wanted.map(std::time::Duration::from_secs),
                "{mode:?} / {idle}"
            );
        }
    }

    /// Every cell of the decision table: the session default × what the agent
    /// is. Main agents, write sub-agents and revived sub-agents all arrive here
    /// as `read_only = false`; read-only profiles and read-only sub-agents as
    /// `read_only = true` — one shared derivation, no per-caller branch.
    #[test]
    fn effective_sandbox_matches_the_decision_table() {
        // Session `none` is a global opt-out: nothing is confined.
        assert_eq!(
            effective_sandbox(SandboxMode::None, false),
            SandboxMode::None
        );
        assert_eq!(
            effective_sandbox(SandboxMode::None, true),
            SandboxMode::None
        );

        // Session `write`: writers get write confinement, readers read.
        assert_eq!(
            effective_sandbox(SandboxMode::Write, false),
            SandboxMode::Write
        );
        assert_eq!(
            effective_sandbox(SandboxMode::Write, true),
            SandboxMode::Read
        );

        // Session `read`: a write-capable agent floors at `write` (it cannot
        // function under `read`, and its writable roots confine it anyway).
        assert_eq!(
            effective_sandbox(SandboxMode::Read, false),
            SandboxMode::Write
        );
        assert_eq!(
            effective_sandbox(SandboxMode::Read, true),
            SandboxMode::Read
        );

        // The sub-agent rows are those same two inputs: a sub-agent's config is
        // a clone of the base (so `sandbox` is inherited) with `read_only`
        // already final — including a revived sub-agent, which clones the base
        // the same way and takes a write slot.
        let base = AgentConfig {
            sandbox: SandboxMode::Write,
            ..Default::default()
        };
        let write_sub = AgentConfig {
            read_only: false,
            ..base.clone()
        };
        let read_sub = AgentConfig {
            read_only: true,
            ..base.clone()
        };
        let revived = write_sub.clone(); // task_revive: same clone, same derivation
        assert_eq!(
            effective_sandbox(write_sub.sandbox, write_sub.read_only),
            SandboxMode::Write
        );
        assert_eq!(
            effective_sandbox(read_sub.sandbox, read_sub.read_only),
            SandboxMode::Read
        );
        assert_eq!(
            effective_sandbox(revived.sandbox, revived.read_only),
            SandboxMode::Write
        );
    }
}

#[cfg(test)]
mod auto_compact_size_tests {
    use super::*;

    #[test]
    fn auto_compact_size_parses_a_share_and_a_token_count() {
        assert_eq!(
            AutoCompactSize::parse("50%"),
            Ok(AutoCompactSize::Percent(50))
        );
        assert_eq!(
            AutoCompactSize::parse(" 100% "),
            Ok(AutoCompactSize::Percent(100))
        );
        assert_eq!(
            AutoCompactSize::parse("100000"),
            Ok(AutoCompactSize::Tokens(100_000))
        );
        assert_eq!(
            AutoCompactSize::parse(&u32::MAX.to_string()),
            Ok(AutoCompactSize::Tokens(u32::MAX))
        );

        // Both spellings round-trip through the renderer the notices use.
        assert_eq!(AutoCompactSize::Percent(50).as_str(), "50%");
        assert_eq!(AutoCompactSize::Tokens(100_000).as_str(), "100000");

        // A share needs the window; an absolute count does not.
        assert_eq!(
            AutoCompactSize::Percent(50).tokens(Some(200_000)),
            Some(100_000)
        );
        assert_eq!(AutoCompactSize::Percent(50).tokens(None), None);
        assert_eq!(AutoCompactSize::Tokens(120_000).tokens(None), Some(120_000));
        assert_eq!(
            AutoCompactSize::Tokens(120_000).tokens(Some(200_000)),
            Some(120_000)
        );

        // Both file spellings route through the same parser.
        let fc: FileConfig = toml::from_str("auto_compact_size = \"50%\"").unwrap();
        assert_eq!(fc.auto_compact_size, Some(AutoCompactSize::Percent(50)));
        let fc: FileConfig = toml::from_str("auto_compact_size = 100000").unwrap();
        assert_eq!(fc.auto_compact_size, Some(AutoCompactSize::Tokens(100_000)));
    }

    #[test]
    fn auto_compact_size_rejects_anything_else() {
        for value in ["", "0", "0%", "101%", "-1", "50.5%", "1.5", "true", "lots"] {
            let err = AutoCompactSize::parse(value).expect_err(value);
            assert!(
                err.contains("auto_compact_size")
                    && err.contains("\"50%\"")
                    && err.contains("100000"),
                "{value:?}: {err}"
            );
        }

        // The file deserializer refuses the other TOML types with the same text
        // rather than a bare serde "did not match any variant".
        for text in [
            "auto_compact_size = true",
            "auto_compact_size = 1.5",
            // Integral floats stringify to an integer; the deserializer must
            // still refuse the TOML type, not accept 16384.0 as a count.
            "auto_compact_size = 16384.0",
            "auto_compact_size = []",
        ] {
            let err = match toml::from_str::<FileConfig>(text) {
                Ok(_) => panic!("{text} must be refused"),
                Err(e) => e.to_string(),
            };
            assert!(
                err.contains("must be a percentage"),
                "{text}: the parser's own message, not a bare serde variant error: {err}"
            );
        }
    }

    #[test]
    fn auto_compact_size_below_the_floor_is_a_config_error() {
        // Default floor: 16_384.
        let fc: FileConfig = toml::from_str("auto_compact_size = 10000").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("auto_compact_size"), "{}", errors[0]);
        assert!(errors[0].contains("10000"), "{}", errors[0]);
        assert!(errors[0].contains("16384"), "{}", errors[0]);

        // At the floor is legal.
        let fc: FileConfig = toml::from_str("auto_compact_size = 16384").unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));

        // The floor rises with the verbatim tail the summary must keep.
        let fc: FileConfig =
            toml::from_str("preserve_recent_tokens = 20000\nauto_compact_size = 18000").unwrap();
        let errors = fc.validate(true);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("18000"), "{}", errors[0]);
        assert!(errors[0].contains("20000"), "{}", errors[0]);
        assert!(
            errors[0].contains("minimum"),
            "the error names the floor: {}",
            errors[0]
        );

        let fc: FileConfig =
            toml::from_str("preserve_recent_tokens = 20000\nauto_compact_size = 20000").unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
    }

    /// One lock for every test that touches `HRDR_MODEL`: `set_var` is
    /// process-global, and two tests racing on it would see each other's value.
    static HRDR_MODEL_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The warning actually reaches the load diagnostics, not just the parser:
    /// `main` prints these and keeps the configured model.
    #[test]
    fn a_bad_hrdr_model_env_spec_reaches_the_load_warnings() {
        const VAR: &str = "HRDR_MODEL";
        let _lock = HRDR_MODEL_ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let previous = std::env::var_os(VAR);
        // SAFETY: the lock makes this the only thread touching VAR, and nothing
        // else in the process reads it while the lock is held.
        unsafe { std::env::set_var(VAR, "opencode/x") };
        let (_, diags) = AgentConfig::load_diagnosed();
        unsafe {
            match previous {
                Some(value) => std::env::set_var(VAR, value),
                None => std::env::remove_var(VAR),
            }
        }
        assert!(
            diags
                .warnings
                .iter()
                .any(|w| w.contains("HRDR_MODEL=opencode/x")),
            "the load reports it: {:?}",
            diags.warnings
        );
    }

    /// A `$HRDR_MODEL` that is not UTF-8 is reported, not read as "unset" — the
    /// difference between starting on the configured model and silently ignoring
    /// the variable the user set.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_hrdr_model_is_reported_not_read_as_unset() {
        use std::os::unix::ffi::OsStringExt;

        const VAR: &str = "HRDR_MODEL";
        let _lock = HRDR_MODEL_ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let previous = std::env::var_os(VAR);
        // SAFETY: the shared lock makes this the only thread touching VAR.
        unsafe { std::env::set_var(VAR, std::ffi::OsString::from_vec(vec![0xff, b'x'])) };
        let (_, diags) = AgentConfig::load_diagnosed();
        let ignored = super::env_model_spec();
        unsafe {
            match previous {
                Some(value) => std::env::set_var(VAR, value),
                None => std::env::remove_var(VAR),
            }
        }
        assert!(ignored.is_none(), "there is no spec to read");
        assert!(
            diags.warnings.iter().any(|w| w.contains("not valid UTF-8")),
            "the load says why it was ignored: {:?}",
            diags.warnings
        );
    }

    /// A `$HRDR_MODEL` hrdr cannot read is a warning that keeps the configured
    /// model — never a silent start on a different identity.
    #[test]
    fn a_bad_hrdr_model_env_spec_is_reported_not_swallowed() {
        use super::parse_env_model;
        assert_eq!(parse_env_model(None).unwrap(), None);
        assert_eq!(parse_env_model(Some("   ")).unwrap(), None);
        assert!(parse_env_model(Some("zen://x")).is_ok());
        assert!(parse_env_model(Some("kimi-k2")).is_ok());
        let err = parse_env_model(Some("opencode/x")).unwrap_err();
        assert!(err.contains("HRDR_MODEL=opencode/x"), "{err}");
        assert!(
            err.contains("opencode://x"),
            "it says how to write it: {err}"
        );
        assert!(err.contains("keeping the configured model"), "{err}");
    }

    #[test]
    fn env_setter_auto_compact_size_sets_and_reports_bad_values() {
        let setter = ENV_SETTERS
            .iter()
            .find(|(name, _)| *name == "HRDR_AUTO_COMPACT_SIZE")
            .map(|(_, set)| *set)
            .expect("HRDR_AUTO_COMPACT_SIZE is wired into ENV_SETTERS");
        let mut cfg = AgentConfig::default();

        setter(&mut cfg, "50%").unwrap();
        assert_eq!(cfg.auto_compact_size, Some(AutoCompactSize::Percent(50)));

        setter(&mut cfg, "100000").unwrap();
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );

        // Bad spellings warn (an Err the caller turns into a warning) and keep
        // the value already set.
        let err = setter(&mut cfg, "lots").expect_err("bad text warns");
        assert!(err.contains("auto_compact_size"), "{err}");
        assert!(err.contains("\"50%\""), "{err}");
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );

        // Below the floor is refused the same way, naming the floor.
        let err = setter(&mut cfg, "10000").expect_err("below the floor warns");
        assert!(err.contains("10000") && err.contains("16384"), "{err}");
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );

        // And the floor follows preserve_recent_tokens.
        cfg.preserve_recent_tokens = 20_000;
        let err = setter(&mut cfg, "18000").expect_err("below the tail warns");
        assert!(err.contains("18000") && err.contains("20000"), "{err}");
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(100_000))
        );
    }

    #[test]
    fn auto_compact_size_layers_onto_the_config() {
        // Default: unset, so compaction keeps the context-full trigger.
        let mut cfg = AgentConfig::default();
        assert_eq!(cfg.auto_compact_size, None);

        // Config file: either spelling.
        cfg.apply_file(toml::from_str("auto_compact_size = \"50%\"").unwrap());
        assert_eq!(cfg.auto_compact_size, Some(AutoCompactSize::Percent(50)));

        cfg.apply_file(toml::from_str("auto_compact_size = 120000").unwrap());
        assert_eq!(
            cfg.auto_compact_size,
            Some(AutoCompactSize::Tokens(120_000))
        );

        // Environment over the file.
        let setter = ENV_SETTERS
            .iter()
            .find(|(name, _)| *name == "HRDR_AUTO_COMPACT_SIZE")
            .map(|(_, set)| *set)
            .unwrap();
        setter(&mut cfg, "90000").unwrap();
        assert_eq!(cfg.auto_compact_size, Some(AutoCompactSize::Tokens(90_000)));
    }
}

#[cfg(test)]
mod launch_overrides_tests {
    use super::*;

    /// A config reload re-reads the file; the launch flags are layered back on
    /// top, so a value the user typed on the command line survives the edit.
    #[test]
    fn launch_flags_outrank_reloaded_file_values() {
        let mut reloaded = AgentConfig {
            effort: Some("low".to_string()),
            auto_compact: false,
            auto_compact_size: Some(AutoCompactSize::Percent(50)),
            compaction_reserved: 8_000,
            ..Default::default()
        };
        let overrides = LaunchOverrides {
            effort: Some("high".to_string()),
            auto_compact: Some(true),
            auto_compact_size: Some(AutoCompactSize::Tokens(42_000)),
            compaction_reserved: Some(16_384),
        };
        overrides.apply(&mut reloaded);
        assert_eq!(reloaded.effort.as_deref(), Some("high"));
        assert!(reloaded.auto_compact);
        assert_eq!(
            reloaded.auto_compact_size,
            Some(AutoCompactSize::Tokens(42_000))
        );
        assert_eq!(reloaded.compaction_reserved, 16_384);

        // A flag the user did not pass leaves the reloaded value alone.
        LaunchOverrides::default().apply(&mut reloaded);
        assert_eq!(reloaded.effort.as_deref(), Some("high"));
        assert!(reloaded.auto_compact);
    }
}

#[cfg(test)]
mod retention_config_tests {
    use super::*;

    #[test]
    fn toml_parses_every_retention_key() {
        let fc: FileConfig = toml::from_str(
            r#"
            retention_session_compress_after = 100
            retention_session_purge_after = 200
            retention_subagent_compress_after = 300
            retention_subagent_purge_after = 400
            retention_command_purge_after = 450
            retention_sweep_start_after = 500
            retention_sweep_idle_after = 600
            retention_sweep_interval = 700
            retention_purge_named_sessions = true
            retention_keep_recent = 25
            "#,
        )
        .unwrap();
        assert!(fc.validate(true).is_empty());
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.retention_session_compress_after, Some(100));
        assert_eq!(cfg.retention_session_purge_after, Some(200));
        assert_eq!(cfg.retention_subagent_compress_after, Some(300));
        assert_eq!(cfg.retention_subagent_purge_after, Some(400));
        assert_eq!(cfg.retention_command_purge_after, Some(450));
        assert_eq!(cfg.retention_sweep_start_after, Some(500));
        assert_eq!(cfg.retention_sweep_idle_after, Some(600));
        assert_eq!(cfg.retention_sweep_interval, Some(700));
        assert!(cfg.retention_purge_named_sessions);
        assert_eq!(cfg.retention_keep_recent, 25);
    }

    /// Deprecated in 0.22.0 and removed in 0.23.0, so
    /// `deny_unknown_fields` now refuses them as unknown keys — a config still
    /// carrying one is a parse error, not a silent no-op.
    #[test]
    fn deprecated_session_toml_keys_are_unknown_fields() {
        for key in ["session_compress_after", "session_purge_after"] {
            let Err(err) = toml::from_str::<FileConfig>(&format!("{key} = 111")) else {
                panic!("{key} must be rejected");
            };
            assert!(err.to_string().contains("unknown field"), "{key}: {err}");
            assert!(
                err.to_string().contains(key),
                "the error names the offending key: {err}"
            );
        }
    }

    #[test]
    fn env_setters_cover_every_retention_var() {
        let find = |name: &str| {
            ENV_SETTERS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, set)| *set)
                .unwrap_or_else(|| panic!("{name} missing from ENV_SETTERS"))
        };

        let mut cfg = AgentConfig::default();
        find("HRDR_RETENTION_SESSION_COMPRESS_AFTER")(&mut cfg, "101").unwrap();
        find("HRDR_RETENTION_SESSION_PURGE_AFTER")(&mut cfg, "202").unwrap();
        find("HRDR_RETENTION_SUBAGENT_COMPRESS_AFTER")(&mut cfg, "303").unwrap();
        find("HRDR_RETENTION_SUBAGENT_PURGE_AFTER")(&mut cfg, "404").unwrap();
        find("HRDR_RETENTION_COMMAND_PURGE_AFTER")(&mut cfg, "405").unwrap();
        find("HRDR_RETENTION_SWEEP_START_AFTER")(&mut cfg, "505").unwrap();
        find("HRDR_RETENTION_SWEEP_IDLE_AFTER")(&mut cfg, "606").unwrap();
        find("HRDR_RETENTION_SWEEP_INTERVAL")(&mut cfg, "707").unwrap();
        find("HRDR_RETENTION_PURGE_NAMED_SESSIONS")(&mut cfg, "true").unwrap();
        find("HRDR_RETENTION_KEEP_RECENT")(&mut cfg, "0").unwrap();

        assert_eq!(cfg.retention_session_compress_after, Some(101));
        assert_eq!(cfg.retention_session_purge_after, Some(202));
        assert_eq!(cfg.retention_subagent_compress_after, Some(303));
        assert_eq!(cfg.retention_subagent_purge_after, Some(404));
        assert_eq!(cfg.retention_command_purge_after, Some(405));
        assert_eq!(cfg.retention_sweep_start_after, Some(505));
        assert_eq!(cfg.retention_sweep_idle_after, Some(606));
        assert_eq!(cfg.retention_sweep_interval, Some(707));
        assert!(cfg.retention_purge_named_sessions);
        assert_eq!(cfg.retention_keep_recent, 0);

        // Invalid boolean warns and preserves current value.
        assert!(find("HRDR_RETENTION_PURGE_NAMED_SESSIONS")(&mut cfg, "maybe").is_err());
        assert!(cfg.retention_purge_named_sessions);

        // The removed spellings must not sneak back in: the retention variables
        // are read only through `ENV_SETTERS`, so the removed rows are the only
        // way these two names could be picked up.
        for name in ["HRDR_SESSION_COMPRESS_AFTER", "HRDR_SESSION_PURGE_AFTER"] {
            assert!(
                ENV_SETTERS.iter().all(|(n, _)| *n != name),
                "{name} must not be in ENV_SETTERS"
            );
        }
    }

    #[test]
    fn retention_policy_maps_every_field() {
        let default_cfg = AgentConfig::default();
        assert_eq!(
            default_cfg.retention_policy(),
            crate::RetentionPolicy::default()
        );

        let cfg = AgentConfig {
            retention_session_compress_after: Some(10),
            retention_session_purge_after: Some(20),
            retention_subagent_compress_after: Some(30),
            retention_subagent_purge_after: Some(40),
            retention_command_purge_after: Some(50),
            retention_purge_named_sessions: true,
            retention_keep_recent: 7,
            ..Default::default()
        };
        assert_eq!(
            cfg.retention_policy(),
            crate::RetentionPolicy {
                session_compress_after: Some(10),
                session_purge_after: Some(20),
                subagent_compress_after: Some(30),
                subagent_purge_after: Some(40),
                command_purge_after: Some(50),
                purge_named_sessions: true,
                keep_recent: 7,
            }
        );
    }

    /// The live sub-agent window is the purge setting, and the `0`/`None` that
    /// disables the purge means the run is never released.
    #[test]
    fn the_live_subagent_window_is_the_purge_setting_or_never() {
        use std::time::Duration;

        assert_eq!(
            AgentConfig::default().subagent_retention_window(),
            Duration::from_secs(DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER)
        );
        assert_eq!(
            AgentConfig {
                retention_subagent_purge_after: Some(90),
                ..Default::default()
            }
            .subagent_retention_window(),
            Duration::from_secs(90)
        );
        for never in [Some(0), None] {
            assert_eq!(
                AgentConfig {
                    retention_subagent_purge_after: never,
                    ..Default::default()
                }
                .subagent_retention_window(),
                Duration::MAX,
                "a disabled purge ({never:?}) never releases the run"
            );
        }
    }

    /// The finished-command window is the purge setting too, and the `0`/`None`
    /// that disables the purge means the row is never dropped.
    #[test]
    fn the_command_window_is_the_purge_setting_or_never() {
        use std::time::Duration;

        assert_eq!(
            AgentConfig::default().command_retention_window(),
            Duration::from_secs(DEFAULT_RETENTION_COMMAND_PURGE_AFTER)
        );
        assert_eq!(
            AgentConfig {
                retention_command_purge_after: Some(90),
                ..Default::default()
            }
            .command_retention_window(),
            Duration::from_secs(90)
        );
        for never in [Some(0), None] {
            assert_eq!(
                AgentConfig {
                    retention_command_purge_after: never,
                    ..Default::default()
                }
                .command_retention_window(),
                Duration::MAX,
                "a disabled purge ({never:?}) never drops the row"
            );
        }
    }
}

#[cfg(test)]
mod parser_property_tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    fn mutate_toml(seed: &str, rng: &mut Rng) -> String {
        const SNIPPETS: &[&str] = &[
            "model = \"openrouter://deepseek/deepseek-chat\"\n",
            "model = \"://\"\n",
            "auto_compact = true\n",
            "auto_compact = 0.85\n",
            "auto_compact = -1\n",
            "auto_compact_size = \"50%\"\n",
            "auto_compact_size = 100000\n",
            "auto_compact_size = 0\n",
            "auto_compact_size = 1.5\n",
            "context_window = 0\n",
            "context_window = 999999999999999999\n",
            "max_tokens = 0\n",
            "request_timeout = 0\n",
            "temperature = nan\n",
            "temperature = inf\n",
            "sandbox = \"write\"\n",
            "sandbox = \"invalid\"\n",
            "sandbox_writable_roots = [\"relative/path\", \"/abs/path\"]\n",
            "unknown_key = 123\n",
            "[providers.anthropic]\nbase_url = \"https://a.example\"\n",
            "[providers.claude]\nbase_url = \"https://b.example\"\n",
            "[[hooks]]\nrun = \"echo hi\"\ntimeout_ms = 5000\n",
            "[lsp]\nenabled = true\nwait_ms = 2000\n",
            "[tool_output]\nmax_lines = 0\nmax_bytes = 0\n",
            "[[mcp]]\nname = \"s\"\ncommand = \"echo\"\n",
            "[[subagent]]\nname = \"rev\"\nmodel = \"zen://kimi-k2\"\n",
            "theme = \"dark\"\n",
            "=",
            "[",
            "]",
            "\"",
            "\0",
            "🦀",
            "\r\n",
        ];

        let mut lines: Vec<String> = seed.lines().map(String::from).collect();
        let ops = 1 + rng.gen_range(5);
        for _ in 0..ops {
            match rng.gen_range(4) {
                0 => {
                    let pos = rng.gen_range(lines.len() + 1);
                    lines.insert(pos, SNIPPETS[rng.gen_range(SNIPPETS.len())].to_string());
                }
                1 if !lines.is_empty() => {
                    let idx = rng.gen_range(lines.len());
                    lines.remove(idx);
                }
                2 if !lines.is_empty() => {
                    let idx = rng.gen_range(lines.len());
                    let mut chars: Vec<char> = lines[idx].chars().collect();
                    if !chars.is_empty() {
                        let cut = rng.gen_range(chars.len());
                        chars.truncate(cut);
                        lines[idx] = chars.into_iter().collect();
                    }
                }
                _ => {
                    let idx = rng.gen_range(lines.len() + 1);
                    let chunk = SNIPPETS[rng.gen_range(SNIPPETS.len())];
                    if idx < lines.len() {
                        lines[idx].push_str(chunk);
                    } else {
                        lines.push(chunk.to_string());
                    }
                }
            }
        }
        lines.join("\n")
    }

    #[test]
    fn prop_config_toml_and_env_parsers_fuzz() {
        const VALID_SEEDS: &[&str] = &[
            "",
            r#"
model = "openrouter://deepseek/deepseek-chat"
temperature = 0.2
context_window = 128000
max_tokens = 4096
auto_compact = true
auto_compact_size = "75%"
compaction_reserved = 16384
sandbox = "write"
vim = true
theme = "default"
[tool_output]
max_lines = 500
max_bytes = 32768
[lsp]
enabled = true
wait_secs = 2
"#,
            r#"
model = "zen://kimi-k2"
auto_compact = 0.85
auto_compact_size = 64000
request_timeout = 0
[providers.custom]
base_url = "https://api.example.com/v1"
key_env = "CUSTOM_KEY"
remote = true
[[guardrails]]
pattern = "rm -rf"
message = "blocked"
[[hooks]]
run = "rustfmt {path}"
timeout_secs = 15
[[mcp]]
name = "docs"
url = "https://mcp.example.com"
transport = "http"
"#,
        ];

        // Valid seed configs parse with zero validation or semantic errors.
        for (i, seed) in VALID_SEEDS.iter().enumerate() {
            let fc: FileConfig = toml::from_str(seed)
                .unwrap_or_else(|e| panic!("valid seed {i} failed to parse: {e}"));
            assert!(
                fc.validate(true).is_empty(),
                "valid seed {i} failed validation"
            );
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert!(
                cfg.validate_semantics().is_empty(),
                "valid seed {i} failed semantics"
            );
        }

        let mut rng = Rng(0xC04F_1600_0000_000B);

        // Mutated TOML documents: FileConfig parse, validate, apply_file,
        // validate_semantics, and alias-collision detection must never panic.
        for _ in 0..320 {
            let seed = VALID_SEEDS[rng.gen_range(VALID_SEEDS.len())];
            let doc = mutate_toml(seed, &mut rng);
            let _ = provider_alias_collision_error(&doc, std::path::Path::new("config.toml"));
            if let Ok(fc) = toml::from_str::<FileConfig>(&doc) {
                let _ = fc.validate(true);
                let _ = fc.validate(false);
                let mut cfg = AgentConfig::default();
                cfg.apply_file(fc);
                let _ = cfg.validate_semantics();
            }
        }

        // Pure env/scalar parsers & all ENV_SETTERS under adversarial strings.
        const VALUE_TOKENS: &[&str] = &[
            "",
            " ",
            "0",
            "1",
            "-1",
            "50%",
            "0%",
            "100%",
            "101%",
            "255%",
            "256%",
            "100000",
            "4294967295",
            "4294967296",
            "18446744073709551615",
            "true",
            "FALSE",
            "yes",
            "no",
            "on",
            "off",
            "0.0",
            "0.85",
            "NaN",
            "inf",
            "-inf",
            "write",
            "read",
            "jail",
            "none",
            "zen://kimi-k2",
            "://",
            "opencode/x",
            "%",
            "🦀",
            "\0",
        ];

        for _ in 0..320 {
            let n = rng.gen_range(4);
            let mut raw = String::new();
            for _ in 0..n {
                raw.push_str(VALUE_TOKENS[rng.gen_range(VALUE_TOKENS.len())]);
            }

            if let Ok(sz) = AutoCompactSize::parse(&raw) {
                // Round-trip & bounds invariant on AutoCompactSize.
                assert_eq!(AutoCompactSize::parse(&sz.as_str()), Ok(sz));
                match sz {
                    AutoCompactSize::Percent(p) => assert!((1..=100).contains(&p)),
                    AutoCompactSize::Tokens(t) => assert!(t >= 1),
                }
                let _ = sz.tokens(Some(128_000));
                let _ = sz.tokens(Some(u32::MAX));
                let _ = sz.tokens(None);
            }
            let _ = parse_env_bool(&raw);
            let _ = parse_toggle_or_num(&raw);
            let _ = parse_env_model(Some(&raw));

            let mut cfg = AgentConfig::default();
            for (_, setter) in ENV_SETTERS {
                let _ = setter(&mut cfg, &raw);
            }
        }
    }

    #[test]
    fn peer_listen_addr_parses_from_toml_env_and_rejects_invalid_addresses() {
        // Off by default.
        assert_eq!(AgentConfig::default().peer_listen_addr, None);

        // Valid IPv4 and IPv6 addresses parse cleanly and validate with no errors.
        for valid in ["127.0.0.1:9876", "0.0.0.0:9876", "[::1]:9876"] {
            let fc: FileConfig = toml::from_str(&format!("peer_listen_addr = {valid:?}")).unwrap();
            assert!(
                fc.validate(true).is_empty(),
                "expected {valid:?} to be valid"
            );
            let mut cfg = AgentConfig::default();
            cfg.apply_file(fc);
            assert_eq!(cfg.peer_listen_addr.as_deref(), Some(valid));
        }

        // Empty or malformed addresses are rejected by FileConfig::validate.
        for invalid in [
            "",
            "   ",
            "localhost:9876",
            "127.0.0.1",
            "999.999.999.999:80",
        ] {
            let fc: FileConfig =
                toml::from_str(&format!("peer_listen_addr = {invalid:?}")).unwrap();
            let errors = fc.validate(true);
            assert!(
                errors.iter().any(|e| e.contains("peer_listen_addr")),
                "expected validation error for {invalid:?}, got {errors:?}"
            );
        }

        // HRDR_PEER_LISTEN_ADDR env setter accepts valid addresses, clears on empty,
        // and rejects invalid addresses without clobbering the previous value.
        let (_, setter) = ENV_SETTERS
            .iter()
            .find(|(name, _)| *name == "HRDR_PEER_LISTEN_ADDR")
            .expect("HRDR_PEER_LISTEN_ADDR registered in ENV_SETTERS");
        let mut cfg = AgentConfig::default();
        setter(&mut cfg, "127.0.0.1:4567").unwrap();
        assert_eq!(cfg.peer_listen_addr.as_deref(), Some("127.0.0.1:4567"));

        assert!(setter(&mut cfg, "not-a-socket-addr").is_err());
        assert_eq!(cfg.peer_listen_addr.as_deref(), Some("127.0.0.1:4567"));

        setter(&mut cfg, "   ").unwrap();
        assert_eq!(cfg.peer_listen_addr, None);
    }

    #[test]
    fn acp_provider_toml_parses_and_validates_cleanly() {
        let doc = r#"
[providers.my_acp]
kind = "acp"
command = "custom-acp-bin"
args = ["--stdio", "--mode=fast"]
env = { CUSTOM_FLAG = "1", TOKEN = "abc" }
"#;
        let fc: FileConfig = toml::from_str(doc).expect("valid ACP provider TOML parses");
        let errors = fc.validate(true);
        assert!(errors.is_empty(), "expected no errors, got {errors:?}");

        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);

        let resolved = cfg
            .resolve_provider("my_acp")
            .expect("configured ACP provider resolves");
        assert_eq!(resolved.kind, ResolvedProviderKind::Custom);
        assert!(!resolved.remote, "ACP providers never require an API key");
        assert!(resolved.base_url.is_empty());
        assert_eq!(
            provider_auth_state("my_acp", &resolved, Some("parent-key"), Some("")),
            ProviderAuthState::Keyless
        );
        assert_eq!(
            resolve_api_key("my_acp", &resolved, Some("parent-key"), Some("")),
            None
        );

        let spec = resolved.acp.expect("ACP spec populated");
        assert_eq!(spec.name, "my_acp");
        assert_eq!(spec.command, "custom-acp-bin");
        assert_eq!(spec.args, vec!["--stdio", "--mode=fast"]);
        assert_eq!(spec.env.get("CUSTOM_FLAG").map(String::as_str), Some("1"));
        assert_eq!(spec.env.get("TOKEN").map(String::as_str), Some("abc"));

        assert_eq!(cfg.resolve_acp_provider("my_acp"), Some(spec));
    }

    #[test]
    fn acp_provider_validation_rejects_missing_command_and_http_fields() {
        // 1. kind = "acp" missing command.
        let fc: FileConfig = toml::from_str(
            r#"
[providers.broken_acp]
kind = "acp"
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("broken_acp.command")),
            "expected missing command error, got {errs:?}"
        );

        // 2. kind = "acp" rejects base_url, key_env, api_key, api_version, headers.
        let fc: FileConfig = toml::from_str(
            r#"
[providers.bad_http_fields]
kind = "acp"
command = "agy"
base_url = "https://example.invalid/v1"
key_env = "SOME_KEY"
api_key = "secret"
api_version = "2025-01-01"
headers = { "X-Custom" = "value" }
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        for field in ["base_url", "key_env", "api_key", "api_version", "headers"] {
            assert!(
                errs.iter()
                    .any(|e| e.contains(&format!("bad_http_fields.{field}"))),
                "expected validation error for {field}, got {errs:?}"
            );
        }

        // 3. kind = "openai" (default) rejects empty base_url and ACP fields.
        let fc: FileConfig = toml::from_str(
            r#"
[providers.bad_openai]
command = "agy"
args = ["acp"]
env = { FOO = "bar" }
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        for field in ["base_url", "command", "args", "env"] {
            assert!(
                errs.iter()
                    .any(|e| e.contains(&format!("bad_openai.{field}"))),
                "expected validation error for {field}, got {errs:?}"
            );
        }

        // 4. deny_unknown_fields still rejects typos in [providers.<name>].
        assert!(
            toml::from_str::<FileConfig>(
                r#"
[providers.typo_acp]
kind = "acp"
command = "agy"
bogus_key = true
"#
            )
            .is_err(),
            "unknown fields on ProviderConfig must still be rejected"
        );
    }

    #[test]
    fn resolve_provider_resolves_builtin_acp_presets_and_user_shadows_them() {
        let cfg = AgentConfig::default();
        for (name, expected_cmd, expected_args) in [
            ("agy", "agy", vec!["acp"]),
            ("opencode-acp", "opencode", vec!["acp"]),
            ("gemini-acp", "gemini", vec!["--acp"]),
            ("claude-acp", "claude-agent-acp", vec![]),
            ("codex-acp", "codex-acp", vec![]),
        ] {
            let p = cfg
                .resolve_provider(name)
                .unwrap_or_else(|| panic!("built-in ACP preset '{name}' must resolve"));
            assert_eq!(p.kind, ResolvedProviderKind::BuiltIn, "{name}");
            assert!(!p.remote, "{name} must have remote = false");
            assert_eq!(
                provider_auth_state(name, &p, None, None),
                ProviderAuthState::Keyless,
                "{name} must not report Missing auth"
            );
            let spec = p.acp.expect("built-in ACP preset populates acp spec");
            assert_eq!(spec.name, name);
            assert_eq!(spec.command, expected_cmd);
            assert_eq!(spec.args, expected_args);
        }

        // User [providers.agy] shadows the built-in preset cleanly.
        let mut shadowed = AgentConfig::default();
        shadowed.providers.insert(
            "agy".to_string(),
            ProviderConfig {
                kind: Some(ProviderProtocol::Acp),
                command: Some("/custom/bin/agy".to_string()),
                args: vec!["acp".to_string(), "--profile=work".to_string()],
                ..Default::default()
            },
        );
        let p = shadowed
            .resolve_provider("agy")
            .expect("shadowed agy resolves");
        assert_eq!(p.kind, ResolvedProviderKind::Custom);
        let spec = p.acp.expect("shadowed agy has custom ACP spec");
        assert_eq!(spec.command, "/custom/bin/agy");
        assert_eq!(spec.args, vec!["acp", "--profile=work"]);

        // acp_server_specs_in_path combines configured providers with detected
        // installed presets on PATH while letting user config shadow built-ins.
        let bin_dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let make_exec = |dir: &std::path::Path, name: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        #[cfg(windows)]
        let make_exec = |dir: &std::path::Path, name: &str| {
            std::fs::write(dir.join(format!("{name}.exe")), b"").unwrap();
        };
        make_exec(bin_dir.path(), "agy");
        make_exec(bin_dir.path(), "gemini");

        let specs = shadowed.acp_server_specs_in_path(Some(bin_dir.path().as_os_str()));
        assert_eq!(
            specs.len(),
            2,
            "shadowed agy + detected gemini-acp: {specs:?}"
        );
        let agy = specs.iter().find(|s| s.name == "agy").unwrap();
        assert_eq!(agy.command, "/custom/bin/agy");
        let gemini = specs.iter().find(|s| s.name == "gemini-acp").unwrap();
        assert_eq!(gemini.command, "gemini");
    }

    #[test]
    fn each_acp_preset_has_its_default_billing() {
        use crate::acp::{AcpBilling, PROVISIONAL_ACP_BILLING};
        let cfg = AgentConfig::default();
        for (name, billing) in [
            ("claude-acp", AcpBilling::Subscription),
            ("agy", AcpBilling::Subscription),
            ("command-code-acp", AcpBilling::Metered),
            ("opencode-acp", AcpBilling::Metered),
            ("gemini-acp", PROVISIONAL_ACP_BILLING),
            ("codex-acp", PROVISIONAL_ACP_BILLING),
        ] {
            let spec = cfg.resolve_acp_provider(name).expect(name);
            assert_eq!(spec.billing, billing, "{name}");
        }
        assert_eq!(PROVISIONAL_ACP_BILLING, AcpBilling::Metered);

        // A custom ACP provider without `billing` gets the provisional
        // default; one that sets it keeps it.
        let doc = r#"
[providers.mine]
kind = "acp"
command = "my-acp"

[providers.theirs]
kind = "acp"
command = "their-acp"
billing = "subscription"
"#;
        let fc: FileConfig = toml::from_str(doc).unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        assert_eq!(
            cfg.resolve_acp_provider("mine").unwrap().billing,
            PROVISIONAL_ACP_BILLING
        );
        assert_eq!(
            cfg.resolve_acp_provider("theirs").unwrap().billing,
            AcpBilling::Subscription
        );
    }

    #[test]
    fn billing_is_refused_on_an_openai_provider_and_must_be_a_known_kind() {
        let fc: FileConfig = toml::from_str(
            r#"
[providers.http]
base_url = "https://example.invalid/v1"
billing = "metered"
"#,
        )
        .unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("providers.http.billing")),
            "{errs:?}"
        );
        assert!(
            toml::from_str::<FileConfig>("[providers.claude-acp]\nbilling = \"prepaid\"\n")
                .is_err(),
            "an unknown billing kind is refused"
        );
    }

    #[test]
    fn a_billing_only_entry_overrides_a_preset_and_nothing_else() {
        for doc in [
            "[providers.claude-acp]\nbilling = \"metered\"\n",
            "[providers.claude-acp]\nkind = \"acp\"\nbilling = \"metered\"\n",
        ] {
            let fc: FileConfig = toml::from_str(doc).unwrap();
            let errs = fc.validate(true);
            assert!(errs.is_empty(), "{doc}: {errs:?}");
        }

        // The same entry under a name that is no preset is no override.
        let fc: FileConfig =
            toml::from_str("[providers.not-a-preset]\nbilling = \"metered\"\n").unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("not-a-preset.base_url")),
            "{errs:?}"
        );
        let fc: FileConfig =
            toml::from_str("[providers.not-a-preset]\nkind = \"acp\"\nbilling = \"metered\"\n")
                .unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter().any(|e| e.contains("not-a-preset.command")),
            "{errs:?}"
        );

        // An override takes only `billing`.
        let fc: FileConfig = toml::from_str(
            "[providers.claude-acp]\nbilling = \"metered\"\nmodel = \"opus\"\nargs = [\"-v\"]\n",
        )
        .unwrap();
        let errs = fc.validate(true);
        for field in ["model", "args"] {
            assert!(
                errs.iter().any(|e| {
                    e.contains(&format!("providers.claude-acp.{field} cannot be set"))
                        && e.contains("kind = \"openai\"")
                }),
                "{field}: {errs:?}"
            );
        }

        // `kind = "openai"` under a preset name is an HTTP provider, still
        // refused without a `base_url`.
        let fc: FileConfig = toml::from_str("[providers.claude-acp]\nkind = \"openai\"\n").unwrap();
        let errs = fc.validate(true);
        assert!(
            errs.iter()
                .any(|e| e.contains("claude-acp.base_url must be non-empty")),
            "{errs:?}"
        );
    }

    #[test]
    fn a_billing_only_entry_keeps_the_presets_command_and_flips_its_billing() {
        use crate::acp::AcpBilling;
        let fc: FileConfig =
            toml::from_str("[providers.claude-acp]\nbilling = \"metered\"\n").unwrap();
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);

        let resolved = cfg.resolve_provider("claude-acp").expect("resolves");
        assert_eq!(
            resolved.kind,
            ResolvedProviderKind::BuiltIn,
            "still the built-in preset"
        );
        let spec = resolved.acp.expect("ACP spec");
        assert_eq!(spec.command, "claude-agent-acp");
        assert_eq!(spec.billing, AcpBilling::Metered);

        let bin_dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = bin_dir.path().join("claude-agent-acp");
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        std::fs::write(bin_dir.path().join("claude-agent-acp.exe"), b"").unwrap();
        let specs = cfg.acp_server_specs_in_path(Some(bin_dir.path().as_os_str()));
        assert_eq!(specs.len(), 1, "{specs:?}");
        assert_eq!(specs[0].name, "claude-acp");
        assert_eq!(specs[0].command, "claude-agent-acp");
        assert_eq!(specs[0].billing, AcpBilling::Metered);

        // An override does not make a preset that is not installed appear.
        assert!(cfg.acp_server_specs_in_path(None).is_empty());

        // An entry with `command` still replaces the preset.
        let fc: FileConfig = toml::from_str(
            "[providers.claude-acp]\nkind = \"acp\"\ncommand = \"/opt/claude-acp\"\n",
        )
        .unwrap();
        assert!(fc.validate(true).is_empty());
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        let resolved = cfg.resolve_provider("claude-acp").expect("resolves");
        assert_eq!(resolved.kind, ResolvedProviderKind::Custom);
        let spec = resolved.acp.expect("ACP spec");
        assert_eq!(spec.command, "/opt/claude-acp");
        assert_eq!(
            spec.billing,
            crate::acp::PROVISIONAL_ACP_BILLING,
            "a replacement is a custom provider, without the preset's default"
        );
        let specs = cfg.acp_server_specs_in_path(Some(bin_dir.path().as_os_str()));
        assert_eq!(specs.len(), 1, "{specs:?}");
        assert_eq!(specs[0].command, "/opt/claude-acp");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_hub_config() -> HubConfig {
        let key = crate::messaging::InstallKey::generate();
        HubConfig {
            addr: Some("hub.tailnet.ts.net:9877".to_string()),
            public_key: Some(key.public_key_b64()),
            noise_public_key: Some(key.noise_keypair().public_key_b64()),
            fingerprint: None,
            auto_connect: false,
        }
    }

    #[test]
    fn hub_config_validate_accepts_valid_hosts_ipv4_bracketed_ipv6_and_ports() {
        let base = valid_hub_config();
        for addr in [
            "hub.tailnet.ts.net:9877",
            "127.0.0.1:45850",
            "[fd7a::1]:45850",
            "[fd7a:0::1]:1",
            "example.com:65535",
        ] {
            let cfg = HubConfig {
                addr: Some(addr.to_string()),
                ..base.clone()
            };
            assert!(cfg.validate().is_empty(), "{addr:?}: {:?}", cfg.validate());
        }
    }

    #[test]
    fn hub_config_validate_rejects_invalid_hub_addr_with_shared_reason() {
        let base = valid_hub_config();
        let missing_port = format!(
            "hub.addr = {:?} is invalid; missing a port; expected \"host:port\" with port 1..=65535 (e.g. \"hub.tailnet.ts.net:9877\")",
            "hub.tailnet.ts.net"
        );
        for (addr, needle) in [
            ("", "must not be empty"),
            ("   ", "whitespace"),
            ("http://hub:9877", "scheme"),
            ("hub:9877/api", "path"),
            ("hub:9877?x=1", "path"),
            ("hub:9877#frag", "path"),
            ("user@hub:9877", "userinfo"),
            ("hub :9877", "whitespace"),
            ("hub:9877\n", "whitespace"),
            ("fd7a::1:45850", "bracket IPv6 addresses"),
            ("hub\":9877", "invalid character"),
            ("a\\b:9877", "invalid character"),
            ("%2f:9877", "invalid character"),
            ("..:9877", "empty label"),
            ("-:9877", "hyphen"),
            ("hub.tailnet.ts.net", "missing a port"),
            ("hub:0", "range"),
            ("hub:65536", "range"),
            ("hub:abc", "numeric"),
        ] {
            let cfg = HubConfig {
                addr: Some(addr.to_string()),
                ..base.clone()
            };
            let errors = cfg.validate();
            assert_eq!(errors.len(), 1, "{addr:?}: {errors:?}");
            let prefix = format!("hub.addr = {addr:?} is invalid; ");
            assert!(errors[0].starts_with(&prefix), "{addr:?}: {}", errors[0]);
            assert!(errors[0].contains(needle), "{addr:?}: {}", errors[0]);
            if addr == "hub.tailnet.ts.net" {
                assert_eq!(errors[0], missing_port);
            }
        }
    }

    #[test]
    fn hrdr_hub_addr_env_uses_shared_validation_and_clears_on_empty() {
        let (_, setter) = ENV_SETTERS
            .iter()
            .find(|(name, _)| *name == "HRDR_HUB_ADDR")
            .expect("HRDR_HUB_ADDR registered in ENV_SETTERS");
        let mut cfg = AgentConfig::default();
        setter(&mut cfg, "  hub.tailnet.ts.net:9877  ").unwrap();
        assert_eq!(cfg.hub.addr.as_deref(), Some("hub.tailnet.ts.net:9877"));

        setter(&mut cfg, "[fd7a:0::1]:45850").unwrap();
        assert_eq!(cfg.hub.addr.as_deref(), Some("[fd7a::1]:45850"));

        for bad in [
            "hub.tailnet.ts.net",
            "http://hub:9877",
            "fd7a::1:45850",
            "hub:0",
            "hub:abc",
            "hub tailnet:9877",
        ] {
            assert!(setter(&mut cfg, bad).is_err(), "{bad:?} must be rejected");
            assert_eq!(
                cfg.hub.addr.as_deref(),
                Some("[fd7a::1]:45850"),
                "failed env update must not clobber the previous value"
            );
        }

        setter(&mut cfg, "   ").unwrap();
        assert_eq!(cfg.hub.addr, None);
    }
}
