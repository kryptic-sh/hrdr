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
//! documented sentinel for *disable the connect timeout* (see
//! [`AgentConfig::request_timeout`]), `stream_ttfb_timeout_secs = 0` disables
//! the response-header timeout (see [`AgentConfig::stream_ttfb_timeout_secs`]),
//! `stream_idle_timeout_secs = 0` disables the mid-stream idle timeout (see
//! [`AgentConfig::stream_idle_timeout_secs`]), `goal_nudge_timeout_secs = 0` disables
//! mid-turn goal reminders (see [`AgentConfig::goal_nudge_timeout_secs`]),
//! `memory_nudge_timeout_secs = 0` disables mid-turn memory reminders (see
//! [`AgentConfig::memory_nudge_timeout_secs`]),
//! `idle_nudge_timeout_secs = 0` disables idle-wait nudges (see
//! [`AgentConfig::idle_nudge_timeout_secs`]), and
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

use anyhow::{
    Context,
    Result,
    bail,
};

use crate::auth::auth_token;
pub use crate::messaging::{
    PeerConfig,
    PeerTransport,
};
use crate::model_ref::{
    ModelRef,
    ModelSpec,
    ProviderName,
};
use crate::models::model_for_provider;
use crate::oauth::has_oauth_credentials;
use crate::session::SessionNaming;
pub use hrdr_tools::NurtureConfig;

use hrdr_llm::CacheMode;
use hrdr_llm::{
    RetryPolicy,
    is_anthropic_backend,
    url_host,
};
use hrdr_tools::{
    DEFAULT_MAX_ASK_OPTIONS,
    DEFAULT_MAX_OUTPUT,
    DEFAULT_MAX_OUTPUT_LINES,
    SandboxMode,
};

// ── Constants ───────────────────────────────────────────────────────────────

/// Expose the `ask` tool to the interactive main agent by default.
pub const DEFAULT_ASK_USER: bool = true;

/// Turns a completed TODO stays in the agent's list before it ages out.
pub const DEFAULT_TODO_TTL_TURNS: u64 = 5;

/// Seconds between mid-turn goal reminders: how often a long tool-calling turn
/// is prompted to report progress toward the active goal(s).
pub const DEFAULT_GOAL_NUDGE_TIMEOUT_SECS: u64 = 1800;

/// Seconds between mid-turn memory reminders: how often a long tool-calling
/// turn is prompted to save anything durable it learned with `memory_write`.
pub const DEFAULT_MEMORY_NUDGE_TIMEOUT_SECS: u64 = 1800;

/// Seconds a main agent may sit idle waiting on running background work before
/// it is nudged to check on that work (`idle_nudge_timeout_secs`).
pub const DEFAULT_IDLE_NUDGE_TIMEOUT_SECS: u64 = 1800;

/// Default TCP/TLS connect timeout in seconds (`request_timeout`); `0` disables.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 300;

/// Default seconds from sending a streaming chat request to receiving its
/// response headers (`stream_ttfb_timeout_secs`); `0` disables.
pub const DEFAULT_STREAM_TTFB_TIMEOUT_SECS: u64 = 120;

/// Default seconds allowed between streamed body chunks
/// (`stream_idle_timeout_secs`); `0` disables.
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 60;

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

/// Auto-compaction on by default. The *trigger point* is not this toggle: it is
/// the `auto_compact_size` the user configured, or the default share of the
/// model's window ([`DEFAULT_AUTO_COMPACT_PERCENT`]) — or, below
/// [`DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW`] with nothing configured, the
/// context-full trigger from [`AgentConfig::compaction_reserved`].
pub const DEFAULT_AUTO_COMPACT: bool = true;

/// Default token buffer reserved below the context window for the context-full
/// trigger (`context_window − reserved`) — what compaction fires at when no
/// default share applies, or a configured size is clamped, below the floor or has
/// no room — leaving room for the next turn's output. Matches pi's
/// `reserveTokens` default.
pub const DEFAULT_COMPACTION_RESERVED: u32 = 16_384;

/// The share of the context window the unconfigured default `auto_compact_size`
/// fires at, on a model whose window is at least
/// [`DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW`] tokens.
///
/// `auto_compact = false` turns auto-compaction off altogether, and any
/// `auto_compact_size` actually set (`HRDR_AUTO_COMPACT_SIZE`,
/// `--auto-compact-size`, the config key) is used as written instead of this
/// default — `"100%"` in particular clamps to the context-full trigger.
pub const DEFAULT_AUTO_COMPACT_PERCENT: u8 = 70;

