//! `hrdr-agent` — the agentic loop.
//!
//! Drives an OpenAI-compatible model through tool calls until a coding task is
//! complete: stream a turn, execute any requested tools, feed the results back,
//! repeat. Emits [`AgentEvent`]s for a UI (or stdout) to render live.

// docs/known-issues.md, "ld warns that __eh_frame is too large".
#![cfg_attr(
    all(test, target_os = "macos"),
    allow(
        linker_messages,
        reason = "ld warns that this test binary's __eh_frame is over its compact unwind limit"
    )
)]

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod agents_dir;
mod auth;
mod auth_store;
mod builtin_skills;
mod chatgpt_plan;
pub mod chatgpt_sign_in;
pub use chatgpt_plan::{
    CatalogSource,
    ChatGptCatalogResult,
    ChatGptModel,
    chatgpt_plan_model_catalog,
    chatgpt_plan_signed_in,
    chatgpt_plan_use,
    parse_catalog,
    wait_for_chatgpt_refreshes,
};
mod models_tool;
mod nurture;
mod prompt;
mod skill_name;
mod store_lock;
mod system_prompt;
#[cfg(test)]
mod test_alloc;

pub use agents_dir::split_fence;
pub use builtin_skills::extract_builtin_skills;

pub use auth::{
    auth_file_path,
    auth_key,
    auth_token,
    load_auth_tokens,
    remove_auth_token,
    save_auth_token,
    write_atomic,
};
mod oauth;
pub use oauth::{
    CALLBACK_TIMEOUT,
    CHATGPT_LOGIN_BACKSTOP,
    OAuthAccess,
    OAuthCreds,
    OPENAI_CLIENT_ID,
    OPENAI_ISSUER,
    OPENAI_OAUTH_PORT,
    OPENAI_REDIRECT_URI,
    OpenAiTokens,
    await_oauth_code_on,
    await_oauth_code_within,
    bind_callback_listener,
    canonical_oauth_key,
    coordinated_oauth_access,
    generate_pkce,
    generate_state,
    has_oauth_credentials,
    load_oauth,
    load_oauth_for,
    oauth_file_path,
    openai_authorize_url,
    openai_exchange,
    openai_refresh,
    openrouter_authorize_url,
    openrouter_callback_url,
    openrouter_exchange,
    parse_account_id,
    save_oauth,
    save_oauth_for,
    valid_access_token,
};
mod chatgpt_models;
pub use chatgpt_models::{
    CODEX_CATALOG_COMPAT_VERSION,
    chatgpt_model_catalog,
};
mod paths;
pub(crate) use paths::{
    claim_project_dir_with,
    project_dir,
};
pub use paths::{
    cwd_slug,
    cwd_slug_with,
    display_dir,
    display_dir_with_style,
    display_discovery_source,
    in_git_repo,
    normalize_cwd,
};
mod legacy_migration;
pub use legacy_migration::{
    LegacyMigrationReport,
    migrate_legacy_project_dirs,
};
mod commands;
pub use commands::{
    Command,
    DiscoveredCommands,
    ProjectEntryKind,
    RefusedProjectEntry,
    builtin_commands,
    command_match_key,
    discover_commands,
    expand_body,
    expand_command,
};
mod skills;
pub use skills::{
    DiscoveredSkills,
    InvalidSkill,
    Skill,
    discover_skills,
    expand_invocation,
    retain_skills_for_tools,
};
mod model_ref;
pub use model_ref::{
    ModelRef,
    ModelRefError,
    ModelSpec,
    ProviderName,
    catalog_provider_key,
};
mod resolve;
pub use resolve::{
    AuthContext,
    ResolvedModel,
    oauth_derived,
    resolve,
    resolve_in,
};
mod validate;
pub use validate::{
    Entitlements,
    Identity,
    NotEntitled,
    PLACEHOLDER_MODEL,
    Unconfirmed,
    confirm_identity,
    confirm_identity_with,
    validate_identity,
    validate_placeholder_model,
};
mod models;
mod provider_catalog;
pub use provider_catalog::{
    cached_models as cached_provider_models,
    refresh_all as refresh_models,
    refresh_provider,
    refresh_providers,
};
mod input_queue;
pub use input_queue::{
    Admitted,
    CommandTiming,
    Due,
    InputQueue,
    InputRefused,
    QueuedCommand,
};
mod draft;
pub use draft::{
    DraftItem,
    split_draft,
};
mod idle_nudge;
pub use idle_nudge::{
    IDLE_NUDGE_NOTICE,
    IdleNudgePoll,
    IdleNudgeSnapshot,
    IdleNudgeTracker,
    IdleWaitTask,
};
mod registry;
pub(crate) use registry::TurnEnd;
pub use registry::{
    AgentEntry,
    AgentRegistry,
    CrossSessionPeerContext,
    DeclineReason,
    EventLog,
    EventTap,
    MAIN_KEY,
    PendingMessage,
    PromptDelivery,
    ReleaseOutcome,
    RemotePeerContext,
    RestoredRun,
    Retention,
    RunGuard,
    SiblingPeer,
    SubmitReservation,
    TurnOutcome,
    age_completed_todos,
    event_log,
};
pub mod session_host;
pub use session_host::attach_main_agent;
pub use session_host::{
    AgentRef,
    AskId,
    AskPolicy,
    CommandAck,
    EventCursor,
    FailureKind,
    Narrowing,
    PendingAsk,
    Persistence,
    PromptContext,
    ResumeOptions,
    SessionClient,
    SessionCommand,
    SessionError,
    SessionEvent,
    SessionEventBody,
    SessionHandle,
    SessionId,
    SessionPolicy,
    SessionReport,
    SessionService,
    SessionServiceConfig,
    SessionSnapshot,
    SessionSpec,
    SessionStatus,
    SessionSummary,
    SubagentId,
    SubmitOutcome,
    TrustMode,
    WaitOutcome,
};
mod stamp;
pub use stamp::{
    EventStamp,
    StampSource,
    StampedEvent,
};
mod transcript;
mod transcript_log;
pub use transcript::*;
pub use transcript_log::{
    DEFAULT_TAIL_RESUME_TURNS,
    TailTranscriptLoad,
    TranscriptCost,
    read_transcript_prefix,
    read_transcript_tail,
};
mod attachment_store;
pub use attachment_store::{
    AttachmentLoss,
    AttachmentLossReason,
    AttachmentRef,
    MessageAttachments,
    attachment_ref,
};
mod session;
pub use session::*;
mod pane;
pub use pane::*;
mod turn;
mod turn_failure;
pub use turn::TurnStats;
pub use turn_failure::TurnFailure;
mod budget;
pub use budget::{
    BudgetCapReached,
    UnpricedBudgetRefusal,
    trusted_spend,
    valid_max_cost,
};
mod config;
mod hooks;
pub use hooks::UserPromptHookBlocked;
mod servers;
mod shell_failure_note;
pub mod trust;
mod turn_loop;
pub(crate) use turn_loop::{
    drain_stream,
    is_context_overflow,
};
mod agent_handle;
mod agent_impl;
pub use agent_handle::{
    AgentGuard,
    AgentHandle,
    AgentHandover,
};
pub use agent_impl::SwitchOutcome;
mod events;
pub use events::*;
mod retry_notice;
pub use retry_notice::{
    RetryNotice,
    RetryWait,
};
pub mod acp;
pub mod hub;
pub mod messaging;
mod router;
pub mod seam;
pub use seam::{
    Address,
    AgentId,
    CancelDrain,
    Envelope,
    InProcess,
    Mailbox,
    Origin,
    PeerKind,
    QueueDisposition,
    Transport,
};
pub mod session_tools;
pub use session_tools::{
    CallerRole,
    MessagingView,
    SessionListTool,
    SessionMessageTool,
    format_send_status,
    resolve_target,
    resolve_target_optional,
    running,
    send_remote_text,
};
mod peer;
pub use peer::{
    PeerAttachment,
    PeerIdentity,
    PeerMessage,
};
mod redact;
pub use redact::{
    redact_secrets,
    secrets_from_config,
};
mod compaction;
mod turn_state;
pub use compaction::{
    AutoCompactThreshold,
    CompactionPolicy,
    CompactionReport,
    ShrinkStage,
    auto_compact_threshold,
    compaction_trigger,
    should_auto_compact,
};
pub(crate) use compaction::{
    CompactionNudge,
    estimate_tokens,
    estimate_tokens_in_messages,
    estimate_tokens_in_tools,
};
#[cfg(test)]
pub(crate) use compaction::{
    compaction_tail_start,
    mega_turn_tail_start,
};
mod delegation;
#[cfg(test)]
pub(crate) use delegation::{
    BACKGROUND_REPORT_MAX_BYTES,
    ChildDirCell,
    apply_task_overrides,
};
pub(crate) use delegation::{
    BgHandles,
    SubagentSlots,
    SubagentTool,
    TaskCancelTool,
    TaskPeerAccessTool,
    TaskReleaseTool,
    bg_handles,
    subagent_base_config,
};
pub use delegation::{
    builtin_subagent_profiles,
    config_for_agent_profile,
    rebuild_restored_agent,
    resolve_agent_profiles,
    resolve_main_agent_profile,
};
mod provider_usage;
mod usage;
mod usage_charts;
mod usage_report;
pub use config::{
    // Config types
    AgentConfig,
    AutoCompactSize,
    BUILTIN_PROVIDERS,
    CHATGPT_CODEX_BASE_URL,
    CHATGPT_DEFAULT_CONTEXT_WINDOW,
    CHATGPT_DEFAULT_MODEL,
    CHATGPT_PROVIDER_ALIASES,
    ConfigDiagnostics,
    ConfigValue,
    DEFAULT_ASK_USER,
    DEFAULT_AUTO_COMPACT,
    DEFAULT_AUTO_COMPACT_PERCENT,
    DEFAULT_AUTO_COMPACT_SIZE_FLOOR,
    DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW,
    DEFAULT_BASE_URL,
    DEFAULT_COMPACTION_RESERVED,
    // Constants
    DEFAULT_GOAL_NUDGE_TIMEOUT_SECS,
    DEFAULT_IDLE_NUDGE_TIMEOUT_SECS,
    DEFAULT_LSP_IDLE_SECS,
    DEFAULT_MCP_LINGER_SECS,
    DEFAULT_MEMORY_NUDGE_TIMEOUT_SECS,
    DEFAULT_MODEL,
    DEFAULT_MODEL_REF,
    DEFAULT_PRESERVE_RECENT_TOKENS,
    DEFAULT_REQUEST_TIMEOUT_SECS,
    DEFAULT_RETENTION_COMMAND_PURGE_AFTER,
    DEFAULT_RETENTION_KEEP_RECENT,
    DEFAULT_RETENTION_PURGE_NAMED_SESSIONS,
    DEFAULT_RETENTION_SESSION_COMPRESS_AFTER,
    DEFAULT_RETENTION_SESSION_PURGE_AFTER,
    DEFAULT_RETENTION_SUBAGENT_COMPRESS_AFTER,
    DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER,
    DEFAULT_RETENTION_SWEEP_IDLE_AFTER,
    DEFAULT_RETENTION_SWEEP_INTERVAL_SECS,
    DEFAULT_RETENTION_SWEEP_START_AFTER,
    DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
    DEFAULT_STREAM_TTFB_TIMEOUT_SECS,
    DEFAULT_TAIL_TURNS,
    DEFAULT_TODO_TTL_TURNS,
    GuardrailConfig,
    HookConfig,
    HubConfig,
    LaunchOverrides,
    LspFileConfig,
    LspMode,
    LspServerEntry,
    MAX_MCP_LINGER_SECS,
    MCP_SESSION_ENV,
    McpServerConfig,
    PeerConfig,
    PeerTransport,
    ProviderAuthState,
    ProviderConfig,
    ProviderProtocol,
    ResolvedProvider,
    ResolvedProviderKind,
    SubagentProfile,
    api_key_env_source,
    auto_compact_floor,
    builtin_provider,
    canonical_providers,
    check_config_compat,
    config_dir,
    config_file_errors,
    config_file_path,
    effective_sandbox,
    env_model_spec,
    is_chatgpt_plan,
    is_chatgpt_provider_name,
    is_codex_oauth,
    is_local_endpoint,
    is_openai_oauth_capable,
    named_model_specs,
    parse_env_bool,
    parse_toggle_or_num,
    persist_setting,
    provider_alias_collision_error,
    provider_auth_state,
    provider_gate_policy,
    public_api_key,
    read_config_file,
    remove_setting,
    resolve_api_key,
    resolve_api_key_or_public,
    resolve_cache_mode,
    // Functions
    resolve_provider_in,
    session_sandbox_after_profile,
};
pub use models::{
    AvailableModel,
    LastModels,
    ModelChoice,
    ModelSource,
    acp_model_choices,
    available_models,
    builtin_catalog_key,
    chatgpt_model_choices,
    filter_model_choices,
    fuzzy_filter,
    fuzzy_match_hay,
    last_model_on,
    load_last_model,
    load_last_models,
    load_model_usage,
    merge_acp_choices,
    merge_chatgpt_choices,
    model_choice_haystack,
    model_choices,
    model_for_provider,
    model_for_provider_in,
    model_for_resolved_provider,
    model_for_resolved_provider_in,
    record_last_model,
    record_model_use,
};
pub use provider_usage::{
    AcpLiveQuota,
    MONTH_WINDOW_SECS,
    OpenRouterKeyUsage,
    PROVIDER_USAGE_HTTP_TIMEOUT,
    PeriodTotals,
    PrepaidBalance,
    ProviderAuthKind,
    ProviderBilling,
    ProviderUsageSnapshot,
    QuotaMeter,
    QuotaMeterStatus,
    QuotaPool,
    QuotaPoolState,
    QuotaReport,
    USAGE_LEDGER_MAX_BYTES,
    UsageLedgerEntry,
    UsageRoute,
    UsageSource,
    WEEK_WINDOW_SECS,
    aggregate_usage_ledger,
    aggregate_usage_ledger_at,
    apply_refusal_quota,
    collect_connected_provider_usage,
    fetch_deepseek_balance,
    fetch_openrouter_key_usage,
    record_usage_ledger_entry,
    record_usage_ledger_entry_at,
    usage_ledger_path,
};
pub use usage::AgentUsage;
pub use usage_report::{
    CachedProviderUsage,
    PAGE_ROW_COLS,
    ProviderUsageCache,
    fmt_cost,
    fmt_cost_maybe_partial,
    fmt_count,
    render_provider_cards,
    render_usage_page,
};

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz {
    pub fn fuzz_config_toml(doc: &str) {
        crate::config::fuzz_config_toml(doc);
    }

    pub fn fuzz_config_env_scalars(raw: &str) {
        crate::config::fuzz_config_env_scalars(raw);
    }

    pub fn fuzz_transcript_record_line(line: &str) {
        crate::transcript_log::fuzz_record_line(line);
    }

    pub fn fuzz_transcript_jsonl_bytes(bytes: &[u8], max_bytes: u64) {
        crate::transcript_log::fuzz_jsonl_bytes(bytes, max_bytes);
    }

    pub fn fuzz_transcript_zst_bytes(bytes: &[u8], max_bytes: u64) {
        crate::transcript_log::fuzz_zst_bytes(bytes, max_bytes);
    }
}

