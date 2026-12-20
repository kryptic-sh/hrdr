//! Provider-agnostic usage snapshots and the local append-only usage ledger.
//!
//! Every provider backend (OAuth subscription, prepaid credit-balance API,
//! metered API, or ACP) maps its live usage, quotas, and balances into
//! [`ProviderUsageSnapshot`]. Weekly and monthly per-provider spend and token
//! totals are aggregated from `<data_dir>/usage-ledger.jsonl`, an owner-only
//! append-only JSONL file written at the end of every completed model turn.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::AddAssign;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};

use crate::config::{
    AgentConfig, BUILTIN_PROVIDERS, ProviderAuthState, ResolvedProviderKind,
    provider_auth_state_with, resolve_api_key, resolve_provider_in,
};
use crate::model_ref::ProviderName;

/// HTTP timeout for remote provider balance/usage lookups (DeepSeek, OpenRouter).
pub const PROVIDER_USAGE_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum number of concurrent remote provider balance/usage requests.
const PROVIDER_USAGE_MAX_CONCURRENCY: usize = 4;

/// Rolling 7-day window in seconds for weekly usage aggregation.
pub const WEEK_WINDOW_SECS: u64 = 7 * 86_400;

/// Rolling 30-day window in seconds for monthly usage aggregation.
pub const MONTH_WINDOW_SECS: u64 = 30 * 86_400;

/// Maximum bytes read from the tail of the usage ledger during aggregation
/// (**16 MiB**). Bounds memory and I/O even if a long-lived ledger grows large;
/// reading from the tail ensures recent 7-day and 30-day entries are retained.
pub const USAGE_LEDGER_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// How a provider authenticates and connects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthKind {
    #[serde(rename = "oauth")]
    OAuth,
    ApiKey,
    Acp,
    Local,
}

/// Where a snapshot's remote usage figures came from, so a consumer can say
/// how they were obtained and how fresh they can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// The headers of a model response (Anthropic's `anthropic-ratelimit-*`).
    ResponseHeaders,
    /// A usage event inside a model response stream.
    StreamEvent,
    /// An ACP agent's `quota/status` reply or `quota/status_update` push.
    Acp,
    /// A 429 response that named the limit it hit.
    TooManyRequests,
    /// A request to the provider's own usage or balance endpoint.
    HttpFetch,
    /// No remote source: the snapshot carries the local ledger only.
    None,
}

/// Whether a [`QuotaPool`] can be drawn on, as ACP's quota RFD defines it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaPoolState {
    Available,
    Exhausted,
    /// Also every state this build does not know: the RFD has a client treat an
    /// unknown state as `unavailable`, so it reads as this arm.
    #[serde(other)]
    Unavailable,
}

/// How close a [`QuotaMeter`] is to its limit, as ACP's quota RFD defines it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaMeterStatus {
    Ok,
    Warning,
    Exceeded,
    /// A status this build does not know. Neutral: shown as neither healthy nor
    /// in trouble.
    #[serde(other)]
    Unknown,
}

/// One quota pool: a named allowance with one or more meters (for example a
/// plan's 5-hour and 7-day windows), shaped like a pool in ACP's quota RFD.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaPool {
    /// The source's own id for the pool, not interpreted.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Where the user can see or manage this pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub state: QuotaPoolState,
    #[serde(default)]
    pub meters: Vec<QuotaMeter>,
}

impl QuotaPool {
    /// The label to show: the pool's own, else its id.
    pub fn display_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.id)
    }
}

/// One meter of a [`QuotaPool`], shaped like a meter in ACP's quota RFD. Every
/// figure is optional because a source reports only what it knows, and none is
/// filled in by guessing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaMeter {
    /// The source's own id for the meter, not interpreted.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Share of the limit used, `0.0..=100.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    /// An ISO 4217 currency code or a lowercase unit (`requests`, `tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Length of the rolling window the meter counts over, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
    /// Unix epoch seconds when the meter resets, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<QuotaMeterStatus>,
}

impl QuotaMeter {
    /// The label to show: the meter's own, else its id.
    pub fn display_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.id)
    }

    /// Share of the limit used, `0.0..=100.0`: the reported percentage, else
    /// `used / limit` when both were reported and the limit is positive. `None`
    /// when neither gives a finite figure.
    pub fn percent_used(&self) -> Option<f64> {
        let pct = self.used_pct.filter(|p| p.is_finite()).or_else(|| {
            let (used, limit) = (self.used?, self.limit?);
            (limit > 0.0).then(|| used / limit * 100.0)
        })?;
        pct.is_finite().then(|| pct.clamp(0.0, 100.0))
    }
}

/// One currency balance reported by a prepaid / credit-balance provider
/// (for example DeepSeek or OpenRouter).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrepaidBalance {
    pub currency: String,
    pub total: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topped_up: Option<f64>,
    pub is_available: bool,
}

/// Aggregated spend, token counts, and request count over a rolling period
/// (weekly or monthly).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PeriodTotals {
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub requests: u64,
}