/// The smallest context window the default share applies to. Below it a 70% cut
/// would give up too much of a small model's working room, so compaction keeps
/// the context-full trigger (`context_window − compaction_reserved`) there. An
/// `auto_compact_size` the user set is honoured whatever the window.
pub const DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW: u32 = 200_000;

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

mod auto_compact_size;
mod env;
mod file;
mod persist;
mod provider_types;
mod providers;
mod sandbox_notice;
mod tables;
#[cfg(test)]
mod tests;

pub use auto_compact_size::AutoCompactSize;
#[cfg(test)]
pub(crate) use env::ENV_SETTERS;
pub(crate) use env::de_bool_or_num;
#[cfg(feature = "fuzzing")]
pub(crate) use env::fuzz_config_env_scalars;
pub use env::{
    env_model_spec,
    parse_env_bool,
    parse_toggle_or_num,
};
pub(crate) use file::FileConfig;
use file::diagnostic_path_style;
#[cfg(feature = "fuzzing")]
pub(crate) use persist::fuzz_config_toml;
pub use persist::{
    check_config_compat,
    config_dir,
    config_file_errors,
    config_file_path,
    named_model_specs,
    persist_setting,
    read_config_file,
    remove_setting,
};
pub(crate) use persist::{
    read_config_doc,
    write_config_doc,
};
pub use provider_types::{
    ProviderAuthState,
    ProviderConfig,
    ProviderProtocol,
    ResolvedProvider,
    ResolvedProviderKind,
};
pub use providers::{
    BUILTIN_PROVIDERS,
    CHATGPT_CODEX_BASE_URL,
    CHATGPT_DEFAULT_CONTEXT_WINDOW,
    CHATGPT_DEFAULT_MODEL,
    CHATGPT_PROVIDER_ALIASES,
    api_key_env_source,
    builtin_provider,
    canonical_providers,
    is_chatgpt_plan,
    is_chatgpt_provider_name,
    is_codex_oauth,
    is_local_endpoint,
    is_openai_oauth_capable,
    provider_alias_collision_error,
    provider_auth_state,
    provider_gate_policy,
    public_api_key,
    resolve_api_key,
    resolve_api_key_or_public,
    resolve_cache_mode,
    resolve_provider_in,
};
pub(crate) use providers::{
    BuiltinUsageFacts,
    ZEN_PUBLIC_API_KEY,
    builtin_usage_facts,
    provider_auth_state_with,
};
pub(crate) use sandbox_notice::sandbox_notice;
pub(crate) use tables::ToolOutputConfig;
use tables::is_valid_sha256_fingerprint;
pub(crate) use tables::legacy_lsp_mode;
pub use tables::{
    GuardrailConfig,
    HookConfig,
    HubConfig,
    LspFileConfig,
    LspMode,
    LspServerEntry,
    McpServerConfig,
    SubagentProfile,
};

/// Environment variable marking a process descended from an MCP-started
/// session; `hrdr mcp` refuses to start while it is set to a non-zero value.
pub const MCP_SESSION_ENV: &str = "HRDR_MCP_SESSION";

/// Default seconds a detached MCP session owner lingers after its turn ends
/// with no attached client (`mcp_linger_secs`).
pub const DEFAULT_MCP_LINGER_SECS: u64 = 60;