use std::collections::{
    HashMap,
    HashSet,
};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    SystemTime,
    UNIX_EPOCH,
};

use anyhow::{
    Result,
    bail,
};
use futures_util::FutureExt;
use futures_util::StreamExt;
use hrdr_llm::{
    Accumulator,
    Backend,
    ChatMessage,
    ChatStream,
    Client,
    RetryAttempt,
    RetryBudget,
    Role,
    ToolDef,
    UNNAMED_MODEL,
};
use hrdr_tools::{
    TodoItem,
    ToolContext,
    ToolRegistry,
};

#[derive(Clone)]
struct PublicModelRuntime {
    /// What the agent is running on, as one value.
    reference: ModelRef,
    effort: Option<String>,
    delegation_enabled: bool,
}

/// The endpoint a delegated sub-agent inherits: the parent's resolved identity
/// (endpoint, key, headers, api-version, trust kind — all of it, together) plus
/// its reasoning effort.
///
/// `resolved.api_key()` is the *resolved provider credential*. The ChatGPT OAuth
/// bearer is injected straight into the client and deliberately never lands here,
/// so it is never handed to a sub-agent.
#[derive(Clone)]
struct DelegationEndpoint {
    resolved: ResolvedModel,
    effort: Option<String>,
}

#[derive(Clone)]
struct DelegationRuntime {
    public: PublicModelRuntime,
    endpoint: DelegationEndpoint,
    /// `--subagent-model` / `subagent_model = …`: a bare id (a different model on
    /// the parent's provider) or a whole `provider://model` (a different provider
    /// too).
    explicit_subagent_model: Option<ModelSpec>,
}

