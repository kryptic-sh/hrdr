//! Provider-agnostic usage snapshots and the local append-only usage ledger.
//!
//! Every provider backend (OAuth subscription, prepaid credit-balance API,
//! metered API, or ACP) maps its live usage, quotas, and balances into
//! [`ProviderUsageSnapshot`]. Weekly and monthly per-provider spend and token
//! totals are aggregated from `<data_dir>/usage-ledger.jsonl`, an owner-only
//! append-only JSONL file written at the end of every completed model turn.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::AddAssign;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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

/// One rolling quota window reported by a subscription or rate-limited provider
/// (for example a 5-hour or 7-day window).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub label: String,
    pub used_pct: f64,
    /// Unix epoch seconds when this window resets, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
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
        windows: Vec<QuotaWindow>,
    },
    Prepaid {
        #[serde(default)]
        balances: Vec<PrepaidBalance>,
    },
    Metered,
    Acp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<String>,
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
    fn provider_usage_snapshot_round_trips_all_billing_variants() {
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
                    windows: vec![
                        QuotaWindow {
                            label: "5h".into(),
                            used_pct: 42.5,
                            resets_at: Some(1_800_010_000),
                        },
                        QuotaWindow {
                            label: "weekly".into(),
                            used_pct: 18.0,
                            resets_at: None,
                        },
                    ],
                },
                weekly: totals,
                monthly: totals,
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
                fetched_at: Some(1_800_000_000),
                error: None,
            },
            ProviderUsageSnapshot {
                provider: "openai".into(),
                auth_kind: ProviderAuthKind::ApiKey,
                billing: ProviderBilling::Metered,
                weekly: totals,
                monthly: totals,
                fetched_at: None,
                error: Some("temporary network error".into()),
            },
            ProviderUsageSnapshot {
                provider: "agy".into(),
                auth_kind: ProviderAuthKind::Acp,
                billing: ProviderBilling::Acp {
                    tier: Some("Ultra".into()),
                },
                weekly: PeriodTotals::default(),
                monthly: PeriodTotals::default(),
                fetched_at: Some(1_800_000_100),
                error: None,
            },
            ProviderUsageSnapshot {
                provider: "ollama".into(),
                auth_kind: ProviderAuthKind::Local,
                billing: ProviderBilling::Metered,
                weekly: PeriodTotals::default(),
                monthly: PeriodTotals::default(),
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
}