/// Longest accepted `mcp_linger_secs` value: a detached owner lingering longer
/// than a day is almost certainly a typo.
pub const MAX_MCP_LINGER_SECS: u64 = 86_400;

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
    /// Runtime-only validated canonical form of [`cwd`](Self::cwd), set when a
    /// caller (a sub-agent's `resolve_subagent_cwd`, or a restored run's
    /// recorded folder) has already resolved and checked it. When present,
    /// `Agent::new` roots the sandbox policy and `ToolContext::resolved_cwd` at
    /// it without resolving the mutable path again, so a directory swapped for
    /// a link in between cannot move the boundary. Never read from config.
    pub resolved_cwd: Option<PathBuf>,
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
    /// TCP/TLS connect timeout in seconds for model HTTP requests
    /// (`request_timeout`, `HRDR_REQUEST_TIMEOUT`). Default
    /// [`DEFAULT_REQUEST_TIMEOUT_SECS`]; `0` or `None` disables it. Stream
    /// response-header and mid-stream idle deadlines are separate:
    /// [`Self::stream_ttfb_timeout_secs`] and [`Self::stream_idle_timeout_secs`].
    pub request_timeout: Option<u64>,
    /// Seconds from sending a streaming chat request to receiving response
    /// headers (`stream_ttfb_timeout_secs`, `HRDR_STREAM_TTFB_TIMEOUT_SECS`).
    /// Default [`DEFAULT_STREAM_TTFB_TIMEOUT_SECS`] (2 minutes); `0` or `None`
    /// disables it. A timeout is retryable like a transient network failure.
    pub stream_ttfb_timeout_secs: Option<u64>,
    /// Max seconds between streamed body chunks once headers have arrived
    /// (`stream_idle_timeout_secs`, `HRDR_STREAM_IDLE_TIMEOUT_SECS`). Default
    /// [`DEFAULT_STREAM_IDLE_TIMEOUT_SECS`]; `0` or `None` disables it. Any
    /// body chunk — including an SSE comment keepalive — resets the timer.
    pub stream_idle_timeout_secs: Option<u64>,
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
    /// Seconds between mid-turn memory reminders (`memory_nudge_timeout_secs`,
    /// `HRDR_MEMORY_NUDGE_TIMEOUT_SECS`). While a turn is still running, the
    /// model is reminded to save anything durable it learned with
    /// `memory_write` once this much wall-clock time has passed since the turn
    /// started or the last memory reminder (either this one or the
    /// pre-compaction one). The check runs between rounds (before each
    /// request), so a turn blocked inside one long tool call is not reminded
    /// until that round returns. Skipped for an agent without `memory_write`,
    /// which must never be told to call a tool it lacks. `None` or `0`
    /// disables it. Default 30 minutes ([`DEFAULT_MEMORY_NUDGE_TIMEOUT_SECS`]).
    pub memory_nudge_timeout_secs: Option<u64>,
    /// Seconds the main agent may sit idle — no turn running or compacting —
    /// while background work (a running background command, tool call, or active
    /// sub-agent) is still running and it has an unfinished TODO or active goal
    /// before a timed nudge asks it to check on that work
    /// (`idle_nudge_timeout_secs`, `HRDR_IDLE_NUDGE_TIMEOUT_SECS`). Separate from
    /// `goal_nudge_timeout_secs`, which fires mid-turn and is fixed at agent
    /// construction: this timer lives in the TUI and headless drivers, is read
    /// live on each TUI idle poll, while headless `hrdr run` reads it once at
    /// startup, and never fires without running background work. `None` or `0`
    /// disables it. Default 30 minutes ([`DEFAULT_IDLE_NUDGE_TIMEOUT_SECS`]).
    pub idle_nudge_timeout_secs: Option<u64>,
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
    /// [`auto_compact_size`](Self::auto_compact_size) — the value configured
    /// there, or the default share it resolves to when unset — and falls back to
    /// the context-full trigger from
    /// [`compaction_reserved`](Self::compaction_reserved); this is a plain
    /// on/off toggle. For backward compatibility the config parser still
    /// accepts the old fractional spelling (`auto_compact = 0.85`): any number
    /// `> 0` reads as `true`, `0` as `false`.
    pub auto_compact: bool,
    /// Token buffer reserved below the context window for the context-full
    /// trigger: compaction fires when usage reaches
    /// `context_window − compaction_reserved` — the fallback when no default
    /// share applies, or a configured size is clamped or refused (opencode's
    /// reserved model). Default [`DEFAULT_COMPACTION_RESERVED`].
    pub compaction_reserved: u32,
    /// Where proactive compaction fires: a share of the context window (`"50%"`)
    /// or an absolute token count (`100000`). `None` — the default — fires at
    /// [`DEFAULT_AUTO_COMPACT_PERCENT`] of the model's window when that window is
    /// at least [`DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW`] tokens, and at the
    /// context-full trigger from
    /// [`compaction_reserved`](Self::compaction_reserved) below it. Any value set
    /// here is used exactly as written, `"70%"` on a small model included: a
    /// share above the context-full trigger (`"100%"`) is clamped to it, and a
    /// value below [`auto_compact_floor`] is ignored with a notice (compaction
    /// then keeps the context-full trigger). `auto_compact = false` turns
    /// compaction off. The config key, `HRDR_AUTO_COMPACT_SIZE` and
    /// `--auto-compact-size` all override the default.
    pub auto_compact_size: Option<AutoCompactSize>,
    /// Most read-only sub-agents that may run at once (`max_readonly_subagents`,
    /// `HRDR_MAX_READONLY_SUBAGENTS`, `--max-readonly-subagents`). `None` — the
    /// default — leaves them uncapped; a `task` beyond a configured cap is
    /// refused with a message telling the model to wait.
    pub max_readonly_subagents: Option<usize>,
    /// Most write-capable sub-agents that may run at once, counted over all
    /// working trees (`max_write_subagents`, `HRDR_MAX_WRITE_SUBAGENTS`,
    /// `--max-write-subagents`). `None` — the default — leaves the total
    /// uncapped; a working tree still takes one writer at a time whatever the
    /// cap is set to.
    pub max_write_subagents: Option<usize>,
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
    /// Cap on total USD spent across all live MCP-managed sessions
    /// (`mcp_max_cost_total`, `$HRDR_MCP_MAX_COST_TOTAL`,
    /// `--mcp-max-cost-total`). `None` leaves the total uncapped; a session is
    /// refused to start or continue once the live total reaches it.
    pub mcp_max_cost_total: Option<f64>,
    /// Most live MCP-managed sessions allowed at once (`mcp_max_sessions`,
    /// `$HRDR_MCP_MAX_SESSIONS`, `--mcp-max-sessions`). `None` leaves the count
    /// uncapped.
    pub mcp_max_sessions: Option<usize>,
    /// Seconds a detached MCP session owner lingers after its turn ends with no
    /// attached client (`mcp_linger_secs`, `$HRDR_MCP_LINGER_SECS`,
    /// `--mcp-linger-secs`). Default [`DEFAULT_MCP_LINGER_SECS`].
    pub mcp_linger_secs: u64,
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
    /// Expose the `ask` tool so the interactive main agent can put a question
    /// with options in front of the user; the question is queued and the tool
    /// returns at once. Default [`DEFAULT_ASK_USER`]; `ask_user = false` or
    /// `$HRDR_ASK_USER=0` leaves the tool out entirely. Never given to delegated
    /// sub-agents.
    pub ask_user: bool,
    /// Whether an interactive frontend that can perform the `rebirth` restart
    /// built this config. Runtime-only and never read from config: default
    /// `false`, so headless `hrdr run`, `hrdr mcp` and `hrdr acp` never register
    /// the tool; only the interactive TUI sets it before `Agent::new`. A
    /// delegated sub-agent never gets the tool (`!delegated` in `Agent::new`).
    pub rebirth: bool,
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
    /// Old-scheme project-memory folders the parent's root resolution found but
    /// did not merge, carried with [`memory_roots`](Self::memory_roots) into a
    /// delegated sub-agent so its `memory_view` names them too. Runtime-only;
    /// not read from config.
    pub memory_legacy: Vec<PathBuf>,
    /// The normalized cwd the parent's project-memory folder was derived for,
    /// carried with [`memory_roots`](Self::memory_roots) into a delegated
    /// sub-agent so its `memory_write` claims the parent's folder with the same
    /// marker. Runtime-only; not read from config.
    pub memory_project_marker: Option<String>,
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
    /// Frontend capability narrowing applied to this agent and inherited by its
    /// delegated sub-agents: read-only, background commands, watches and
    /// cross-session messaging. Runtime-only; never read from config.
    pub narrowing: hrdr_tools::Narrowing,
    /// Defaults for the `nurture_*` GitHub watch tools (`[nurture]` in
    /// `config.toml`): poll interval, target/request caps and owned
    /// repositories. The tools never write config; watch specs and cursors live
    /// under the user state directory.
    pub nurture: NurtureConfig,
    /// The chosen sandbox mode for this agent before [`effective_sandbox`]
    /// applies its [`read_only`](Self::read_only) posture in `Agent::new`: a
    /// command-line sandbox flag when one was given (except the built-in
    /// `prisoner` and a forced jail), otherwise the profile's declared mode or
    /// the session's config/environment mode (`sandbox`, `$HRDR_SANDBOX`),
    /// subject to [`session_sandbox_after_profile`]. `Agent::new` derives the
    /// mode the agent actually runs under from `sandbox` and `read_only`.
    pub sandbox: SandboxMode,
    /// The mode this agent's **profile declared**, if it declared one — kept so
    /// `Agent::new` can say what governed the agent and what the declaration
    /// met.
    ///
    /// A pair rather than a bool, because the notice has to name both: "declares
    /// `jail`, overriding the session's `none`" is actionable where "sandbox
    /// overridden" is a puzzle. `None` for every agent that declared nothing;
    /// any profile with a `sandbox:` sets it, not only `prisoner`.
    pub declared_sandbox: Option<SandboxMode>,
    /// The session baseline this agent's mode was chosen against: the
    /// command-line sandbox flag when one is in force, otherwise
    /// [`sandbox`](Self::sandbox) before a profile's declaration chose
    /// `sandbox` (for a delegated child, its parent's chosen mode). Kept for
    /// the sandbox notice — see [`declared_sandbox`](Self::declared_sandbox).
    pub session_sandbox: SandboxMode,
    /// The effective sandbox mode the config file and environment asked for,
    /// before any command-line flag or profile declaration. Kept so a reload can
    /// tell a change in the file or environment from a launch-only override.
    pub config_sandbox: SandboxMode,
    /// The mode an explicit command-line sandbox flag asked for. Never read from
    /// config or `$HRDR_SANDBOX`, which do not outrank a profile's declaration,
    /// and cleared by [`apply_jail`](Self::apply_jail), which outranks the flag.
    pub sandbox_flag: Option<SandboxMode>,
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
    /// Wrap tool results that do not wrap their own output in an
    /// untrusted-content envelope (`wrap_tool_results = true`). Default `true` in
    /// every sandbox mode; `false` opts out outside [`SandboxMode::Jail`], which
    /// is always on regardless, where the content under audit is the thing being
    /// distrusted.
    ///
    /// One bool rather than a mode, because wanting provenance markers on tool
    /// output does not mean wanting a read-only agent with no shell. Each wrapped
    /// result adds the envelope and its trailing instruction; outside jail a user
    /// who prefers to spend fewer tokens on framing can turn it off.
    pub wrap_tool_results: bool,
    /// Shared cell holding the parent session's sub-agent transcript directory
    /// (`sessions/<slug>/subagents/<id>/` beside its session-relative form
    /// `subagents/<id>`), resolved lazily because the session id is assigned on
    /// first autosave, not at construction. The `task` tool reads it at spawn:
    /// `None` (outer) = feature off; `Some` with an inner `None` = id not yet
    /// assigned (pre-first-save) so that spawn is not persisted. Cleared for
    /// sub-agent base configs (subs don't spawn subs).
    pub child_transcript_dir:
        Option<std::sync::Arc<std::sync::Mutex<Option<crate::ChildTranscriptDir>>>>,
    /// The `/usage` page's provider cards as the frontend last collected them,
    /// shared with the `agent_usage` tool. Empty until a frontend stores a
    /// refresh (a headless run never does); sub-agents share the parent's,
    /// since their configs are cloned from it.
    pub provider_usage_cache: crate::ProviderUsageCache,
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
            resolved_cwd: None,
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
            request_timeout: Some(DEFAULT_REQUEST_TIMEOUT_SECS),
            stream_ttfb_timeout_secs: Some(DEFAULT_STREAM_TTFB_TIMEOUT_SECS),
            stream_idle_timeout_secs: Some(DEFAULT_STREAM_IDLE_TIMEOUT_SECS),
            goal_nudge_timeout_secs: Some(DEFAULT_GOAL_NUDGE_TIMEOUT_SECS),
            memory_nudge_timeout_secs: Some(DEFAULT_MEMORY_NUDGE_TIMEOUT_SECS),
            idle_nudge_timeout_secs: Some(DEFAULT_IDLE_NUDGE_TIMEOUT_SECS),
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
            max_readonly_subagents: None,
            max_write_subagents: None,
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
            mcp_max_cost_total: None,
            mcp_max_sessions: None,
            mcp_linger_secs: DEFAULT_MCP_LINGER_SECS,
            prompt_cache: None,
            headers: Vec::new(),
            api_version: None,
            subagents: true,
            memory: true,
            session_messaging: true,
            ask_user: DEFAULT_ASK_USER,
            rebirth: false,
            max_ask_options: DEFAULT_MAX_ASK_OPTIONS,
            session_naming: SessionNaming::default(),
            todo_ttl: DEFAULT_TODO_TTL_TURNS,
            delegated: false,
            memory_dir: None,
            memory_roots: None,
            memory_legacy: Vec::new(),
            memory_project_marker: None,
            subagent_model: None,
            subagent_profiles: Vec::new(),
            agent_prompt: None,
            allowed_tools: None,
            read_only: false,
            narrowing: hrdr_tools::Narrowing::default(),
            nurture: NurtureConfig::default(),
            sandbox: SandboxMode::Write,
            declared_sandbox: None,
            session_sandbox: SandboxMode::Write,
            config_sandbox: SandboxMode::Write,
            sandbox_flag: None,
            project_trusted: true,
            sandbox_writable_roots: Vec::new(),
            wrap_tool_results: true,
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