type SharedDelegationRuntime = Arc<Mutex<DelegationRuntime>>;

pub(crate) use models_tool::ModelsTool;
pub use prompt::{
    ProjectInstructions,
    gather_agent_docs,
    render_system,
};
pub use system_prompt::memory_projects_root;
pub(crate) use system_prompt::{
    MemoryDirs,
    MemoryIndex,
    build_system_prompt,
    gather_memory,
    memory_dirs,
};
#[cfg(test)]
pub(crate) use system_prompt::{
    build_system_prompt_sections,
    persona_section,
};

/// Current time in epoch milliseconds.
pub fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Derive the base config for delegated sub-agents from the main agent's config:
/// same provider/endpoint and cwd, but the sub-agent model, no nested `task` tool
/// (recursion is bounded to one level), and no MCP servers (subs don't spawn
/// them). The `task` tool clones this per call and may override the model.
/// The file extensions whose language servers are worth pre-warming for
/// `cwd`, from the project's manifest files — a cheap root-level probe, no
/// tree walk. One representative extension per server is enough:
/// [`hrdr_tools::LspRegistry::pre_warm`] resolves it to the server.
fn project_lsp_extensions(cwd: &std::path::Path) -> Vec<String> {
    let manifests: &[(&str, &str)] = &[
        ("Cargo.toml", "rs"),
        ("go.mod", "go"),
        ("package.json", "ts"),
        ("tsconfig.json", "ts"),
        ("pyproject.toml", "py"),
        ("setup.py", "py"),
        ("requirements.txt", "py"),
        ("CMakeLists.txt", "c"),
        ("compile_commands.json", "c"),
    ];
    let mut exts: Vec<String> = manifests
        .iter()
        .filter(|(file, _)| cwd.join(file).exists())
        .map(|(_, ext)| (*ext).to_string())
        .collect();
    exts.dedup();
    exts
}

/// Per-model context window, network-free, from the source that actually knows
/// THIS endpoint's models.
///
/// The ChatGPT branch is gated on the **endpoint** (`base_url ==
/// [`CHATGPT_CODEX_BASE_URL`]`), NOT the provider name: a user's
/// `[providers.chatgpt]` pointed at some other URL is a `Custom` provider that
/// happens to share the spelling, and must resolve like any other endpoint. Only
/// the real Codex endpoint uses the account catalog cache (the only place
/// subscription windows live — `/v1/models` 401s and models.dev lists the
/// differently-windowed API model of the same id), with the built-in preset as a
/// cold-cache floor. models.dev is never consulted for it. Every other endpoint
/// resolves from the models.dev catalog — through [`catalog_provider_key`], since
/// the catalog is keyed by ITS names (`opencode`, `anthropic`), not hrdr's
/// (`zen`, `claude`); handing it the raw name matched nothing and silently fell
/// back to the smallest window any provider reported for the id.
///
/// Thin entry point: the rule itself lives in `resolve::derived_context_window`,
/// which [`resolve`] also uses — one implementation, so the seam and the call
/// sites can never disagree about a model's window.
pub fn context_window_for(provider: Option<&str>, base_url: &str, model: &str) -> Option<u32> {
    resolve::derived_context_window(provider, base_url, model)
}