impl PeriodTotals {
    /// Fold one [`UsageLedgerEntry`] into these period totals.
    pub fn accumulate(&mut self, entry: &UsageLedgerEntry) {
        if entry.cost_usd.is_finite() && entry.cost_usd > 0.0 {
            self.cost_usd += entry.cost_usd;
        }
        self.input_tokens = self.input_tokens.saturating_add(entry.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(entry.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(entry.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(entry.cache_write_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(entry.reasoning_tokens);
        self.requests = self.requests.saturating_add(1);
    }
}

impl AddAssign for PeriodTotals {
    fn add_assign(&mut self, rhs: Self) {
        if rhs.cost_usd.is_finite() && rhs.cost_usd > 0.0 {
            self.cost_usd += rhs.cost_usd;
        }
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(rhs.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(rhs.cache_write_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(rhs.reasoning_tokens);
        self.requests = self.requests.saturating_add(rhs.requests);
    }
}

/// The billing / quota shape a provider exposes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderBilling {
    Subscription {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<String>,
        #[serde(default)]
        pools: Vec<QuotaPool>,
    },
    Prepaid {
        #[serde(default)]
        balances: Vec<PrepaidBalance>,
    },
    Metered,
    Acp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<String>,
        #[serde(default)]
        pools: Vec<QuotaPool>,
    },
}

/// Provider-agnostic usage, quota, balance, and local spend snapshot for one
/// connected provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsageSnapshot {
    pub provider: String,
    pub auth_kind: ProviderAuthKind,
    pub billing: ProviderBilling,
    #[serde(default)]
    pub weekly: PeriodTotals,
    #[serde(default)]
    pub monthly: PeriodTotals,
    /// The remote source consulted for quota/balance figures. Set even when
    /// consulting it failed; [`Self::error`] says so.
    pub source: UsageSource,
    /// Unix epoch seconds when remote quota/balance data was last fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<u64>,
    /// Non-fatal fetch error message, if the last refresh failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One line in `<data_dir>/usage-ledger.jsonl`: the token and cost delta from a
/// single completed model call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageLedgerEntry {
    /// Unix epoch seconds when the turn completed.
    pub ts: u64,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
}

/// `$XDG_DATA_HOME/hrdr/usage-ledger.jsonl`, or
/// `~/.local/share/hrdr/usage-ledger.jsonl`.
///
/// Uses the same `hjkl_xdg::data_dir("hrdr")` root as [`crate::sessions_dir`]
/// so `hrdr-test-support`'s sandbox ctor isolates it in every test binary.
pub fn usage_ledger_path() -> PathBuf {
    hjkl_xdg::data_dir("hrdr")
        .unwrap_or_else(|_| std::env::temp_dir().join("hrdr"))
        .join("usage-ledger.jsonl")
}

/// Append one [`UsageLedgerEntry`] to the default local usage ledger.
///
/// Best-effort: I/O and serialization errors are swallowed so ledger writes
/// never interrupt an active agent turn.
pub fn record_usage_ledger_entry(entry: &UsageLedgerEntry) {
    record_usage_ledger_entry_at(&usage_ledger_path(), entry);
}

/// Append one [`UsageLedgerEntry`] to `path` using owner-only permissions
/// (`0600` on Unix) and a single `O_APPEND` write.
///
/// Entries with all token counts equal to zero and no positive finite cost are
/// skipped. Non-finite or negative `cost_usd` values are sanitized to `0.0`
/// before serialization. Best-effort: I/O and serialization errors are
/// swallowed cleanly.
pub fn record_usage_ledger_entry_at(path: &Path, entry: &UsageLedgerEntry) {
    let sanitized_cost = if entry.cost_usd.is_finite() && entry.cost_usd > 0.0 {
        entry.cost_usd
    } else {
        0.0
    };
    if entry.input_tokens == 0
        && entry.output_tokens == 0
        && entry.cache_read_tokens == 0
        && entry.cache_write_tokens == 0
        && entry.reasoning_tokens == 0
        && sanitized_cost == 0.0
    {
        return;
    }

    let serialized = if sanitized_cost.to_bits() == entry.cost_usd.to_bits() {
        serde_json::to_vec(entry)
    } else {
        let mut clean = entry.clone();
        clean.cost_usd = sanitized_cost;
        serde_json::to_vec(&clean)
    };
    let Ok(mut line) = serialized else {
        return;
    };
    line.push(b'\n');

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && crate::auth::create_dir_owner_only(parent).is_err()
    {
        return;
    }

    let mut opts = hrdr_llm::owner_only_options();
    opts.create(true).append(true);
    let Ok(mut file) = opts.open(path) else {
        return;
    };
    let _ = file.write_all(&line);
}

/// Aggregate per-provider `(weekly, monthly)` [`PeriodTotals`] from the default
/// local usage ledger using rolling 7-day ([`WEEK_WINDOW_SECS`]) and 30-day
/// ([`MONTH_WINDOW_SECS`]) windows relative to `now_unix_secs`.
pub fn aggregate_usage_ledger(
    now_unix_secs: u64,
) -> BTreeMap<String, (PeriodTotals, PeriodTotals)> {
    aggregate_usage_ledger_at(&usage_ledger_path(), now_unix_secs)
}

/// Aggregate per-provider `(weekly, monthly)` [`PeriodTotals`] from `path`
/// using rolling 7-day and 30-day windows relative to `now_unix_secs`.
///
/// Missing or unreadable files return an empty map. Malformed or corrupt lines
/// (including invalid UTF-8) are skipped cleanly, and reads are capped to the
/// trailing [`USAGE_LEDGER_MAX_BYTES`] bytes of the file.
pub fn aggregate_usage_ledger_at(
    path: &Path,
    now_unix_secs: u64,
) -> BTreeMap<String, (PeriodTotals, PeriodTotals)> {
    aggregate_usage_ledger_at_with_limit(path, now_unix_secs, USAGE_LEDGER_MAX_BYTES)
}

fn aggregate_usage_ledger_at_with_limit(
    path: &Path,
    now_unix_secs: u64,
    max_bytes: u64,
) -> BTreeMap<String, (PeriodTotals, PeriodTotals)> {
    let Ok(mut file) = File::open(path) else {
        return BTreeMap::new();
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let skipped_head = if file_len > max_bytes {
        let offset = file_len - max_bytes;
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return BTreeMap::new();
        }
        true
    } else {
        false
    };

    let mut reader = BufReader::new(file.take(max_bytes));
    let mut buf = Vec::new();
    if skipped_head {
        // Discard the partial line landed on by the tail seek. Using raw byte
        // reads avoids failing if the seek landed mid-UTF-8 codepoint.
        if reader.read_until(b'\n', &mut buf).is_err() {
            return BTreeMap::new();
        }
        buf.clear();
    }

    let week_cutoff = now_unix_secs.saturating_sub(WEEK_WINDOW_SECS);
    let month_cutoff = now_unix_secs.saturating_sub(MONTH_WINDOW_SECS);
    let mut totals: BTreeMap<String, (PeriodTotals, PeriodTotals)> = BTreeMap::new();

    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if buf.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(entry) = serde_json::from_slice::<UsageLedgerEntry>(&buf) else {
            continue;
        };
        if entry.provider.is_empty() || entry.ts > now_unix_secs || entry.ts < month_cutoff {
            continue;
        }
        let (weekly, monthly) = totals.entry(entry.provider.clone()).or_default();
        monthly.accumulate(&entry);
        if entry.ts >= week_cutoff {
            weekly.accumulate(&entry);
        }
    }

    totals
}

/// Key balance and rolling spend metadata returned by OpenRouter's
/// `GET /api/v1/key` endpoint.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterKeyUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_daily: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_weekly: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_monthly: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_free_tier: Option<bool>,
}

fn redact_secret(msg: &str, secret: &str) -> String {
    if secret.is_empty() {
        msg.to_string()
    } else {
        msg.replace(secret, "[redacted]")
    }
}

fn parse_finite_f64(val: Option<&serde_json::Value>) -> Option<f64> {
    match val? {
        serde_json::Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn deepseek_balance_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let root = trimmed
        .strip_suffix("/v1")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    format!("{root}/user/balance")
}

fn openrouter_key_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let root = trimmed
        .strip_suffix("/api/v1")
        .or_else(|| trimmed.strip_suffix("/v1"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    format!("{root}/api/v1/key")
}

#[derive(Deserialize)]
struct DeepSeekBalanceResponse {
    #[serde(default)]
    is_available: bool,
    #[serde(default)]
    balance_infos: Vec<DeepSeekBalanceInfo>,
}

#[derive(Deserialize)]
struct DeepSeekBalanceInfo {
    #[serde(default)]
    currency: String,
    #[serde(default)]
    total_balance: Option<serde_json::Value>,
    #[serde(default)]
    granted_balance: Option<serde_json::Value>,
    #[serde(default)]
    topped_up_balance: Option<serde_json::Value>,
}

/// Fetch prepaid account balances from DeepSeek's `GET /user/balance` endpoint.
///
/// Strips a trailing `/v1` segment from `base_url` when present so both
/// `https://api.deepseek.com` and `https://api.deepseek.com/v1` target
/// `https://api.deepseek.com/user/balance`. Never includes `api_key` in
/// returned error messages.
pub async fn fetch_deepseek_balance(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<PrepaidBalance>, String> {
    let url = deepseek_balance_url(base_url);
    let resp = client
        .get(&url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(PROVIDER_USAGE_HTTP_TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            redact_secret(&format!("DeepSeek balance request failed: {err}"), api_key)
        })?;

    if !resp.status().is_success() {
        return Err(format!(
            "DeepSeek balance request failed with HTTP {}",
            resp.status().as_u16()
        ));
    }

    let body: DeepSeekBalanceResponse = hrdr_llm::capped_read::read_capped_json(
        resp,
        hrdr_llm::capped_read::MAX_STRUCTURED_JSON_BYTES,
    )
    .await
    .map_err(|err| {
        redact_secret(
            &format!("DeepSeek balance response parse failed: {err}"),
            api_key,
        )
    })?;

    let mut balances = Vec::with_capacity(body.balance_infos.len());
    for info in body.balance_infos {
        let currency = info.currency.trim();
        let Some(total) = parse_finite_f64(info.total_balance.as_ref()) else {
            return Err("DeepSeek balance response contained an invalid total_balance".to_string());
        };
        if currency.is_empty() {
            return Err("DeepSeek balance response contained an empty currency".to_string());
        }
        balances.push(PrepaidBalance {
            currency: currency.to_string(),
            total,
            granted: parse_finite_f64(info.granted_balance.as_ref()),
            topped_up: parse_finite_f64(info.topped_up_balance.as_ref()),
            is_available: body.is_available,
        });
    }
    Ok(balances)
}

#[derive(Deserialize)]
struct OpenRouterKeyEnvelope {
    data: OpenRouterKeyDataRaw,
}

#[derive(Deserialize)]
struct OpenRouterKeyDataRaw {
    #[serde(default)]
    limit: Option<serde_json::Value>,
    #[serde(default)]
    limit_remaining: Option<serde_json::Value>,
    #[serde(default)]
    usage_daily: Option<serde_json::Value>,
    #[serde(default)]
    usage_weekly: Option<serde_json::Value>,
    #[serde(default)]
    usage_monthly: Option<serde_json::Value>,
    #[serde(default)]
    is_free_tier: Option<bool>,
}

/// Fetch key credit limits and rolling usage from OpenRouter's
/// `GET /api/v1/key` endpoint.
///
/// Strips trailing `/api/v1` or `/v1` from `base_url` before appending
/// `/api/v1/key`. Never includes `api_key` in returned error messages.
pub async fn fetch_openrouter_key_usage(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
) -> Result<OpenRouterKeyUsage, String> {
    let url = openrouter_key_url(base_url);
    let resp = client
        .get(&url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(PROVIDER_USAGE_HTTP_TIMEOUT)
        .send()
        .await
        .map_err(|err| redact_secret(&format!("OpenRouter key request failed: {err}"), api_key))?;

    if !resp.status().is_success() {
        return Err(format!(
            "OpenRouter key request failed with HTTP {}",
            resp.status().as_u16()
        ));
    }

    let body: OpenRouterKeyEnvelope = hrdr_llm::capped_read::read_capped_json(
        resp,
        hrdr_llm::capped_read::MAX_STRUCTURED_JSON_BYTES,
    )
    .await
    .map_err(|err| {
        redact_secret(
            &format!("OpenRouter key response parse failed: {err}"),
            api_key,
        )
    })?;

    Ok(OpenRouterKeyUsage {
        limit: parse_finite_f64(body.data.limit.as_ref()),
        limit_remaining: parse_finite_f64(body.data.limit_remaining.as_ref()),
        usage_daily: parse_finite_f64(body.data.usage_daily.as_ref()),
        usage_weekly: parse_finite_f64(body.data.usage_weekly.as_ref()),
        usage_monthly: parse_finite_f64(body.data.usage_monthly.as_ref()),
        is_free_tier: body.data.is_free_tier,
    })
}

/// Convert live [`hrdr_llm::RateLimits`] buckets into one [`QuotaPool`], one
/// meter per bucket, with reset times relative to `now_unix_secs`.
///
/// `None` when no bucket has a positive limit, so a snapshot never carries an
/// empty pool.
pub fn quota_pool_from_rate_limits(
    limits: &hrdr_llm::RateLimits,
    now_unix_secs: u64,
) -> Option<QuotaPool> {
    let buckets = [
        ("requests", "requests", limits.requests),
        ("tokens", "tokens", limits.tokens),
        ("input-tokens", "tokens", limits.input_tokens),
        ("output-tokens", "tokens", limits.output_tokens),
    ];
    let mut meters = Vec::new();
    for (id, unit, bucket) in buckets {
        let Some(b) = bucket else {
            continue;
        };
        if b.limit == 0 {
            continue;
        }
        let used = b.limit.saturating_sub(b.remaining);
        let used_pct = ((used as f64 / b.limit as f64) * 100.0).clamp(0.0, 100.0);
        meters.push(QuotaMeter {
            id: id.to_string(),
            used_pct: Some(used_pct),
            used: Some(used as f64),
            limit: Some(b.limit as f64),
            remaining: Some(b.remaining as f64),
            unit: Some(unit.to_string()),
            resets_at: b
                .reset_in_seconds
                .map(|secs| now_unix_secs.saturating_add(secs)),
            ..QuotaMeter::default()
        });
    }
    (!meters.is_empty()).then(|| QuotaPool {
        id: "rate_limits".to_string(),
        label: Some("rate limits".to_string()),
        description: None,
        url: None,
        state: QuotaPoolState::Available,
        meters,
    })
}

/// Collect unified usage, balance, and quota snapshots across every connected
/// or configured provider (OAuth, prepaid APIs like DeepSeek & OpenRouter,
/// metered APIs, ACP, and local endpoints).
///
/// Loads rolling 7-day and 30-day totals once from the local usage ledger,
/// maps `live_oauth_rate_limits` onto any OAuth provider, merges `acp_tiers`
/// onto ACP providers, and concurrently fetches DeepSeek / OpenRouter remote
/// balances with bounded concurrency and a short timeout. Remote fetch errors
/// are recorded per-provider in [`ProviderUsageSnapshot::error`] without
/// failing the rest of the collection.
pub async fn collect_connected_provider_usage(
    cfg: &AgentConfig,
    live_oauth_rate_limits: Option<&hrdr_llm::RateLimits>,
    acp_tiers: &BTreeMap<String, String>,
) -> Vec<ProviderUsageSnapshot> {
    let now_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let client = reqwest::Client::builder()
        .timeout(PROVIDER_USAGE_HTTP_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let oauth_ready = crate::has_oauth_credentials(ResolvedProviderKind::ChatGptOAuth, "openai");
    collect_connected_provider_usage_with(
        cfg,
        live_oauth_rate_limits,
        acp_tiers,
        &usage_ledger_path(),
        now_unix_secs,
        &client,
        oauth_ready,
    )
    .await
}

struct ProviderCollectCandidate {
    provider: String,
    auth_kind: ProviderAuthKind,
    base_url: Option<String>,
    api_key: Option<String>,
    weekly: PeriodTotals,
    monthly: PeriodTotals,
    acp_tier: Option<String>,
}

async fn collect_connected_provider_usage_with(
    cfg: &AgentConfig,
    live_oauth_rate_limits: Option<&hrdr_llm::RateLimits>,
    acp_tiers: &BTreeMap<String, String>,
    ledger_path: &Path,
    now_unix_secs: u64,
    client: &reqwest::Client,
    oauth_ready: bool,
) -> Vec<ProviderUsageSnapshot> {
    let raw_ledger = aggregate_usage_ledger_at(ledger_path, now_unix_secs);
    let mut ledger: BTreeMap<String, (PeriodTotals, PeriodTotals)> = BTreeMap::new();
    for (raw_name, (w, m)) in raw_ledger {
        let canonical = ProviderName::new(&raw_name).as_str().to_string();
        let entry = ledger.entry(canonical).or_default();
        entry.0 += w;
        entry.1 += m;
    }

    let mut canonical_acp_tiers: BTreeMap<String, String> = BTreeMap::new();
    for (raw_name, tier) in acp_tiers {
        let trimmed = tier.trim();
        if !trimmed.is_empty() {
            let canonical = ProviderName::new(raw_name).as_str().to_string();
            canonical_acp_tiers.insert(canonical, trimmed.to_string());
        }
    }

    let parent_key = cfg.api_key.as_deref();
    let parent_base_url = Some(cfg.base_url.as_str());

    let mut candidate_names: BTreeSet<String> = BTreeSet::new();
    candidate_names.insert(cfg.model.provider().as_str().to_string());
    for name in cfg.providers.keys() {
        candidate_names.insert(ProviderName::new(name).as_str().to_string());
    }
    for &name in BUILTIN_PROVIDERS {
        if let Some(resolved) = resolve_provider_in(&cfg.providers, name) {
            let auth =
                provider_auth_state_with(name, &resolved, parent_key, parent_base_url, oauth_ready);
            if matches!(auth, ProviderAuthState::Key | ProviderAuthState::OAuth) {
                candidate_names.insert(name.to_string());
            }
        }
    }
    for name in ledger.keys() {
        candidate_names.insert(name.clone());
    }
    for name in canonical_acp_tiers.keys() {
        candidate_names.insert(name.clone());
    }

    let candidates: Vec<ProviderCollectCandidate> = candidate_names
        .into_iter()
        .map(|provider| {
            let resolved = resolve_provider_in(&cfg.providers, &provider);
            let auth_state = resolved.as_ref().map(|r| {
                provider_auth_state_with(&provider, r, parent_key, parent_base_url, oauth_ready)
            });
            let api_key = resolved
                .as_ref()
                .and_then(|r| resolve_api_key(&provider, r, parent_key, parent_base_url));
            let acp_tier = canonical_acp_tiers.get(&provider).cloned();
            let auth_kind =
                if resolved.as_ref().is_some_and(|r| r.acp.is_some()) || acp_tier.is_some() {
                    ProviderAuthKind::Acp
                } else if auth_state == Some(ProviderAuthState::OAuth) {
                    ProviderAuthKind::OAuth
                } else if resolved.as_ref().is_some_and(|r| !r.remote) {
                    ProviderAuthKind::Local
                } else {
                    ProviderAuthKind::ApiKey
                };
            let base_url = resolved
                .map(|r| r.base_url)
                .filter(|u| !u.trim().is_empty());
            let (weekly, monthly) = ledger.get(&provider).copied().unwrap_or_default();

            ProviderCollectCandidate {
                provider,
                auth_kind,
                base_url,
                api_key,
                weekly,
                monthly,
                acp_tier,
            }
        })
        .collect();

    let mut snapshots: Vec<ProviderUsageSnapshot> = stream::iter(candidates)
        .map(|cand| async move {
            let ProviderCollectCandidate {
                provider,
                auth_kind,
                base_url,
                api_key,
                mut weekly,
                mut monthly,
                acp_tier,
            } = cand;

            match auth_kind {
                ProviderAuthKind::Acp => ProviderUsageSnapshot {
                    provider,
                    auth_kind,
                    billing: ProviderBilling::Acp {
                        tier: acp_tier,
                        pools: Vec::new(),
                    },
                    weekly,
                    monthly,
                    source: UsageSource::None,
                    fetched_at: None,
                    error: None,
                },
                ProviderAuthKind::OAuth => {
                    let pools: Vec<QuotaPool> = live_oauth_rate_limits
                        .and_then(|rl| quota_pool_from_rate_limits(rl, now_unix_secs))
                        .into_iter()
                        .collect();
                    let (source, fetched_at) = if pools.is_empty() {
                        (UsageSource::None, None)
                    } else {
                        (UsageSource::ResponseHeaders, Some(now_unix_secs))
                    };
                    ProviderUsageSnapshot {
                        provider,
                        auth_kind,
                        billing: ProviderBilling::Subscription { tier: None, pools },
                        weekly,
                        monthly,
                        source,
                        fetched_at,
                        error: None,
                    }
                }
                ProviderAuthKind::ApiKey if provider == "deepseek" => {
                    if let (Some(base_url), Some(api_key)) = (base_url, api_key) {
                        match fetch_deepseek_balance(client, &base_url, &api_key).await {
                            Ok(balances) => ProviderUsageSnapshot {
                                provider,
                                auth_kind,
                                billing: ProviderBilling::Prepaid { balances },
                                weekly,
                                monthly,
                                source: UsageSource::HttpFetch,
                                fetched_at: Some(now_unix_secs),
                                error: None,
                            },
                            Err(err) => ProviderUsageSnapshot {
                                provider,
                                auth_kind,
                                billing: ProviderBilling::Prepaid {
                                    balances: Vec::new(),
                                },
                                weekly,
                                monthly,
                                source: UsageSource::HttpFetch,
                                fetched_at: None,
                                error: Some(err),
                            },
                        }
                    } else {
                        ProviderUsageSnapshot {
                            provider,
                            auth_kind,
                            billing: ProviderBilling::Prepaid {
                                balances: Vec::new(),
                            },
                            weekly,
                            monthly,
                            source: UsageSource::None,
                            fetched_at: None,
                            error: None,
                        }
                    }
                }
                ProviderAuthKind::ApiKey if provider == "openrouter" => {
                    if let (Some(base_url), Some(api_key)) = (base_url, api_key) {
                        match fetch_openrouter_key_usage(client, &base_url, &api_key).await {
                            Ok(usage) => {
                                let billing = if let Some(rem) =
                                    usage.limit_remaining.filter(|v| v.is_finite())
                                {
                                    ProviderBilling::Prepaid {
                                        balances: vec![PrepaidBalance {
                                            currency: "USD".to_string(),
                                            total: rem,
                                            granted: None,
                                            topped_up: None,
                                            is_available: rem > 0.0,
                                        }],
                                    }
                                } else {
                                    ProviderBilling::Metered
                                };
                                if let Some(w) = usage
                                    .usage_weekly
                                    .filter(|v| v.is_finite() && *v > weekly.cost_usd)
                                {
                                    weekly.cost_usd = w;
                                }
                                if let Some(m) = usage
                                    .usage_monthly
                                    .filter(|v| v.is_finite() && *v > monthly.cost_usd)
                                {
                                    monthly.cost_usd = m;
                                }
                                ProviderUsageSnapshot {
                                    provider,
                                    auth_kind,
                                    billing,
                                    weekly,
                                    monthly,
                                    source: UsageSource::HttpFetch,
                                    fetched_at: Some(now_unix_secs),
                                    error: None,
                                }
                            }
                            Err(err) => ProviderUsageSnapshot {
                                provider,
                                auth_kind,
                                billing: ProviderBilling::Metered,
                                weekly,
                                monthly,
                                source: UsageSource::HttpFetch,
                                fetched_at: None,
                                error: Some(err),
                            },
                        }
                    } else {
                        ProviderUsageSnapshot {
                            provider,
                            auth_kind,
                            billing: ProviderBilling::Metered,
                            weekly,
                            monthly,
                            source: UsageSource::None,
                            fetched_at: None,
                            error: None,
                        }
                    }
                }
                ProviderAuthKind::ApiKey | ProviderAuthKind::Local => ProviderUsageSnapshot {
                    provider,
                    auth_kind,
                    billing: ProviderBilling::Metered,
                    weekly,
                    monthly,
                    source: UsageSource::None,
                    fetched_at: None,
                    error: None,
                },
            }
        })
        .buffer_unordered(PROVIDER_USAGE_MAX_CONCURRENCY)
        .collect()
        .await;

    snapshots.sort_by(|a, b| a.provider.cmp(&b.provider));
    snapshots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_ledger_aggregates_weekly_and_monthly_totals_per_provider() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = dir.path().join("usage-ledger.jsonl");
        let now: u64 = 1_800_000_000;

        // Within 7 days (counts in both weekly and monthly).
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - 3_600,
                provider: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                cost_usd: 0.25,
                input_tokens: 1_000,
                output_tokens: 400,
                cache_read_tokens: 500,
                cache_write_tokens: 100,
                reasoning_tokens: 50,
            },
        );
        // Exactly at 7-day boundary (counts in both weekly and monthly).
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - WEEK_WINDOW_SECS,
                provider: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                cost_usd: 0.10,
                input_tokens: 200,
                output_tokens: 100,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );
        // Between 7 and 30 days (counts in monthly only).
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - (14 * 86_400),
                provider: "anthropic".into(),
                model: "claude-opus-4".into(),
                cost_usd: 1.50,
                input_tokens: 3_000,
                output_tokens: 1_200,
                cache_read_tokens: 250,
                cache_write_tokens: 75,
                reasoning_tokens: 300,
            },
        );
        // Older than 30 days (excluded from both).
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - MONTH_WINDOW_SECS - 1,
                provider: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                cost_usd: 9.99,
                input_tokens: 99_999,
                output_tokens: 99_999,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );
        // Second provider within 7 days.
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - 86_400,
                provider: "deepseek".into(),
                model: "deepseek-chat".into(),
                cost_usd: 0.05,
                input_tokens: 5_000,
                output_tokens: 2_000,
                cache_read_tokens: 1_000,
                cache_write_tokens: 0,
                reasoning_tokens: 400,
            },
        );

        let totals = aggregate_usage_ledger_at(&ledger, now);
        assert_eq!(totals.len(), 2);

        let (anth_week, anth_month) = totals.get("anthropic").expect("anthropic totals");
        assert!((anth_week.cost_usd - 0.35).abs() < 1e-9);
        assert_eq!(anth_week.input_tokens, 1_200);
        assert_eq!(anth_week.output_tokens, 500);
        assert_eq!(anth_week.cache_read_tokens, 500);
        assert_eq!(anth_week.cache_write_tokens, 100);
        assert_eq!(anth_week.reasoning_tokens, 50);
        assert_eq!(anth_week.requests, 2);

        assert!((anth_month.cost_usd - 1.85).abs() < 1e-9);
        assert_eq!(anth_month.input_tokens, 4_200);
        assert_eq!(anth_month.output_tokens, 1_700);
        assert_eq!(anth_month.cache_read_tokens, 750);
        assert_eq!(anth_month.cache_write_tokens, 175);
        assert_eq!(anth_month.reasoning_tokens, 350);
        assert_eq!(anth_month.requests, 3);

        let (ds_week, ds_month) = totals.get("deepseek").expect("deepseek totals");
        assert_eq!(ds_week, ds_month);
        assert!((ds_week.cost_usd - 0.05).abs() < 1e-9);
        assert_eq!(ds_week.input_tokens, 5_000);
        assert_eq!(ds_week.output_tokens, 2_000);
        assert_eq!(ds_week.cache_read_tokens, 1_000);
        assert_eq!(ds_week.reasoning_tokens, 400);
        assert_eq!(ds_week.requests, 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&ledger).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "usage ledger must be owner-only (0600)");
        }
    }

    #[test]
    fn usage_ledger_skips_corrupt_lines_and_handles_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist.jsonl");
        let now: u64 = 1_800_000_000;
        assert!(aggregate_usage_ledger_at(&missing, now).is_empty());

        let ledger = dir.path().join("corrupt.jsonl");
        let valid = serde_json::to_string(&UsageLedgerEntry {
            ts: now - 10,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            cost_usd: 0.42,
            input_tokens: 600,
            output_tokens: 300,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        })
        .unwrap();
        std::fs::write(
            &ledger,
            format!("not json at all\n\n{{\"ts\": \"bad\"}}\n{valid}\n{{\"truncated\": true"),
        )
        .unwrap();

        let totals = aggregate_usage_ledger_at(&ledger, now);
        assert_eq!(totals.len(), 1);
        let (weekly, monthly) = totals.get("openai").expect("openai totals");
        assert_eq!(weekly, monthly);
        assert!((weekly.cost_usd - 0.42).abs() < 1e-9);
        assert_eq!(weekly.input_tokens, 600);
        assert_eq!(weekly.output_tokens, 300);
        assert_eq!(weekly.requests, 1);
    }

    #[test]
    fn a_snapshot_with_several_pools_and_every_billing_variant_round_trips_through_serde() {
        let mut totals = PeriodTotals::default();
        totals += PeriodTotals {
            cost_usd: 2.75,
            input_tokens: 10_000,
            output_tokens: 4_000,
            cache_read_tokens: 2_500,
            cache_write_tokens: 500,
            reasoning_tokens: 800,
            requests: 12,
        };

        let snapshots = vec![
            ProviderUsageSnapshot {
                provider: "chatgpt".into(),
                auth_kind: ProviderAuthKind::OAuth,
                billing: ProviderBilling::Subscription {
                    tier: Some("Pro".into()),
                    pools: vec![
                        QuotaPool {
                            id: "codex".into(),
                            label: Some("Codex".into()),
                            description: Some("ChatGPT plan limits".into()),
                            url: Some("https://chatgpt.com/codex/settings/usage".into()),
                            state: QuotaPoolState::Available,
                            meters: vec![
                                QuotaMeter {
                                    id: "primary".into(),
                                    label: Some("5h".into()),
                                    used_pct: Some(42.5),
                                    window_secs: Some(18_000),
                                    resets_at: Some(1_800_010_000),
                                    status: Some(QuotaMeterStatus::Ok),
                                    ..QuotaMeter::default()
                                },
                                QuotaMeter {
                                    id: "secondary".into(),
                                    label: Some("weekly".into()),
                                    used_pct: Some(88.0),
                                    window_secs: Some(604_800),
                                    status: Some(QuotaMeterStatus::Warning),
                                    ..QuotaMeter::default()
                                },
                            ],
                        },
                        QuotaPool {
                            id: "credits".into(),
                            label: None,
                            description: None,
                            url: None,
                            state: QuotaPoolState::Exhausted,
                            meters: vec![QuotaMeter {
                                id: "balance".into(),
                                used: Some(5.0),
                                limit: Some(5.0),
                                remaining: Some(0.0),
                                unit: Some("USD".into()),
                                status: Some(QuotaMeterStatus::Exceeded),
                                ..QuotaMeter::default()
                            }],
                        },
                        QuotaPool {
                            id: "beta".into(),
                            label: None,
                            description: None,
                            url: None,
                            state: QuotaPoolState::Unavailable,
                            meters: vec![QuotaMeter {
                                id: "requests".into(),
                                status: Some(QuotaMeterStatus::Unknown),
                                ..QuotaMeter::default()
                            }],
                        },
                    ],
                },
                weekly: totals,
                monthly: totals,
                source: UsageSource::StreamEvent,
                fetched_at: Some(1_800_000_000),
                error: None,
            },
            ProviderUsageSnapshot {
                provider: "deepseek".into(),
                auth_kind: ProviderAuthKind::ApiKey,
                billing: ProviderBilling::Prepaid {
                    balances: vec![PrepaidBalance {
                        currency: "USD".into(),
                        total: 14.32,
                        granted: Some(2.0),
                        topped_up: Some(12.32),
                        is_available: true,
                    }],
                },
                weekly: totals,
                monthly: totals,
                source: UsageSource::HttpFetch,
                fetched_at: Some(1_800_000_000),
                error: None,
            },
            ProviderUsageSnapshot {
                provider: "openai".into(),
                auth_kind: ProviderAuthKind::ApiKey,
                billing: ProviderBilling::Metered,
                weekly: totals,
                monthly: totals,
                source: UsageSource::None,
                fetched_at: None,
                error: Some("temporary network error".into()),
            },
            ProviderUsageSnapshot {
                provider: "agy".into(),
                auth_kind: ProviderAuthKind::Acp,
                billing: ProviderBilling::Acp {
                    tier: Some("Ultra".into()),
                    pools: vec![QuotaPool {
                        id: "plan".into(),
                        label: Some("Plan".into()),
                        description: None,
                        url: None,
                        state: QuotaPoolState::Available,
                        meters: vec![QuotaMeter {
                            id: "five_hour".into(),
                            used_pct: Some(10.0),
                            window_secs: Some(18_000),
                            ..QuotaMeter::default()
                        }],
                    }],
                },
                weekly: PeriodTotals::default(),
                monthly: PeriodTotals::default(),
                source: UsageSource::Acp,
                fetched_at: Some(1_800_000_100),
                error: None,
            },
            ProviderUsageSnapshot {
                provider: "ollama".into(),
                auth_kind: ProviderAuthKind::Local,
                billing: ProviderBilling::Metered,
                weekly: PeriodTotals::default(),
                monthly: PeriodTotals::default(),
                source: UsageSource::None,
                fetched_at: None,
                error: None,
            },
        ];

        for snap in snapshots {
            let json = serde_json::to_string(&snap).expect("serialize snapshot");
            let decoded: ProviderUsageSnapshot =
                serde_json::from_str(&json).expect("deserialize snapshot");
            assert_eq!(decoded, snap);
        }
    }

    #[test]
    fn an_unknown_pool_state_reads_as_unavailable_and_an_unknown_meter_status_as_unknown() {
        let pool: QuotaPool = serde_json::from_value(serde_json::json!({
            "id": "plan",
            "state": "paused",
            "meters": [
                {"id": "five_hour", "status": "throttled"},
                {"id": "seven_day", "status": "warning"},
                {"id": "extra"}
            ]
        }))
        .expect("a pool with values this build does not know still decodes");
        assert_eq!(pool.state, QuotaPoolState::Unavailable);
        assert_eq!(pool.meters[0].status, Some(QuotaMeterStatus::Unknown));
        assert_eq!(pool.meters[1].status, Some(QuotaMeterStatus::Warning));
        assert_eq!(pool.meters[2].status, None);
    }

    #[test]
    fn every_quota_and_source_value_decodes_from_its_wire_spelling() {
        let decode = |value: &str| serde_json::Value::String(value.to_string());
        for (wire, state) in [
            ("available", QuotaPoolState::Available),
            ("exhausted", QuotaPoolState::Exhausted),
            ("unavailable", QuotaPoolState::Unavailable),
        ] {
            let decoded: QuotaPoolState = serde_json::from_value(decode(wire)).expect(wire);
            assert_eq!(decoded, state, "{wire}");
        }
        for (wire, status) in [
            ("ok", QuotaMeterStatus::Ok),
            ("warning", QuotaMeterStatus::Warning),
            ("exceeded", QuotaMeterStatus::Exceeded),
            ("unknown", QuotaMeterStatus::Unknown),
        ] {
            let decoded: QuotaMeterStatus = serde_json::from_value(decode(wire)).expect(wire);
            assert_eq!(decoded, status, "{wire}");
        }
        for (wire, source) in [
            ("response_headers", UsageSource::ResponseHeaders),
            ("stream_event", UsageSource::StreamEvent),
            ("acp", UsageSource::Acp),
            ("too_many_requests", UsageSource::TooManyRequests),
            ("http_fetch", UsageSource::HttpFetch),
            ("none", UsageSource::None),
        ] {
            let decoded: UsageSource = serde_json::from_value(decode(wire)).expect(wire);
            assert_eq!(decoded, source, "{wire}");
        }
    }

    #[test]
    fn a_meters_percent_used_falls_back_to_used_over_limit_and_never_leaves_its_range() {
        let reported = QuotaMeter {
            used_pct: Some(140.0),
            used: Some(1.0),
            limit: Some(10.0),
            ..QuotaMeter::default()
        };
        assert_eq!(reported.percent_used(), Some(100.0));
        let derived = QuotaMeter {
            used: Some(3.0),
            limit: Some(12.0),
            ..QuotaMeter::default()
        };
        assert_eq!(derived.percent_used(), Some(25.0));
        let no_limit = QuotaMeter {
            used: Some(3.0),
            limit: Some(0.0),
            ..QuotaMeter::default()
        };
        assert_eq!(no_limit.percent_used(), None);
        let over_limit = QuotaMeter {
            used: Some(15.0),
            limit: Some(10.0),
            ..QuotaMeter::default()
        };
        assert_eq!(over_limit.percent_used(), Some(100.0));
        let nan_reported = QuotaMeter {
            used_pct: Some(f64::NAN),
            used: Some(1.0),
            limit: Some(4.0),
            ..QuotaMeter::default()
        };
        assert_eq!(nan_reported.percent_used(), Some(25.0));
        let not_finite = QuotaMeter {
            used_pct: Some(f64::NAN),
            ..QuotaMeter::default()
        };
        assert_eq!(not_finite.percent_used(), None);
    }

    #[test]
    fn usage_ledger_excludes_future_timestamps_and_handles_small_now() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = dir.path().join("small-now.jsonl");
        let now: u64 = 1_000; // Smaller than WEEK_WINDOW_SECS.

        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: 500,
                provider: "openai".into(),
                model: "gpt-4.1".into(),
                cost_usd: 0.15,
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );
        // Strictly in the future relative to `now` — must be excluded.
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now + 1,
                provider: "openai".into(),
                model: "gpt-4.1".into(),
                cost_usd: 9.99,
                input_tokens: 50_000,
                output_tokens: 50_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );

        let totals = aggregate_usage_ledger_at(&ledger, now);
        let (weekly, monthly) = totals.get("openai").expect("openai totals");
        assert_eq!(weekly, monthly);
        assert!((weekly.cost_usd - 0.15).abs() < 1e-9);
        assert_eq!(weekly.input_tokens, 100);
        assert_eq!(weekly.output_tokens, 50);
        assert_eq!(weekly.requests, 1);
    }

    #[test]
    fn period_totals_ignores_non_finite_and_negative_costs() {
        let mut totals = PeriodTotals::default();
        for bad_cost in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.25] {
            totals.accumulate(&UsageLedgerEntry {
                ts: 100,
                provider: "openai".into(),
                model: "gpt-4.1".into(),
                cost_usd: bad_cost,
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            });
            totals += PeriodTotals {
                cost_usd: bad_cost,
                input_tokens: 1,
                output_tokens: 2,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                requests: 1,
            };
        }
        assert_eq!(totals.cost_usd, 0.0);
        assert_eq!(totals.input_tokens, 44);
        assert_eq!(totals.output_tokens, 28);
        assert_eq!(totals.requests, 8);
    }

    #[test]
    fn usage_ledger_skips_zero_token_entries_and_sanitizes_non_finite_cost() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = dir.path().join("sanitize.jsonl");
        let now: u64 = 1_800_000_000;

        // Zero-token + zero/non-finite cost must not even create the file.
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now,
                provider: "openai".into(),
                model: "gpt-4.1".into(),
                cost_usd: 0.0,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now,
                provider: "openai".into(),
                model: "gpt-4.1".into(),
                cost_usd: f64::NAN,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );
        assert!(
            !ledger.exists(),
            "zero-token entries should be skipped without creating the ledger"
        );

        // Non-zero tokens with NaN or negative cost must serialize with 0.0 (never null).
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - 10,
                provider: "openai".into(),
                model: "gpt-4.1".into(),
                cost_usd: f64::NAN,
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - 5,
                provider: "openai".into(),
                model: "gpt-4.1".into(),
                cost_usd: -3.5,
                input_tokens: 200,
                output_tokens: 100,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );

        let raw = std::fs::read_to_string(&ledger).expect("read ledger");
        assert!(
            !raw.contains("null"),
            "cost_usd must never serialize as null"
        );

        let totals = aggregate_usage_ledger_at(&ledger, now);
        let (weekly, _) = totals.get("openai").expect("openai totals");
        assert_eq!(weekly.cost_usd, 0.0);
        assert_eq!(weekly.input_tokens, 300);
        assert_eq!(weekly.output_tokens, 150);
        assert_eq!(weekly.requests, 2);
    }

    #[test]
    fn usage_ledger_recovers_from_tail_seek_mid_utf8_and_invalid_utf8_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = dir.path().join("utf8-tail.jsonl");
        let now: u64 = 1_800_000_000;

        // First line has multi-byte UTF-8 characters so a tail seek can land
        // mid-codepoint inside it.
        let line1 = serde_json::to_vec(&UsageLedgerEntry {
            ts: now - 30,
            provider: "anthropic".into(),
            model: "claude-🚀-🚀🚀🚀".into(),
            cost_usd: 1.0,
            input_tokens: 1_000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        })
        .unwrap();
        let line2 = serde_json::to_vec(&UsageLedgerEntry {
            ts: now - 20,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            cost_usd: 0.25,
            input_tokens: 400,
            output_tokens: 200,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        })
        .unwrap();
        let line3 = serde_json::to_vec(&UsageLedgerEntry {
            ts: now - 10,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            cost_usd: 0.75,
            input_tokens: 600,
            output_tokens: 300,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        })
        .unwrap();

        let mut raw = Vec::new();
        raw.extend_from_slice(&line1);
        raw.push(b'\n');
        let line1_end = raw.len();
        raw.extend_from_slice(&line2);
        raw.push(b'\n');
        // Corrupt line containing invalid UTF-8 bytes between two valid entries.
        raw.extend_from_slice(&[0xff, 0xfe, b'{', b'"', 0x80, b'\n']);
        raw.extend_from_slice(&line3);
        raw.push(b'\n');
        std::fs::write(&ledger, &raw).unwrap();

        // Pick a limit whose tail offset lands inside the 4-byte emoji in line1.
        let emoji_pos = raw
            .windows(4)
            .position(|w| w == "🚀".as_bytes())
            .expect("emoji bytes");
        assert!(emoji_pos + 1 < line1_end);
        let limit = (raw.len() - (emoji_pos + 1)) as u64;

        let totals = aggregate_usage_ledger_at_with_limit(&ledger, now, limit);
        // line1 was discarded by tail-seek, invalid UTF-8 line was skipped,
        // and both line2 and line3 were recovered cleanly.
        assert!(!totals.contains_key("anthropic"));
        let (weekly, monthly) = totals.get("openai").expect("openai totals");
        assert_eq!(weekly, monthly);
        assert!((weekly.cost_usd - 1.0).abs() < 1e-9);
        assert_eq!(weekly.input_tokens, 1_000);
        assert_eq!(weekly.output_tokens, 500);
        assert_eq!(weekly.requests, 2);
    }

    async fn spawn_mock_http_server<F>(max_requests: usize, handler: F) -> String
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock HTTP listener");
        let addr = listener.local_addr().expect("listener addr");
        tokio::spawn(async move {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = vec![0u8; 8192];
                let n = stream.read(&mut req_buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let auth = req_text
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("authorization")
                            .then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();

                let (status, body) = handler(path, &auth);
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{}", addr)
    }

    fn test_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("build no_proxy test client")
    }

    #[tokio::test]
    async fn deepseek_balance_fetcher_parses_string_and_numeric_balances_and_strips_v1() {
        let secret = "sk-deepseek-super-secret";
        let origin = spawn_mock_http_server(3, move |path, auth| {
            if path != "/user/balance" {
                return (404, format!(r#"{{"error":"unexpected path {path}"}}"#));
            }
            if auth != format!("Bearer {secret}") {
                return (401, r#"{"error":"bad auth"}"#.to_string());
            }
            (
                200,
                r#"{
                    "is_available": true,
                    "balance_infos": [
                        {
                            "currency": "USD",
                            "total_balance": "12.34",
                            "granted_balance": "0.00",
                            "topped_up_balance": "12.34"
                        },
                        {
                            "currency": "CNY",
                            "total_balance": 42.5,
                            "granted_balance": 2.5,
                            "topped_up_balance": 40.0
                        }
                    ]
                }"#
                .to_string(),
            )
        })
        .await;

        let client = test_http_client();
        // Calling with `/v1` suffix strips `/v1` and hits `/user/balance`.
        let with_v1 = fetch_deepseek_balance(&client, &format!("{origin}/v1"), secret)
            .await
            .expect("fetch with /v1 suffix");
        assert_eq!(with_v1.len(), 2);
        assert_eq!(with_v1[0].currency, "USD");
        assert!((with_v1[0].total - 12.34).abs() < 1e-9);
        assert_eq!(with_v1[0].granted, Some(0.0));
        assert_eq!(with_v1[0].topped_up, Some(12.34));
        assert!(with_v1[0].is_available);

        assert_eq!(with_v1[1].currency, "CNY");
        assert!((with_v1[1].total - 42.5).abs() < 1e-9);
        assert_eq!(with_v1[1].granted, Some(2.5));
        assert_eq!(with_v1[1].topped_up, Some(40.0));
        assert!(with_v1[1].is_available);

        // Calling without `/v1` also hits `/user/balance`.
        let bare = fetch_deepseek_balance(&client, &origin, secret)
            .await
            .expect("fetch without /v1 suffix");
        assert_eq!(bare, with_v1);

        // HTTP error must never leak the API key.
        let bad_key = "sk-never-leak-me";
        let err = fetch_deepseek_balance(&client, &origin, bad_key)
            .await
            .expect_err("wrong key should return 401");
        assert!(err.contains("401"), "{err}");
        assert!(!err.contains(bad_key), "error must not leak api key: {err}");
    }

    #[tokio::test]
    async fn openrouter_key_fetcher_parses_prepaid_limit_and_metered_usage() {
        let prepaid_key = "sk-or-prepaid";
        let metered_key = "sk-or-metered";
        let origin = spawn_mock_http_server(3, move |path, auth| {
            if path != "/api/v1/key" {
                return (404, format!(r#"{{"error":"unexpected path {path}"}}"#));
            }
            if auth == format!("Bearer {prepaid_key}") {
                (
                    200,
                    r#"{
                        "data": {
                            "limit": 25.0,
                            "limit_remaining": 14.25,
                            "usage_daily": 0.5,
                            "usage_weekly": 3.75,
                            "usage_monthly": 10.75,
                            "is_free_tier": false
                        }
                    }"#
                    .to_string(),
                )
            } else if auth == format!("Bearer {metered_key}") {
                (
                    200,
                    r#"{
                        "data": {
                            "limit": null,
                            "limit_remaining": null,
                            "usage_daily": 0.2,
                            "usage_weekly": 2.4,
                            "usage_monthly": 9.8,
                            "is_free_tier": false
                        }
                    }"#
                    .to_string(),
                )
            } else {
                (401, r#"{"error":"unauthorized"}"#.to_string())
            }
        })
        .await;

        let client = test_http_client();
        let prepaid = fetch_openrouter_key_usage(&client, &format!("{origin}/api/v1"), prepaid_key)
            .await
            .expect("fetch prepaid openrouter key");
        assert_eq!(prepaid.limit, Some(25.0));
        assert_eq!(prepaid.limit_remaining, Some(14.25));
        assert_eq!(prepaid.usage_daily, Some(0.5));
        assert_eq!(prepaid.usage_weekly, Some(3.75));
        assert_eq!(prepaid.usage_monthly, Some(10.75));
        assert_eq!(prepaid.is_free_tier, Some(false));

        let metered = fetch_openrouter_key_usage(&client, &format!("{origin}/v1"), metered_key)
            .await
            .expect("fetch metered openrouter key");
        assert_eq!(metered.limit, None);
        assert_eq!(metered.limit_remaining, None);
        assert_eq!(metered.usage_weekly, Some(2.4));
        assert_eq!(metered.usage_monthly, Some(9.8));

        let bad_key = "sk-or-secret-leak-check";
        let err = fetch_openrouter_key_usage(&client, &origin, bad_key)
            .await
            .expect_err("bad key should fail");
        assert!(err.contains("401"), "{err}");
        assert!(!err.contains(bad_key), "error must not leak api key: {err}");
    }

    #[tokio::test]
    async fn collect_connected_provider_usage_combines_oauth_prepaid_acp_and_ledger() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = dir.path().join("usage-ledger.jsonl");
        let now: u64 = 1_800_000_000;

        // Seed local ledger entries across providers (including an alias `anthropic` -> `claude`).
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - 3_600,
                provider: "anthropic".into(),
                model: "claude-sonnet-4".into(),
                cost_usd: 1.25,
                input_tokens: 10_000,
                output_tokens: 4_000,
                cache_read_tokens: 2_000,
                cache_write_tokens: 500,
                reasoning_tokens: 0,
            },
        );
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - 1_800,
                provider: "openrouter".into(),
                model: "anthropic/claude-sonnet-4".into(),
                cost_usd: 0.50,
                input_tokens: 1_000,
                output_tokens: 500,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            },
        );
        record_usage_ledger_entry_at(
            &ledger,
            &UsageLedgerEntry {
                ts: now - 900,
                provider: "agy".into(),
                model: "gemini-4-neon".into(),
                cost_usd: 0.0,
                input_tokens: 8_000,
                output_tokens: 2_000,
                cache_read_tokens: 4_000,
                cache_write_tokens: 0,
                reasoning_tokens: 600,
            },
        );

        let origin = spawn_mock_http_server(2, |path, _auth| match path {
            "/user/balance" => (
                200,
                r#"{
                    "is_available": true,
                    "balance_infos": [{
                        "currency": "USD",
                        "total_balance": "19.50",
                        "granted_balance": "1.50",
                        "topped_up_balance": "18.00"
                    }]
                }"#
                .to_string(),
            ),
            "/api/v1/key" => (
                200,
                r#"{
                    "data": {
                        "limit": null,
                        "limit_remaining": null,
                        "usage_weekly": 4.25,
                        "usage_monthly": 12.75,
                        "is_free_tier": false
                    }
                }"#
                .to_string(),
            ),
            other => (404, format!(r#"{{"error":"unexpected {other}"}}"#)),
        })
        .await;

        let mut cfg = AgentConfig::default();
        cfg.providers.insert(
            "deepseek".into(),
            crate::ProviderConfig {
                base_url: format!("{origin}/v1"),
                api_key: Some("ds-key".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "openrouter".into(),
            crate::ProviderConfig {
                base_url: format!("{origin}/api/v1"),
                api_key: Some("or-key".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "agy".into(),
            crate::ProviderConfig {
                kind: crate::ProviderProtocol::Acp,
                command: Some("agy".into()),
                args: vec!["acp".into()],
                ..Default::default()
            },
        );

        let live_limits = hrdr_llm::RateLimits {
            requests: Some(hrdr_llm::RateLimitBucket {
                limit: 100,
                remaining: 60,
                reset_in_seconds: Some(1_800),
            }),
            tokens: Some(hrdr_llm::RateLimitBucket {
                limit: 1_000_000,
                remaining: 750_000,
                reset_in_seconds: None,
            }),
            input_tokens: None,
            output_tokens: None,
        };
        let mut acp_tiers = BTreeMap::new();
        acp_tiers.insert("agy".to_string(), "Ultra".to_string());

        let client = test_http_client();
        let snapshots = collect_connected_provider_usage_with(
            &cfg,
            Some(&live_limits),
            &acp_tiers,
            &ledger,
            now,
            &client,
            true,
        )
        .await;

        let by_name: BTreeMap<&str, &ProviderUsageSnapshot> =
            snapshots.iter().map(|s| (s.provider.as_str(), s)).collect();

        // 1. OAuth provider (`openai`) maps live RateLimits into Subscription windows.
        let oauth = by_name.get("openai").expect("openai oauth snapshot");
        assert_eq!(oauth.auth_kind, ProviderAuthKind::OAuth);
        assert_eq!(oauth.source, UsageSource::ResponseHeaders);
        assert_eq!(oauth.fetched_at, Some(now));
        assert_eq!(oauth.error, None);
        match &oauth.billing {
            ProviderBilling::Subscription { tier, pools } => {
                assert_eq!(*tier, None);
                assert_eq!(pools.len(), 1, "the API buckets form one pool");
                assert_eq!(pools[0].state, QuotaPoolState::Available);
                let meters = &pools[0].meters;
                assert_eq!(meters.len(), 2);
                assert_eq!(meters[0].id, "requests");
                assert_eq!(meters[0].used_pct, Some(40.0));
                assert_eq!(meters[0].used, Some(40.0));
                assert_eq!(meters[0].limit, Some(100.0));
                assert_eq!(meters[0].remaining, Some(60.0));
                assert_eq!(meters[0].unit.as_deref(), Some("requests"));
                assert_eq!(meters[0].resets_at, Some(now + 1_800));
                assert_eq!(meters[1].id, "tokens");
                assert_eq!(meters[1].used_pct, Some(25.0));
                assert_eq!(meters[1].unit.as_deref(), Some("tokens"));
                assert_eq!(meters[1].resets_at, None);
            }
            other => panic!("expected Subscription billing, got {other:?}"),
        }

        // 2. DeepSeek fetches live prepaid balance.
        let deepseek = by_name.get("deepseek").expect("deepseek snapshot");
        assert_eq!(deepseek.auth_kind, ProviderAuthKind::ApiKey);
        assert_eq!(deepseek.source, UsageSource::HttpFetch);
        assert_eq!(deepseek.fetched_at, Some(now));
        assert_eq!(deepseek.error, None);
        assert_eq!(
            deepseek.billing,
            ProviderBilling::Prepaid {
                balances: vec![PrepaidBalance {
                    currency: "USD".into(),
                    total: 19.50,
                    granted: Some(1.50),
                    topped_up: Some(18.00),
                    is_available: true,
                }]
            }
        );

        // 3. OpenRouter metered key uses remote weekly/monthly spend when greater than ledger.
        let openrouter = by_name.get("openrouter").expect("openrouter snapshot");
        assert_eq!(openrouter.auth_kind, ProviderAuthKind::ApiKey);
        assert_eq!(openrouter.billing, ProviderBilling::Metered);
        assert_eq!(openrouter.fetched_at, Some(now));
        assert_eq!(openrouter.error, None);
        assert!((openrouter.weekly.cost_usd - 4.25).abs() < 1e-9);
        assert!((openrouter.monthly.cost_usd - 12.75).abs() < 1e-9);
        assert_eq!(openrouter.weekly.input_tokens, 1_000);

        // 4. ACP provider (`agy`) carries its tier and local ledger token totals.
        let acp = by_name.get("agy").expect("agy acp snapshot");
        assert_eq!(acp.auth_kind, ProviderAuthKind::Acp);
        assert_eq!(
            acp.billing,
            ProviderBilling::Acp {
                tier: Some("Ultra".into()),
                pools: Vec::new(),
            }
        );
        assert_eq!(acp.weekly.input_tokens, 8_000);
        assert_eq!(acp.weekly.reasoning_tokens, 600);

        // 5. Metered API provider (`claude`, folded from `anthropic` ledger entry).
        let claude = by_name.get("claude").expect("claude snapshot");
        assert_eq!(claude.auth_kind, ProviderAuthKind::ApiKey);
        assert_eq!(claude.billing, ProviderBilling::Metered);
        assert!((claude.weekly.cost_usd - 1.25).abs() < 1e-9);
        assert_eq!(claude.weekly.input_tokens, 10_000);
    }
}
