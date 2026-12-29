//! Provider-neutral account quota: pools of meters, shaped like ACP's quota
//! RFD, and [`QuotaReport`], the reading a backend takes off a model response.
//!
//! The types live here rather than in `hrdr-agent` because a backend fills them:
//! the Codex client turns its `x-codex-*` headers and `codex.rate_limits` stream
//! event into a [`QuotaReport`] on the client's own slot
//! ([`crate::Client::quota_report`]), an OpenCode Go endpoint does the same with
//! the 429 that names a spent limit, and `hrdr-agent` carries that report to
//! its usage snapshots unchanged.

use serde::{
    Deserialize,
    Serialize,
};

/// Where a snapshot's remote usage figures came from, so a consumer can say
/// how they were obtained and how fresh they can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// The headers of a model response (Codex's `x-codex-*`).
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
    /// Whether the pool can be used now; `None` when the source does not know
    /// (the RFD's absent `state`), which is neither healthy nor in trouble.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<QuotaPoolState>,
    #[serde(default)]
    pub meters: Vec<QuotaMeter>,
}

impl QuotaPool {
    /// The label to show: the pool's own, else its id.
    pub fn display_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.id)
    }

    /// Whether this pool was exhausted and every one of its meters has since
    /// reset (`resets_at` at or before `now`): the reading no longer says
    /// anything, so it is not shown. A pool with a meter that names no reset
    /// time never lapses, and neither does one that was not exhausted.
    pub fn lapsed(&self, now: u64) -> bool {
        self.state == Some(QuotaPoolState::Exhausted)
            && !self.meters.is_empty()
            && self
                .meters
                .iter()
                .all(|m| m.resets_at.is_some_and(|at| at <= now))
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
            (limit > 0.0).then_some(used / limit * 100.0)
        })?;
        pct.is_finite().then(|| pct.clamp(0.0, 100.0))
    }
}

/// A provider's own report of its account quota, read off a model response: its
/// pools and the plan tier it named.
///
/// Built by the backend that answered and held on the client's slot
/// ([`crate::Client::quota_report`]): the Codex backend fills it from its
/// responses, and an OpenCode Go endpoint from the 429 that names a spent
/// limit.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaReport {
    /// Where the latest reading in it came from: the response's headers, a
    /// usage event inside its stream, or a 429 that named its limit.
    pub source: UsageSource,
    /// Unix epoch seconds when the latest reading in it arrived.
    pub received_at: u64,
    /// The plan the provider named (Codex's `plan_type`), if it named one.
    pub tier: Option<String>,
    pub pools: Vec<QuotaPool>,
}

impl QuotaReport {
    /// Fold a later reading of the same account into this one.
    ///
    /// A reading may cover only some pools: a Codex stream event names one limit
    /// and the credits, where the response's headers named every limit. So each
    /// pool in `update` replaces the pool with its id, keeping the old pool's
    /// label when the update has none (the event carries no limit name), and a
    /// pool the update does not mention stays as it was. The tier, the source
    /// and the time are the update's, the tier only when it names one.
    pub fn merge(&mut self, update: QuotaReport) {
        for mut pool in update.pools {
            match self.pools.iter_mut().find(|p| p.id == pool.id) {
                Some(old) => {
                    if pool.label.is_none() {
                        pool.label = old.label.take();
                    }
                    *old = pool;
                }
                None => self.pools.push(pool),
            }
        }
        if update.tier.is_some() {
            self.tier = update.tier;
        }
        self.source = update.source;
        self.received_at = update.received_at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(id: &str, label: Option<&str>, used_pct: f64) -> QuotaPool {
        QuotaPool {
            id: id.to_string(),
            label: label.map(str::to_string),
            description: None,
            url: None,
            state: Some(QuotaPoolState::Available),
            meters: vec![QuotaMeter {
                id: "primary".to_string(),
                used_pct: Some(used_pct),
                ..QuotaMeter::default()
            }],
        }
    }

    #[test]
    fn an_exhausted_pool_lapses_once_every_meter_has_reset() {
        let exhausted = |resets: &[Option<u64>]| QuotaPool {
            state: Some(QuotaPoolState::Exhausted),
            meters: resets
                .iter()
                .map(|&resets_at| QuotaMeter {
                    id: "m".to_string(),
                    resets_at,
                    ..QuotaMeter::default()
                })
                .collect(),
            ..pool("go", None, 100.0)
        };
        assert!(!exhausted(&[Some(100)]).lapsed(99), "not reset yet");
        assert!(exhausted(&[Some(100)]).lapsed(100), "reset now");
        assert!(exhausted(&[Some(100)]).lapsed(101));
        assert!(
            !exhausted(&[Some(100), Some(200)]).lapsed(150),
            "one meter still spent"
        );
        assert!(!exhausted(&[None]).lapsed(u64::MAX), "no reset time named");
        assert!(!exhausted(&[]).lapsed(u64::MAX), "no meter to have reset");
        let mut available = exhausted(&[Some(100)]);
        available.state = Some(QuotaPoolState::Available);
        assert!(!available.lapsed(101), "only an exhausted reading lapses");
    }

    #[test]
    fn a_partial_reading_replaces_only_the_pools_it_names_and_keeps_their_labels() {
        let mut report = QuotaReport {
            source: UsageSource::ResponseHeaders,
            received_at: 100,
            tier: None,
            pools: vec![
                pool("codex", Some("GPT-5.5"), 10.0),
                pool("codex_other", None, 20.0),
            ],
        };
        report.merge(QuotaReport {
            source: UsageSource::StreamEvent,
            received_at: 200,
            tier: Some("plus".to_string()),
            pools: vec![pool("codex", None, 30.0), pool("credits", None, 0.0)],
        });

        assert_eq!(report.source, UsageSource::StreamEvent);
        assert_eq!(report.received_at, 200);
        assert_eq!(report.tier.as_deref(), Some("plus"));
        let ids: Vec<&str> = report.pools.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["codex", "codex_other", "credits"]);
        assert_eq!(report.pools[0].meters[0].used_pct, Some(30.0), "replaced");
        assert_eq!(
            report.pools[0].label.as_deref(),
            Some("GPT-5.5"),
            "an update with no label keeps the name the headers gave"
        );
        assert_eq!(report.pools[1].meters[0].used_pct, Some(20.0), "untouched");

        report.merge(QuotaReport {
            source: UsageSource::ResponseHeaders,
            received_at: 300,
            tier: None,
            pools: Vec::new(),
        });
        assert_eq!(
            report.tier.as_deref(),
            Some("plus"),
            "a reading that names no plan does not forget the one named before"
        );
    }
}