/// Mint this agent's `prompt_cache_key` — the value hrdr sends to OpenAI on
/// every request so its long, near-identical prompt prefix actually hits the
/// prompt cache.
///
/// **Opaque by construction.** This string leaves the machine on every single
/// request, so it must say nothing about the machine: no path, no project name,
/// no hostname, no session title (hrdr's own session names are the directory's
/// basename or the first user turn, exactly the kind of thing that must not be
/// exported). 16 random bytes, hex-encoded, describe nobody.
///
/// **Random rather than derived.** A hash of the cwd would also be opaque, but it
/// would be *stable across runs and across agents in the same tree* — two
/// concurrent sub-agents in one repo would land on one key and pool traffic that
/// OpenAI asks be kept to roughly 15 requests per minute per key. Minting one per
/// [`Agent`] gives the granularity the guidance actually asks for: requests that
/// share a prompt prefix share a key, and nothing else does.
fn new_prompt_cache_key() -> String {
    use rand::RngExt;
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    let mut out = String::with_capacity(2 * bytes.len());
    for b in bytes {
        use std::fmt::Write;
        // Infallible: writing to a String never errors.
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// A running agent: model client + tools + conversation state.
pub struct Agent {
    client: Client,
    /// This agent's OpenAI `prompt_cache_key` (see [`new_prompt_cache_key`]).
    ///
    /// Held here, not just on the client, so the single writer of the identity
    /// ([`Agent::adopt_resolved`]) can re-assert it after a `/model` switch. On
    /// GPT-5.6 models OpenAI treats this parameter as **mandatory for reliable
    /// cache matching**, and a switch that dropped it would not fail — it would
    /// quietly start paying full uncached input price for the rest of the
    /// session.
    ///
    /// One per conversation: minted with the `Agent` and anew by
    /// [`Agent::clear`], which starts a new history. A delegated sub-agent builds
    /// its own `Agent` through this same constructor and so gets its own key —
    /// correct, because its prompt prefix differs from the parent's by persona
    /// and cwd, and a shared key would ask OpenAI to route two different prefixes
    /// to one cache slot.
    prompt_cache_key: String,
    /// The ChatGPT account the turn under way sends with.
    plan_account: chatgpt_plan::TurnAccount,
    /// The ChatGPT sign-in a test's requests use, in place of the user's.
    #[cfg(test)]
    plan_sign_in_for_test: Option<chatgpt_sign_in::ChatGptSignIn>,
    /// This agent's conversation id, sent as `x-opencode-session` on requests to
    /// the OpenCode gateway (`opencode.ai` — Zen and Go, required since
    /// 2026-09-06) and as `CommandCode-Session-Id` on Command Code requests
    /// (`commandcode.ai`, including its native Anthropic `/messages` route).
    /// Both gateways group a conversation's requests by it for session affinity
    /// and prompt caching.
    ///
    /// Held here, not just on the client, so the single writer of the identity
    /// ([`Agent::adopt_resolved`]) can re-assert it after a `/model` switch,
    /// mirroring [`prompt_cache_key`](Self::prompt_cache_key). Minted per
    /// `Agent` at construction (like that key) so a headless or delegated
    /// agent — one no frontend ever assigns a durable session to — still sends
    /// *some* stable id per conversation; the frontend overwrites it with the
    /// durable on-disk session id once one is reserved, so the value survives
    /// resumes. Re-minted by [`Agent::clear`], which starts a new conversation.
    session_id: String,
    /// **What this agent is running on**: the identity (provider AND model) and
    /// everything derived from it — endpoint, key, api-version, headers, trust
    /// kind, window. One value, moved as one by [`Agent::set_model_ref`], so the
    /// client can never be talking to one provider with another's model, key or
    /// trust.
    ///
    /// `client.model` / `client.base_url()` are this, applied — the wire copy.
    resolved: ResolvedModel,
    /// The `[providers.*]` table, kept so [`Agent::set_model_ref`] can re-resolve a
    /// new identity against the user's config. The only part of [`AgentConfig`] the
    /// agent must be able to re-read; everything else it has already unpacked.
    providers: HashMap<String, ProviderConfig>,
    /// Out-of-band notices raised at a moment with no turn to carry them — the
    /// model pre-flight, skipped project documents, invalid guardrails, the
    /// sandbox-mode notice and a jailed sub-agent's hooks notice at construction;
    /// a pre-flight re-announced on an identity change; a skipped document
    /// re-gathered by [`Agent::refresh_system`]; and a parameter the endpoint
    /// refuses mid-turn. Drained by [`Agent::run`] into [`AgentEvent::Notice`],
    /// the one channel every frontend already renders; an interactive switch
    /// drains it sooner ([`Agent::take_pending_notices`]) so the answer arrives
    /// with the keystroke.
    pending_notices: Vec<String>,
    /// Notices already announced in this conversation, by their exact text.
    /// Fixes the dedup against the queue after it has been drained — a
    /// re-gather of the project docs on a server connect, a resume, compaction
    /// or a switch to another identity must not repeat a notice the user has
    /// already read; a changed notice text (another folder, another size) is
    /// announced again. [`Agent::clear`] starts a new conversation with it
    /// empty, [`Agent::set_cwd`] forgets the old folder's skipped-doc notices,
    /// [`Agent::refresh_system`] forgets a file that is no longer skipped, and
    /// an explicit model switch re-announces its pre-flight notices.
    announced_notices: HashSet<String>,
    /// Whether `[[hooks]]` are configured but turned off by jail. For the
    /// session's agent surfaced by [`Agent::connect_mcp`] with the jail notices
    /// (so the TUI shows it after auto-resume replaces the transcript); a
    /// delegated agent queues it in its own notices instead.
    hooks_disabled_in_jail: bool,
    /// `[[guardrails]]` config entries whose regex did not compile, as
    /// `(pattern, error)`. They enforce nothing; kept so [`Agent::guardrail_specs`]
    /// can list them as inactive rather than leave the user reading a
    /// `/guardrails` output their rule is simply missing from. The notice at
    /// construction is the other half.
    invalid_guardrails: Vec<(String, String)>,
    /// Sanitized live model state shared with introspection and delegation tools.
    delegation_runtime: SharedDelegationRuntime,
    /// Sub-agents this agent has delegated to and is still holding — the
    /// frontend steers, views, and drives further turns on them through this.
    /// Pruned at turn end (see [`AgentRegistry::prune`]).
    registry: AgentRegistry,
    /// This agent's canonical-event counter: the same source its registry entry
    /// holds, so turn events and out-of-band records share one sequence.
    stamp: Arc<StampSource>,
    /// This agent's own entry in the registry a frontend reads — set by
    /// [`Agent::attach_live`]. `None` when nothing is displaying it (headless).
    live_home: Option<(AgentRegistry, u64)>,
    /// This is a delegated sub-agent, not the session's agent. Gates every
    /// session-scoped feature — see [`AgentConfig::delegated`].
    delegated: bool,
    /// This agent's tool set was pruned to the read-only one
    /// ([`AgentConfig::read_only`]). Kept so whatever persists this agent — the
    /// sub-agent snapshot — records the scope it actually ran with instead of
    /// assuming write capability.
    read_only: bool,
    /// The explicit tool allow-list, if this agent was constructed with one.
    allowed_tools: Option<Vec<String>>,
    /// Effective sandbox mode; frontend tools cannot widen a jail after construction.
    sandbox_mode: hrdr_tools::SandboxMode,
    /// Configured writable-root extras, kept so `set_cwd` rebuilds the policy
    /// with the same extras the agent was constructed with.
    sandbox_extras: Vec<PathBuf>,
    /// The configured (or default) untrusted-content wrapping request; kept so
    /// `set_cwd` can resolve it with the jail-always-wraps invariant on rebuild.
    wrap_tool_results_config: bool,
    /// A jailed agent's isolated scratch and tool-output directories, kept for
    /// the agent's life so `set_cwd` keeps the same readable roots and earlier
    /// overflow pointers stay valid. `None` outside jail (process-wide roots).
    isolated_dirs: Option<(PathBuf, PathBuf)>,
    /// Environment block. Kept on the agent because the prompt is REBUILT when
    /// memory or commands change, and a rebuild must not quietly drop them.
    subagent_limits: prompt::SubagentLimits,
    /// The project's verification gate, discovered once from the cwd (CI config
    /// first, ecosystem convention second). Kept on the agent for the same
    /// reason as the limits above — a prompt rebuild must not drop it — and
    /// re-discovered when the cwd changes, since a different project has a
    /// different gate. Shared with the tool context's ledger, which measures
    /// against the same commands the prompt names.
    gate: Arc<hrdr_tools::Gate>,
    /// Prompt tokens the last model call actually used — the agent's own view of
    /// how full its context is, so it can compact before the next request rather
    /// than after one has already failed. See [`Agent::maybe_self_compact`].
    last_prompt_tokens: Option<u32>,
    /// Why the last completed turn ended (`AgentEvent::TurnDone`); reset at the
    /// start of every [`Agent::run`].
    last_turn_end: TurnEndReason,
    /// Reminder on the first failing `shell` results of a turn (see
    /// `shell_failure_note`). Reset at the start of every [`Agent::run`].
    shell_failure_note: shell_failure_note::ShellFailureNote,
    /// When this agent last issued a model request — the start of the current
    /// provider prompt-cache window. `None` before the first request and on a
    /// fresh resume, which keeps the cache-expiry trigger off until a request
    /// exists to have warmed a cache.
    last_request_at: Option<std::time::Instant>,
    /// The request whose warm prefix the cache-expiry compaction already
    /// summarized. Equal to `last_request_at` means this window has been
    /// handled, so the trigger cannot fire twice for one cache window.
    cache_compacted_at: Option<std::time::Instant>,
    /// Test-only TTL override: the mock server's OpenAI-shaped endpoint has no
    /// exposed cache lifetime, so a test that needs the cache-expiry trigger to
    /// fire sets the lifetime here instead of switching the wire protocol.
    /// `None` (production) derives it from the provider.
    cache_ttl_override: Option<std::time::Duration>,
    tools: ToolRegistry,
    ctx: ToolContext,
    messages: Arc<Vec<ChatMessage>>,
    max_steps: usize,
    /// Seconds between mid-turn goal reminders
    /// ([`AgentConfig::goal_nudge_timeout_secs`]). `None`/`0` disables them.
    goal_nudge_timeout_secs: Option<u64>,
    /// Seconds between mid-turn memory reminders
    /// ([`AgentConfig::memory_nudge_timeout_secs`]). `None`/`0` disables them.
    memory_nudge_timeout_secs: Option<u64>,
    /// How hard this agent retries a failing model call
    /// ([`AgentConfig::retry`]). One [`RetryBudget`] is minted from it per
    /// logical operation — see [`Agent::connect_and_drain`].
    retry_policy: RetryPolicy,
    /// Compact proactively when the context fills ([`AgentConfig::auto_compact`]).
    auto_compact: bool,
    /// Configured proactive-compaction size ([`AgentConfig::auto_compact_size`]):
    /// a share of the window or an absolute count. `None` leaves the threshold to
    /// the policy's default — the share on a window of at least
    /// [`DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW`] tokens, the context-full trigger
    /// below it.
    auto_compact_size: Option<AutoCompactSize>,
    /// The decision an unusable or clamped `auto_compact_size` notice was last
    /// reported for — window, reserve and floor — so a model switch or a
    /// `/reload` that changes the answer reports once again rather than every
    /// round. The outer `Option` distinguishes "never reported" from "reported
    /// while the window was unknown".
    auto_compact_size_noted: Option<(Option<u32>, u32, u32)>,
    /// Headroom left below the window when deciding to compact
    /// ([`AgentConfig::compaction_reserved`]).
    compaction_reserved: u32,
    /// The model's context window, when known — the denominator for the
    /// compaction trigger. Learned lazily by [`Agent::ensure_context_window`] when
    /// the config did not carry one, and cleared on every model/provider change.
    context_window: Option<u32>,
    /// We have already tried to discover `context_window` for the current model.
    /// Stops a provider that reports nothing from being re-probed every round.
    context_window_probed: bool,
    /// Turn counter for TODO ageing, and when each completed item was first seen
    /// finished. See [`age_completed_todos`].
    todo_turn: u64,
    todo_completed_at: HashMap<String, u64>,
    todo_ttl: u64,
    /// The LSP policy this agent was built with (`/doctor` reports it), and the
    /// idle window an `auto` server is stopped after.
    lsp_mode: LspMode,
    lsp_idle_secs: u64,
    /// The prompt-token reading at which a proactive compaction last failed, so
    /// a summariser that fails for a non-transient reason (a 401, a model that
    /// refuses the request) is not retried on every subsequent round.
    ///
    /// A reading rather than a flag because the suppression has to end: see
    /// [`Agent::self_compact_suppressed`]. `None` means the last attempt
    /// succeeded, or none has run.
    self_compact_failed_at: Option<u32>,
    /// How this compaction cycle's pre-compaction memory nudge stands. `None`
    /// until the cycle nudges; then how many times it has been pushed and where
    /// the last copy ends in `messages`, so compaction can wait for the model's
    /// answer (a memory tool call, or a reply with no tool calls) and repeat
    /// the reminder while it waits. Cleared when a compaction replaces the
    /// history ([`Agent::compact`]) or the conversation is cleared/replaced
    /// ([`Agent::clear`], [`Agent::set_messages`]), so each cycle gets its own
    /// nudge however many rounds the context stays over the trigger, and never
    /// reset per turn.
    compaction_memory_nudge: Option<CompactionNudge>,
    /// Optional request parameters this endpoint has rejected as unsupported
    /// (see [`Agent::drop_unsupported_param`]). Already cleared from `client`;
    /// kept so the negotiation is not re-probed, and so the summariser knows not
    /// to re-add a cap the endpoint refuses.
    unsupported_params: Vec<hrdr_llm::UnsupportedParam>,
    /// This agent has already said that its endpoint looks like it isn't parsing
    /// tool calls (see `turn_loop`'s `looks_like_unparsed_tool_call`). Latched:
    /// the condition persists for the whole session — the server would have to be
    /// restarted with different flags — so repeating it every round would be
    /// noise on top of an already-degraded run.
    tool_syntax_warned: bool,
    /// Recent turns kept verbatim through compaction ([`AgentConfig::compaction_tail_turns`]).
    compaction_tail_turns: usize,
    /// Token budget for the kept-verbatim compaction tail
    /// ([`AgentConfig::preserve_recent_tokens`]).
    preserve_recent_tokens: u32,
    /// Whether this agent reads instructions out of the working tree at all
    /// (`AGENTS.md`, project command dirs) — [`prompt::ProjectInstructions::Skip`]
    /// for a jailed agent.
    ///
    /// Kept here rather than re-derived, because `refresh_system` re-runs both
    /// discoveries on `/clear` and `set_cwd`: a gate applied only in the
    /// constructor would be undone by the first `set_cwd`.
    project_instructions: prompt::ProjectInstructions,
    /// Gathered `AGENTS.md` project instructions for the current cwd, if any.
    project_docs: prompt::AgentDocs,
    /// The last `refresh_system` found different project docs on disk than were in
    /// the prompt. Read by a frontend after `/new` to say so.
    project_docs_changed: bool,
    /// Configured `[[mcp]]` servers: connected once by [`Self::connect_mcp`]
    /// (which starts none in `jail`) and also forwarded into ACP sessions.
    mcp_configs: Vec<McpServerConfig>,
    /// Whether [`Self::connect_mcp`] has already connected [`Self::mcp_configs`].
    mcp_connected: bool,
    /// The live MCP connections (their tools hold clones too) and ACP agent,
    /// and the signal [`AgentHandle::retire`] shuts them down with.
    servers: servers::Servers,
    /// The language servers this agent started. A delegated agent has none: it
    /// borrows its parent's in `ctx.lsp`.
    own_lsp: Option<Arc<hrdr_tools::LspRegistry>>,
    /// Raw prompt-cache setting, re-resolved against the endpoint on a provider
    /// switch (see [`resolve_cache_mode`]).
    prompt_cache: Option<String>,
    /// Persona appended to the system prompt (a sub-agent's role); re-applied
    /// when the prompt is rebuilt on `clear`/`set_cwd`. `None` for the main agent.
    agent_prompt: Option<String>,
    /// Whether the memory tools + auto-loaded memory index are active; drives
    /// re-resolving the memory roots on `clear`/`set_cwd`.
    memory_enabled: bool,
    /// Base-directory override for memory storage (see [`AgentConfig::memory_dir`]),
    /// kept so the roots re-resolve correctly on `clear`/`set_cwd`.
    memory_dir: Option<PathBuf>,
    /// Roots that were set explicitly (see [`AgentConfig::memory_roots`]), kept so a
    /// rebuild never re-derives a scope the caller chose: a delegated sub-agent
    /// inherits the parent's roots while its cwd is narrower, and deriving from
    /// that cwd would silently move its project memory. Fixed for the agent's life
    /// — only a delegated agent sets them, and `set_cwd` is reachable only on the
    /// session host, so they cannot go stale behind a project switch.
    memory_roots: Option<(PathBuf, PathBuf)>,
    /// Names of the sub-agents available via the `task` tool (built-ins +
    /// discovered files + config), for `@name` mention routing in the frontend.
    agent_names: Vec<String>,
    /// The commands this agent can load, shared with the `command` tool. Re-discovered
    /// on `clear`/`set_cwd` so a project switch changes both the prompt listing and
    /// what the tool serves — one cell, so they cannot disagree.
    commands: commands::SharedCommands,
    /// The skill bundles this agent can load, shared with the `skill` tool — the
    /// same one-cell arrangement as `commands`, re-discovered on `clear`/`set_cwd`.
    skills: skills::SharedSkills,
    /// The agent's current tool names, shared with the `skill` tool so a
    /// built-in skill whose required tools are absent stays hidden from the
    /// prompt listing and from loading.
    skill_tools: skills::SharedToolNames,
    /// `JoinHandle`s for all running background sub-agent tasks (`task` with
    /// `background: true`), keyed by task id. Stored so [`Self::clear`] can
    /// abort them and so callers can query the live count.
    bg_handles: BgHandles,
    /// Shared concurrency slot tracker for delegated sub-agents, handed to both
    /// `SubagentTool` and restored sub-agent workers so `max_readonly_subagents`
    /// and `max_write_subagents` caps apply across newly spawned and restored
    /// runs alike.
    subagent_slots: Arc<SubagentSlots>,
    /// Estimated USD spent this session: every model call of this agent plus
    /// every delegated sub-agent's (the `task` tool hands each sub-agent this
    /// same counter). Std mutex — held only long enough to add.
    cost_total: Arc<std::sync::Mutex<f64>>,
    /// Set once any call in this session ran on an unpriced model and was
    /// therefore excluded from `cost_total` (only reachable with
    /// [`AgentConfig::allow_unpriced`]). Shared across the whole sub-agent tree
    /// like `cost_total`, so a single unpriced call anywhere makes the reported
    /// session total a floor ("≥ $X"), not a complete figure.
    cost_partial: Arc<std::sync::atomic::AtomicBool>,
    /// Price-card memo for the current identity, so the catalog isn't re-read on
    /// every usage event. The inner `None` remembers an unpriced model (e.g. a
    /// local server).
    cost_rates: Option<(ModelRef, Option<hrdr_llm::catalog::ModelCost>)>,
    /// Abort the turn before the next model call once `cost_total` reaches
    /// this many USD ([`AgentConfig::max_cost`]).
    max_cost: Option<f64>,
    /// Let a capped run proceed on an unpriced model, excluding those calls from
    /// the cap ([`AgentConfig::allow_unpriced`]). `false` = fail closed.
    allow_unpriced: bool,
    /// Lifecycle hooks from `[[hooks]]` entries with an `event` (the
    /// event-less entries become the post-edit file hooks in `ctx.hooks`).
    /// Both stay empty when the effective sandbox mode is `jail`; see
    /// `Agent::new`. Arc: cloned into each tool call's future for the pre/post
    /// tool events.
    event_hooks: Arc<Vec<hrdr_tools::EventHook>>,
    /// Live ACP subprocess session when the active provider is ACP-backed.
    /// Lazily initialized on the first turn and reused while `(spec, cwd)`
    /// matches; dropped on provider switch, `clear()`, `set_cwd()`, or drop.
    acp_session: Option<acp::session::AcpSession>,
    /// The live ACP session's quota source, shared with [`AgentHandle`] so the
    /// status bar and `/usage` read and refresh it without the agent's lock.
    acp_quota: acp::quota::AcpQuotaSlot,
    /// Persisted remote ACP session binding restored from a saved
    /// [`SessionState`] and awaiting reattachment on the next ACP turn via
    /// `session/resume` or `session/load`.
    pending_acp_resume: Option<PersistedAcpSession>,
    /// Optional pre-connected ACP client injected by callers/tests via
    /// [`Agent::set_acp_client`] to avoid spawning an external subprocess.
    acp_client_override: Option<Arc<acp::AcpClient>>,
}

/// **Fail fast on a typo'd model.** Everything the local catalogs can already say
/// about the identity an agent is about to run on — nothing, most of the time, which
/// is the point.
///
/// Zero network, so it is affordable at construction and on every identity change:
/// [`validate::validate_identity_in`] reads only caches already on disk, and its
/// models.dev arm is [`models::preflight_model`] (which names the closest known id
/// when it flags one). An unresolved ChatGPT entitlement question
/// ([`Identity::Unconfirmed`]) is dropped here rather than settled — settling one
/// costs a request, and a model switch is not the place to spend one. The launch gate
/// and the `/model` edge still confirm it.
fn preflight_notices(
    providers: &HashMap<String, ProviderConfig>,
    resolved: &ResolvedModel,
) -> Vec<String> {
    let mut notices = match validate::validate_identity_in(providers, resolved) {
        validate::Identity::Known(warnings) => warnings,
        validate::Identity::Unconfirmed(_) => Vec::new(),
    };
    if resolved.is_codex_oauth() || resolved.is_chatgpt_plan() {
        let model = resolved.reference().model();
        let metadata = if resolved.is_chatgpt_plan() {
            chatgpt_plan::cached_model(model)
        } else {
            chatgpt_models::cached_model(model)
                .or_else(|| chatgpt_models::builtin_protocol_metadata(model))
        };
        if metadata
            .as_ref()
            .and_then(|model| model.tool_mode.as_deref())
            == Some("code_mode_only")
        {
            notices.push(
                "This model is catalogued as `code_mode_only`. hrdr keeps basic Responses Lite \
                 text/tool transport enabled through its direct function tools, but does not \
                 provide Codex's code-mode interpreter."
                    .to_string(),
            );
        }
    }
    notices
}

/// The notice shown when enabled `[[mcp]]` servers are configured but turned
/// off because the effective sandbox mode is `jail`.
pub const MCP_OFF_IN_JAIL_NOTICE: &str = "MCP: configured servers are off in jail";

/// The notice shown when `[[hooks]]` are configured but turned off because the
/// effective sandbox mode is `jail`.
pub const HOOKS_OFF_IN_JAIL_NOTICE: &str = "hooks: configured hooks are off in jail";

/// Whether `hooks` are configured and off because `sandbox_mode` is `jail` —
/// the single source for the hooks notice's condition.
pub fn hooks_off_in_jail(sandbox_mode: hrdr_tools::SandboxMode, hooks: &[HookConfig]) -> bool {
    sandbox_mode == hrdr_tools::SandboxMode::Jail && !hooks.is_empty()
}

/// The initial delegation-runtime projection for `config`. The single place the
/// live-state cell is built from a config, so `Agent::new` and any other
/// constructor cannot seed it differently.
fn new_delegation_runtime(
    config: &AgentConfig,
    resolved: &ResolvedModel,
) -> SharedDelegationRuntime {
    Arc::new(Mutex::new(DelegationRuntime {
        public: PublicModelRuntime {
            reference: config.model.clone(),
            effort: config.effort.clone(),
            delegation_enabled: config.subagents,
        },
        endpoint: DelegationEndpoint {
            resolved: resolved.clone(),
            effort: config.effort.clone(),
        },
        explicit_subagent_model: config.subagent_model.clone(),
    }))
}

// Re-exports consumers need without reaching into sub-crates.
/// The phrase a provider's non-2xx diagnostic opens with — re-exported so a
/// frontend can strip it without a direct `hrdr-llm` dependency.
pub use hrdr_llm::CHAT_ENDPOINT_PHRASE;
pub use hrdr_llm::CHATGPT_USAGE_URL;
pub use hrdr_llm::ChatMessage as Message;
/// The type of [`AgentConfig::retry`] — re-exported so a frontend can name it
/// (a test pointing an agent at a dead endpoint wants `max_attempts: 1`)
/// without a direct `hrdr-llm` dependency.
pub use hrdr_llm::RetryPolicy;
pub use hrdr_llm::Role as MessageRole;
/// The models.dev catalog (context windows, price cards, effort levels) —
/// re-exported so frontends don't need a direct `hrdr-llm` dependency.
pub use hrdr_llm::catalog;
/// A provider endpoint as it may be shown, without its credentials.
pub use hrdr_llm::display_endpoint;
/// hrdr's own temp-file names (`.<name>.hrdr-tmp-<pid>-<seq>`) — re-exported
/// so a frontend can skip them without a direct `hrdr-llm` dependency.
pub use hrdr_llm::is_hrdr_temp_name;
/// Whether a reasoning-effort label is a level actually sent as `reasoning_effort`
/// (`minimal`/`low`/`medium`/`high`) rather than a display-only label.
pub use hrdr_llm::normalize_effort;
pub use hrdr_llm::{
    CompactionReason,
    MessageOrigin,
};
/// The provider's own rate-limit/quota report ([`AgentUsage::rate_limits`]) —
/// re-exported so a frontend can name it without a direct `hrdr-llm`
/// dependency, the same way [`RetryPolicy`] is.
pub use hrdr_llm::{
    RateLimitBucket,
    RateLimits,
};
pub use hrdr_tools::TodoItem as Todo;
pub use hrdr_tools::{
    AskKind,
    AskQueue,
    AskReply,
    AskRequest,
    DEFAULT_MAX_ASK_OPTIONS,
    MAX_ASK_OPTIONS,
    MIN_ASK_OPTIONS,
    SessionIds,
};
pub use hrdr_tools::{
    Goal,
    GoalOp,
    GoalOutcome,
    GoalStatus,
    apply_goal_op,
};

/// Downgrade `messages` out of the tool-call protocol entirely — no
/// `Role::Tool` message and no assistant `tool_calls` survive.
///
/// The compaction summarizer and the max-steps wrap-up round both send a
/// request with `tools` omitted (they want prose back, not more tool calls),
/// but the native Anthropic Messages API 400s any request whose history still
/// carries tool_use/tool_result blocks unless `tools` is also defined. Neither
/// caller can supply `tools` — the summarizer isn't offered any, and the
/// wrap-up round omits them on purpose to force a text answer — so the fix is
/// to strip the protocol from the messages before they're sent:
///
/// - a `Role::Tool` result becomes a plain `Role::User` text message, prefixed
///   so it still reads as a tool result to the model.
/// - an assistant message's `tool_calls` are dropped. Its text, if any, is
///   kept verbatim; if it had *only* tool_calls (no text), it is replaced with
///   a short note naming the calls so that turn isn't silently erased.
///
/// This also neutralizes a dangling tool_calls message (e.g. history left by
/// an Esc-cancelled tool round, when `repair_dangling_tool_calls` hasn't run):
/// with every `tool_calls` field stripped, there is nothing left to dangle.
///
/// **The provider's own reasoning artifacts go with them.** An Anthropic
/// thinking block and an OpenAI Responses reasoning item are both minted
/// *alongside* the tool call they preceded, and both are replayed as opaque,
/// signed/encrypted state that claims that call is still there. Strip the call
/// and keep the artifact and the request describes a turn that never happened:
/// the Responses API is explicit that a reasoning item must be followed by the
/// item it was produced with, and rejects histories where it isn't
/// (`Item 'rs_…' of type 'reasoning' was provided without its required
/// following item`). The tool protocol and the reasoning state are one package —
/// half of it cannot be removed.
fn flatten_tool_protocol(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    /// Drop the provider-native reasoning state from a flattened message.
    fn strip_reasoning(mut m: ChatMessage) -> ChatMessage {
        m.anthropic_thinking_blocks.clear();
        m.responses_reasoning_items.clear();
        m
    }
    messages
        .iter()
        .map(|m| match m.role {
            Role::Tool => {
                let body = m.content.as_deref().unwrap_or_default();
                ChatMessage::user(format!("[tool result] {body}"))
            }
            Role::Assistant if m.tool_calls.is_some() => {
                let names: Vec<&str> = m
                    .tool_calls
                    .iter()
                    .flatten()
                    .map(|c| c.function.name.as_str())
                    .collect();
                let text = match m.content.as_deref() {
                    Some(t) if !t.trim().is_empty() => t.to_string(),
                    _ => format!("[called tools: {}]", names.join(", ")),
                };
                strip_reasoning(ChatMessage {
                    content: Some(text),
                    tool_calls: None,
                    ..m.clone()
                })
            }
            // A plain assistant turn keeps its text, but not the reasoning state
            // that belongs to the flattened calls around it.
            _ => strip_reasoning(m.clone()),
        })
        .collect()
}

/// strftime format for the per-turn user timestamp (`2026-07-16 14:30:05
/// +08:00`). Shared by the stamp and [`strip_user_timestamp`] so they can't
/// drift apart.
const USER_TIMESTAMP_FMT: &str = "%Y-%m-%d %H:%M:%S %:z";

/// A user-role message, prefixed with an immutable local-time stamp so the
/// model can track wall-clock time and date across a long session (the system
/// prompt's `Date:` line is set when the prompt was last built and can be days
/// old; a per-turn stamp is as fresh as the message). The base prompt tells the
/// model what the stamp is.
///
/// The stamp is baked into the message content once, at creation, and never
/// re-rendered — so historical messages stay byte-identical and the prompt
/// cache prefix is never invalidated, and it persists verbatim in the session
/// file.
///
/// Everything that enters history through `Agent::push_user_message` (and its
/// `_with` form) is stamped: the user's typed turn, steering, peer messages,
/// sub-agent reports, and the harness's goal, TODO and wrap-up reminders. Three
/// user-role paths are not: `Agent::push_user_note` (the TUI's `!command`
/// record and its hidden setup notes such as `/init` and `/goal`), compaction's
/// continuation summary (`MessageOrigin::Summary`, built in `compaction.rs`),
/// and the `[tool result]` messages [`flatten_tool_protocol`] makes out of tool
/// results.
fn timestamped_user_message(text: impl Into<String>) -> ChatMessage {
    let now = jiff::ZonedDateTime::now().strftime(USER_TIMESTAMP_FMT);
    ChatMessage::user(format!("[{now}] {}", text.into()))
}

/// Strip the leading `[timestamp] ` prefix that `timestamped_user_message`
/// adds. The stamp is for the model; anything that shows a user turn's text to
/// a human (deriving a session name, a picker label) should strip it first.
///
/// Only strips a `[...]` group that actually parses as `USER_TIMESTAMP_FMT`,
/// so a user message that genuinely begins with its own bracketed text is left
/// untouched.
pub fn strip_user_timestamp(content: &str) -> &str {
    let Some(rest) = content.strip_prefix('[') else {
        return content;
    };
    let Some(close) = rest.find("] ") else {
        return content;
    };
    if jiff::Timestamp::strptime(USER_TIMESTAMP_FMT, &rest[..close]).is_ok() {
        &rest[close + 2..]
    } else {
        content
    }
}

#[cfg(test)]
mod mock_server;

#[cfg(test)]
mod lib_tests;