// ── Sandbox mode derivation ─────────────────────────────────────────────────

impl AgentConfig {
    /// Force this session's sandbox to `jail`, keeping the trust answer: the
    /// session mode, any profile declaration and any command-line sandbox flag
    /// are replaced by `jail` itself, so no notice names an override that did
    /// not happen. Used for an untrusted directory, a trust-gate jail and to
    /// keep a session jailed across a config reload or `/resume`.
    pub fn apply_jail(&mut self) {
        self.sandbox = SandboxMode::Jail;
        self.session_sandbox = SandboxMode::Jail;
        self.declared_sandbox = None;
        self.sandbox_flag = None;
    }

    /// Apply the untrusted-directory jail to this config: the checkout may not
    /// steer the session, so its project agent files are not read either.
    pub fn apply_untrusted_jail(&mut self) {
        self.project_trusted = false;
        self.apply_jail();
    }

    /// Whether this config's effective sandbox mode is `jail`: the one answer
    /// for every jailed gate that asks about a config.
    pub fn is_jailed(&self) -> bool {
        effective_sandbox(self.sandbox, self.read_only) == SandboxMode::Jail
    }

    /// Whether an agent built from this config runs read-only: its own
    /// `read_only` flag, a frontend narrowing's `read_only`, or an effective
    /// `jail` mode (jail is always read-only whatever a profile says).
    pub fn is_read_only(&self) -> bool {
        self.read_only || self.narrowing.read_only || self.is_jailed()
    }
}

