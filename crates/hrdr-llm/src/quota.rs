//! Provider-neutral account quota: pools of meters, shaped like ACP's quota
//! RFD.
//!
//! The types live here rather than in `hrdr-agent` so that a backend can fill
//! them; `hrdr-agent` re-exports them for its usage snapshots.

use serde::{Deserialize, Serialize};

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