/// The mode this agent actually runs under: the session default
/// ([`AgentConfig::sandbox`]), resolved by what the agent *is*.
///
/// Called ONCE, in `Agent::new`, for every agent — main or sub, since both come
/// through the same constructor and a sub-agent's config is a clone of the base
/// with `read_only` already final. There is deliberately no delegation-side
/// branch: a revived sub-agent, a `--agent explorer` main agent, and a write
/// sub-agent all derive here, from the same two inputs.
///
/// - Session `none` (aka `yolo`) is an explicit global opt-out and wins
///   everywhere.
/// - Session `jail` wins for every agent, write-capable or not: jail's whole
///   boundary is its read-only tool set and confined reads, so it cannot rely on
///   the agent being read-only. A jailed agent gets the jail posture even when
///   the profile did not say `read_only: true`.
/// - A read-only agent takes `read`: broad reads, no workspace writes — only a
///   private npm cache/temp scratch root is writable (when it can be created).
///   That is what makes it read-only now that it has a shell — the tool set no
///   longer does it.
/// - A write-capable agent still floors at `write` when it asks for `read` — its
///   writable roots are what confine it. That floor is announced by
///   `Agent::new`; a profile declaring `read` without `read_only: true` runs
///   under `write` and is told so.
pub fn effective_sandbox(session: SandboxMode, read_only: bool) -> SandboxMode {
    match (session, read_only) {
        (SandboxMode::Jail, _) => SandboxMode::Jail,
        (SandboxMode::None, _) => SandboxMode::None,
        (_, true) => SandboxMode::Read,
        (_, false) => SandboxMode::Write,
    }
}

/// The mode chosen from the session's `session`, a profile's `declared` and a
/// command-line `flag`, before [`effective_sandbox`]. A flag is the user's
/// choice for this run, so it wins in both directions; without one, a config or
/// environment `jail` holds. The built-in `prisoner` and forced jails are the
/// callers' to apply. Full rule: `docs/sandbox.md`.
pub fn session_sandbox_after_profile(
    session: SandboxMode,
    declared: Option<SandboxMode>,
    flag: Option<SandboxMode>,
) -> SandboxMode {
    match flag {
        Some(flag) => flag,
        None => match (session, declared) {
            (SandboxMode::Jail, Some(_)) => SandboxMode::Jail,
            (_, Some(declared)) => declared,
            (_, None) => session,
        },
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
