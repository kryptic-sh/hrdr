//! The status-line payload: one flat JSON document describing the session,
//! written to a custom `statusline_command`'s stdin (and fed to hudr's native
//! renderer in-process). Additive changes only, keyed implicitly by `product`.
//! The flat keys are the canonical document. hudr 0.4.0's ingester reads
//! `cost.total_usd`, `vim.mode`, `subagents` and `quota` instead, so the payload
//! also carries those compatibility shapes — emitted only when the figure is
//! known, so a missing one stays "unknown" rather than reading as zero or free.
//! The sub-agent list is the exception: its counts are always known, so it is
//! always emitted, empty at zero. See plan 05 and the backlog.

use std::collections::BTreeMap;

use hrdr_agent::{
    QuotaPool,
    QuotaPoolState,
    RateLimitBucket,
    RateLimits,
};
use serde::{
    Serialize,
    Serializer,
};

use crate::StatusInputs;

/// Everything a status-line renderer shows that [`StatusInputs`] does not carry:
/// usage cost, cache accounting, sub-agent/task counts, the provider's own
/// quota report, and the chrome state the bar itself derives elsewhere.
#[derive(Debug, Clone, Default)]
pub struct UsageExtras {
    /// The session's working directory as an **absolute** path — not the
    /// `~`-collapsed display form the bar shows. A renderer resolves the Git
    /// branch and repository from it, which a collapsed path cannot answer.
    pub cwd: String,
    /// Session name (the file stem), when the session has one.
    pub session: Option<String>,
    /// Session cost estimate in USD — a floor when `cost_partial`.
    pub cost_usd: f64,
    /// Whether unpriced calls were left out of `cost_usd`.
    pub cost_partial: bool,
    pub cache_read_tokens: usize,
    pub cache_write_tokens: usize,
    pub subagents_running: usize,
    pub subagents_total: usize,
    pub task_count: usize,
    /// Input pane mode (`normal` / `insert` / `select` / `s-line` / `s-block`),
    /// when the input pane has vim modes at all.
    pub vim_mode: Option<String>,
    /// What the agent is doing (`working` / `idle` / …), when known.
    pub agent_state: Option<String>,
    /// Terminal width in cells, when the frontend knows it.
    pub terminal_width: Option<u16>,
    /// The provider's own quota report, as hudr's `quota` map — `None` when no
    /// provider reported one. Build it with [`quota_from_rate_limits`] or
    /// [`quota_from_pools`].
    pub quota: Option<BTreeMap<String, QuotaBucket>>,
}

/// The shape hudr 0.4.0's ingester reads for cost. Emitted only when the session
/// has priced at least one call: a zero is "nothing known yet", not "free".
#[derive(Debug, Clone, Serialize)]
pub struct CostShape {
    pub total_usd: f64,
}

/// The shape hudr 0.4.0's ingester reads for the input pane's mode.
#[derive(Debug, Clone, Serialize)]
pub struct VimShape {
    pub mode: String,
}

/// One entry of the shape hudr 0.4.0's ingester reads for sub-agents. It matches
/// `status` against `"running"` case-insensitively; the counts are all this
/// document knows, so the shim exists to make hudr's totals match.
#[derive(Debug, Clone, Serialize)]
pub struct SubagentShape {
    pub status: &'static str,
}

/// One quota bucket in the shape hudr 0.4.0's ingester reads (`quota` in its
/// payload).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct QuotaBucket {
    /// What is left of the window, `0.0..=1.0` — `remaining / limit`, clamped.
    pub remaining_fraction: f64,
    /// Seconds until the window resets, when the provider sent a usable reset.
    pub reset_in_seconds: Option<u64>,
    /// Whether hudr should ignore the bucket: `true` only for a meter of a quota
    /// pool its source reported as unavailable (or in a state hrdr does not
    /// know). Live rate-limit buckets are never disabled, since nothing in them
    /// says a reported window is inactive.
    pub disabled: bool,
}

impl QuotaBucket {
    /// `bucket` as hudr's shape, or `None` for a bucket with no fraction to
    /// report — a limit of zero has no window to be a fraction of, and "0%
    /// remaining" would claim an exhaustion the provider never reported.
    fn from_bucket(bucket: &RateLimitBucket) -> Option<Self> {
        (bucket.limit > 0).then(|| Self {
            remaining_fraction: (bucket.remaining as f64 / bucket.limit as f64).clamp(0.0, 1.0),
            reset_in_seconds: bucket.reset_in_seconds,
            disabled: false,
        })
    }
}

/// The provider's reported buckets as hudr's `quota` map, keyed by the window
/// (`requests`, `tokens`, `input-tokens`, `output-tokens` — hudr renders an
/// unknown key with the key itself as its label).
///
/// `None` when the provider reported no bucket, so the payload omits `quota`
/// rather than rendering an empty set as an exhausted one.
pub fn quota_from_rate_limits(limits: &RateLimits) -> Option<BTreeMap<String, QuotaBucket>> {
    let buckets = [
        ("requests", limits.requests),
        ("tokens", limits.tokens),
        ("input-tokens", limits.input_tokens),
        ("output-tokens", limits.output_tokens),
    ];
    let quota = buckets
        .into_iter()
        .filter_map(|(name, bucket)| {
            let bucket = QuotaBucket::from_bucket(&bucket?)?;
            Some((name.to_string(), bucket))
        })
        .collect::<BTreeMap<_, _>>();
    (!quota.is_empty()).then_some(quota)
}

/// A quota report's pools as hudr's `quota` map, at Unix time `now`: one bucket
/// per meter with a share used, its reset counted from `now`, and a meter of an
/// unavailable pool marked `disabled`.
///
/// Each meter is keyed by its meter id (`five_hour`, `primary`) unless an
/// earlier meter already took that id, and then by `pool/meter`
/// (`codex_other/primary`). hudr labels an unknown bucket with its key, so a
/// report whose meter ids are distinct — the usual single-pool one among them
/// — reads as bare windows, while a later pool reusing the same meter ids — a
/// ChatGPT account's `codex_other` limit, `claude-agent-acp`'s per-model
/// weekly pools — gets buckets of its own instead of losing them to the first.
/// Should even the `pool/meter` key be taken, the first meter to claim it
/// keeps it.
///
/// A lapsed pool (exhausted, and every window reset by `now`:
/// [`QuotaPool::lapsed`]) is left out: its reading no longer says anything.
///
/// `None` when no meter reports a share, so the payload omits `quota`.
pub fn quota_from_pools(pools: &[QuotaPool], now: u64) -> Option<BTreeMap<String, QuotaBucket>> {
    let mut quota = BTreeMap::new();
    for pool in pools.iter().filter(|p| !p.lapsed(now)) {
        let disabled = pool.state == Some(QuotaPoolState::Unavailable);
        for meter in &pool.meters {
            let Some(pct) = meter.percent_used() else {
                continue;
            };
            let key = if quota.contains_key(&meter.id) {
                format!("{}/{}", pool.id, meter.id)
            } else {
                meter.id.clone()
            };
            quota.entry(key).or_insert(QuotaBucket {
                remaining_fraction: (1.0 - pct / 100.0).clamp(0.0, 1.0),
                reset_in_seconds: meter.resets_at.map(|r| r.saturating_sub(now)),
                disabled,
            });
        }
    }
    (!quota.is_empty()).then_some(quota)
}

/// The JSON document a status-line renderer consumes. Flat on purpose: hudr's
/// adapter reads one level, and an unset field is `null` rather than absent —
/// except the compatibility shapes below, which are omitted when unknown; the
/// sub-agent list, whose counts are always known, is always present.
#[derive(Debug, Clone, Serialize)]
pub struct StatusLinePayload<'a> {
    pub product: &'static str,
    pub dir: &'a str,
    pub branch: Option<&'a str>,
    pub session: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub sandbox: Option<&'a str>,
    pub vim_mode: Option<&'a str>,
    pub tokens_in: usize,
    pub tokens_out: usize,
    pub ctx_used: usize,
    pub context_window: Option<u32>,
    pub auto_compact_enabled: bool,
    pub compaction_reserved: u32,
    pub auto_compact_at: Option<u32>,
    #[serde(serialize_with = "finite_f64")]
    pub cost_usd: f64,
    pub cost_partial: bool,
    pub cache_read_tokens: usize,
    pub cache_write_tokens: usize,
    pub subagents_running: usize,
    /// Detached background commands still running — the native bar's `bg N`
    /// count, so a custom renderer can reproduce it.
    pub background_running: usize,
    pub subagents_total: usize,
    pub task_count: usize,
    #[serde(serialize_with = "finite_opt_f64")]
    pub ttft: Option<f64>,
    pub terminal_width: Option<u16>,
    pub agent_state: Option<&'a str>,
    /// hudr-compatibility shape: `{"total_usd": cost_usd}`, omitted when no call
    /// has been priced. The flat `cost_usd` stays canonical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostShape>,
    /// hudr-compatibility shape: `{"mode": vim_mode}`, omitted when the input
    /// pane has no vim modes. The flat `vim_mode` stays canonical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vim: Option<VimShape>,
    /// hudr-compatibility shape: one `{"status": "running" | "idle"}` per
    /// sub-agent. The counts are always known, so the list is always present —
    /// empty at zero, where hudr still draws the segment. The flat
    /// `subagents_*` counts stay canonical.
    pub subagents: Vec<SubagentShape>,
    /// The provider's own quota report as hudr reads it: one entry per window
    /// (`requests`, `tokens`, `input-tokens`, `output-tokens` from rate-limit
    /// headers, or a quota pool's meters keyed as [`quota_from_pools`] says),
    /// each with its `remaining_fraction`. Omitted when no provider reported
    /// one — an empty map would read as "every window spent".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<BTreeMap<String, QuotaBucket>>,
}

/// Build the payload from the bar's inputs plus the figures the bar does not
/// show.
///
/// `dir` and `session` come from `extras`, never from `i`: [`StatusInputs`]
/// carries the bar's *display* forms (`dir` is `~`-collapsed), and a renderer
/// resolves Git from the payload's `dir`, so it needs the absolute path.
pub fn payload<'a>(i: &'a StatusInputs<'_>, extras: &'a UsageExtras) -> StatusLinePayload<'a> {
    StatusLinePayload {
        product: "hrdr",
        dir: &extras.cwd,
        branch: i.branch,
        session: extras.session.as_deref(),
        provider: i.provider,
        model: i.model,
        effort: i.effort,
        sandbox: i.sandbox,
        vim_mode: extras.vim_mode.as_deref(),
        tokens_in: i.tokens_in,
        tokens_out: i.tokens_out,
        ctx_used: i.ctx_used,
        context_window: i.context_window,
        auto_compact_enabled: i.auto_compact_enabled,
        compaction_reserved: i.compaction_reserved,
        auto_compact_at: i.auto_compact_at,
        cost_usd: extras.cost_usd,
        cost_partial: extras.cost_partial,
        cache_read_tokens: extras.cache_read_tokens,
        cache_write_tokens: extras.cache_write_tokens,
        subagents_running: extras.subagents_running,
        background_running: i.background_running,
        subagents_total: extras.subagents_total,
        task_count: extras.task_count,
        ttft: i.ttft,
        terminal_width: extras.terminal_width,
        agent_state: extras.agent_state.as_deref(),
        cost: cost_shape(extras),
        vim: extras
            .vim_mode
            .as_ref()
            .map(|mode| VimShape { mode: mode.clone() }),
        subagents: subagent_shapes(extras),
        quota: extras.quota.clone(),
    }
}

/// The hudr-compatibility cost object, when the session has priced a call.
/// `cost_usd` is a floor once `cost_partial` is set, so a zero says "nothing
/// priced yet" rather than "free" and is left out. A non-finite figure is left
/// out too: serde_json refuses one, and it would take the whole document down.
fn cost_shape(extras: &UsageExtras) -> Option<CostShape> {
    (extras.cost_usd.is_finite() && extras.cost_usd > 0.0).then_some(CostShape {
        total_usd: extras.cost_usd,
    })
}

/// The hudr-compatibility sub-agent list: the running ones first, the rest
/// idle. A plain list, never an option: these counts are numbers, so an empty
/// list is a reported zero rather than an unknown, and hudr draws its segment
/// either way.
fn subagent_shapes(extras: &UsageExtras) -> Vec<SubagentShape> {
    let idle = extras
        .subagents_total
        .saturating_sub(extras.subagents_running);
    let running = (0..extras.subagents_running).map(|_| SubagentShape { status: "running" });
    let idle = (0..idle).map(|_| SubagentShape { status: "idle" });
    running.chain(idle).collect()
}

/// Serialise `p` as one line of JSON, with no trailing newline.
pub fn to_json(p: &StatusLinePayload) -> String {
    // Nothing here can fail: every field is a scalar, and the floats pass through
    // the `finite_*` adapters that keep serde_json from refusing them.
    serde_json::to_string(p).expect("a flat scalar payload always serialises")
}

/// Write a non-finite float as `null`. `serde_json` refuses NaN/∞, and one such
/// figure would otherwise take the whole document down with it.
fn finite_f64<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.is_finite() {
        serializer.serialize_f64(*value)
    } else {
        serializer.serialize_none()
    }
}

/// [`finite_f64`] for an optional figure: unset and non-finite both write `null`.
fn finite_opt_f64<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value.filter(|v| v.is_finite()) {
        Some(v) => serializer.serialize_f64(v),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs<'a>() -> StatusInputs<'a> {
        StatusInputs {
            dir: "/home/me/proj",
            branch: Some("main"),
            tokens_in: 1200,
            tokens_out: 90,
            ctx_used: 900,
            context_window: Some(200_000),
            auto_compact_enabled: true,
            compaction_reserved: 33_000,
            auto_compact_at: Some(167_000),
            provider: Some("anthropic"),
            model: "claude-sonnet-4-6",
            session: Some("hrdr"),
            sandbox: Some("Write"),
            background_running: 0,
            effort: Some("high"),
            ttft: Some(1.5),
            nerd_icons: false,
        }
    }

    fn extras() -> UsageExtras {
        UsageExtras {
            cwd: "/home/me/proj".to_string(),
            session: Some("hrdr".to_string()),
            cost_usd: 0.42,
            cost_partial: false,
            cache_read_tokens: 800,
            cache_write_tokens: 120,
            subagents_running: 1,
            subagents_total: 2,
            task_count: 3,
            vim_mode: Some("normal".to_string()),
            agent_state: Some("working".to_string()),
            terminal_width: Some(120),
            quota: quota_from_rate_limits(&RateLimits {
                requests: Some(RateLimitBucket {
                    limit: 50,
                    remaining: 41,
                    reset_in_seconds: Some(340),
                }),
                tokens: Some(RateLimitBucket {
                    limit: 30_000,
                    remaining: 21_000,
                    reset_in_seconds: None,
                }),
                ..Default::default()
            }),
        }
    }

    fn json(i: &StatusInputs, extras: &UsageExtras) -> serde_json::Value {
        serde_json::from_str(&to_json(&payload(i, extras))).expect("valid JSON")
    }

    /// Every field of the document, with the value it was built from.
    #[test]
    fn the_payload_carries_every_key_with_its_value() {
        let v = json(&inputs(), &extras());

        assert_eq!(v["product"], "hrdr");
        assert_eq!(v["dir"], "/home/me/proj");
        assert_eq!(v["branch"], "main");
        assert_eq!(v["session"], "hrdr");
        assert_eq!(v["provider"], "anthropic");
        assert_eq!(v["model"], "claude-sonnet-4-6");
        assert_eq!(v["effort"], "high");
        assert_eq!(v["sandbox"], "Write");
        assert_eq!(v["vim_mode"], "normal");
        assert_eq!(v["tokens_in"], 1200);
        assert_eq!(v["tokens_out"], 90);
        assert_eq!(v["ctx_used"], 900);
        assert_eq!(v["context_window"], 200_000);
        assert_eq!(v["auto_compact_enabled"], true);
        assert_eq!(v["compaction_reserved"], 33_000);
        assert_eq!(v["auto_compact_at"], 167_000);
        assert_eq!(v["cost_usd"], 0.42);
        assert_eq!(v["cost_partial"], false);
        assert_eq!(v["cache_read_tokens"], 800);
        assert_eq!(v["cache_write_tokens"], 120);
        assert_eq!(v["subagents_running"], 1);
        assert_eq!(v["background_running"], 0);
        assert_eq!(v["subagents_total"], 2);
        assert_eq!(v["task_count"], 3);
        assert_eq!(v["ttft"], 1.5);
        assert_eq!(v["terminal_width"], 120);
        assert_eq!(v["agent_state"], "working");

        // The key set, spelled out: a field dropped from the struct fails here
        // even though every remaining assertion still passes.
        let keys: std::collections::BTreeSet<&str> = v
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected: std::collections::BTreeSet<&str> = [
            "product",
            "dir",
            "branch",
            "session",
            "provider",
            "model",
            "effort",
            "sandbox",
            "vim_mode",
            "tokens_in",
            "tokens_out",
            "ctx_used",
            "context_window",
            "auto_compact_enabled",
            "compaction_reserved",
            "auto_compact_at",
            "cost_usd",
            "cost_partial",
            "cache_read_tokens",
            "cache_write_tokens",
            "subagents_running",
            "background_running",
            "subagents_total",
            "task_count",
            "ttft",
            "terminal_width",
            "agent_state",
            "cost",
            "vim",
            "subagents",
            "quota",
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, expected);
    }

    /// hudr 0.4.0's ingester reads `cost.total_usd`, `vim.mode`,
    /// `subagents[*].status` and `quota[*].remaining_fraction` rather than the
    /// flat keys, so the payload carries both and they agree.
    #[test]
    fn hudr_compatibility_shapes_carry_the_known_figures() {
        let v = json(&inputs(), &extras());

        assert_eq!(v["cost"]["total_usd"].as_f64(), Some(0.42));
        assert_eq!(v["vim"]["mode"], "normal");
        let subagents = v["subagents"].as_array().expect("a subagent list");
        assert_eq!(subagents.len(), 2);
        assert_eq!(subagents[0]["status"], "running");
        assert_eq!(subagents[1]["status"], "idle");

        // The provider's own report, in the shape hudr reads: one entry per
        // window, each with the fraction still available.
        let quota = v["quota"].as_object().expect("a quota map");
        assert_eq!(quota.len(), 2, "two buckets were reported: {quota:?}");
        assert_eq!(quota["requests"]["remaining_fraction"].as_f64(), Some(0.82));
        assert_eq!(quota["requests"]["reset_in_seconds"], 340);
        assert_eq!(quota["requests"]["disabled"], false);
        assert_eq!(quota["tokens"]["remaining_fraction"].as_f64(), Some(0.7));
        assert_eq!(
            quota["tokens"]["reset_in_seconds"],
            serde_json::Value::Null,
            "an unknown reset is null, not zero"
        );

        // The flat keys stay the canonical document.
        assert_eq!(v["cost_usd"], 0.42);
        assert_eq!(v["vim_mode"], "normal");
        assert_eq!(v["subagents_running"], 1);
        assert_eq!(v["subagents_total"], 2);
    }

    /// Nothing known means nothing emitted: a missing key reads as unknown,
    /// while a zero cost would read as free. The sub-agent list is the one
    /// figure the payload always knows — its counts are plain numbers, so an
    /// empty list is a reported zero, not an unknown.
    #[test]
    fn hudr_compatibility_shapes_are_absent_when_unknown_except_subagents() {
        let v = json(&inputs(), &UsageExtras::default());

        for key in ["cost", "vim", "quota"] {
            assert!(v.get(key).is_none(), "{key} is absent");
        }
        let subagents = v["subagents"]
            .as_array()
            .expect("the sub-agent list is always carried");
        assert!(
            subagents.is_empty(),
            "a known zero is an empty list: {subagents:?}"
        );
        // The flat keys remain, with their own unknown values.
        assert_eq!(v["cost_usd"], 0.0);
        assert_eq!(v["vim_mode"], serde_json::Value::Null);
        assert_eq!(v["subagents_total"], 0);
        assert_eq!(v["subagents_running"], 0);
    }

    /// A provider that reports no quota leaves the key out entirely: hudr shows
    /// no quota segment, which is right — an entry saying "0% remaining" would
    /// claim an exhaustion nobody reported.
    #[test]
    fn a_response_without_rate_limit_headers_emits_no_quota() {
        let e = UsageExtras {
            quota: quota_from_rate_limits(&RateLimits::default()),
            ..extras()
        };
        assert_eq!(e.quota, None);
        let v = json(&inputs(), &e);
        assert!(v.get("quota").is_none(), "quota is absent");

        // …and the same for an extras value a frontend left unset.
        let v = json(
            &inputs(),
            &UsageExtras {
                quota: None,
                ..extras()
            },
        );
        assert!(v.get("quota").is_none());
    }

    /// `remaining_fraction` is `remaining / limit`, clamped: a provider that
    /// reports more left than the window allows, or a spend-all bucket, stays
    /// inside `0.0..=1.0` instead of drawing a gauge past its ends.
    #[test]
    fn the_quota_fraction_is_clamped_and_every_bucket_is_named() {
        let limits = RateLimits {
            requests: Some(RateLimitBucket {
                limit: 50,
                remaining: 41,
                reset_in_seconds: Some(300),
            }),
            tokens: Some(RateLimitBucket {
                limit: 1_000,
                remaining: 0,
                reset_in_seconds: None,
            }),
            input_tokens: Some(RateLimitBucket {
                limit: 1_000,
                remaining: 1_000,
                reset_in_seconds: Some(1),
            }),
            output_tokens: Some(RateLimitBucket {
                limit: 1_000,
                remaining: 1_500,
                reset_in_seconds: None,
            }),
        };
        let quota = quota_from_rate_limits(&limits).expect("four buckets were reported");

        let names: Vec<&str> = quota.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["input-tokens", "output-tokens", "requests", "tokens"],
            "hudr renders an unknown key as its label, so the names are the windows"
        );
        assert_eq!(quota["requests"].remaining_fraction, 0.82);
        assert_eq!(quota["requests"].reset_in_seconds, Some(300));
        assert_eq!(quota["tokens"].remaining_fraction, 0.0, "spent");
        assert_eq!(quota["input-tokens"].remaining_fraction, 1.0, "full");
        assert_eq!(
            quota["output-tokens"].remaining_fraction, 1.0,
            "clamped, not 1.5"
        );
        assert!(quota.values().all(|bucket| !bucket.disabled));
    }

    /// A bucket with no allowance has no fraction to show, so it is left out
    /// rather than reported as 0% — hudr would draw an exhaustion that the
    /// provider never claimed.
    #[test]
    fn a_zero_limit_bucket_is_left_out() {
        let quota = quota_from_rate_limits(&RateLimits {
            requests: Some(RateLimitBucket {
                limit: 0,
                remaining: 0,
                reset_in_seconds: None,
            }),
            tokens: Some(RateLimitBucket {
                limit: 30_000,
                remaining: 30_000,
                reset_in_seconds: None,
            }),
            ..Default::default()
        })
        .expect("one usable bucket");

        assert_eq!(
            quota.keys().map(String::as_str).collect::<Vec<_>>(),
            ["tokens"]
        );
        // Only zero-limit buckets means nothing to report at all.
        assert_eq!(
            quota_from_rate_limits(&RateLimits {
                requests: Some(RateLimitBucket {
                    limit: 0,
                    remaining: 0,
                    reset_in_seconds: None,
                }),
                ..Default::default()
            }),
            None
        );
    }

    fn meter(id: &str, used_pct: f64, resets_at: Option<u64>) -> crate::QuotaMeter {
        crate::QuotaMeter {
            id: id.to_string(),
            used_pct: Some(used_pct),
            resets_at,
            ..Default::default()
        }
    }

    fn pool(id: &str, state: QuotaPoolState, meters: Vec<crate::QuotaMeter>) -> QuotaPool {
        QuotaPool {
            id: id.to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(state),
            meters,
        }
    }

    /// Several pools sharing meter ids, as `claude-agent-acp` reports a plan
    /// pool and per-model weekly pools: a meter id is bare the first time and
    /// `pool/meter` after, so none is lost to another, a later pool with an id
    /// of its own keeps it bare, and the keys reach the payload's `quota` map as
    /// they are.
    #[test]
    fn a_meter_id_already_taken_is_keyed_by_pool_so_shared_ids_do_not_collide() {
        const NOW: u64 = 1_000;
        let pools = [
            pool(
                "plan",
                QuotaPoolState::Available,
                vec![
                    meter("five_hour", 30.0, Some(NOW + 120)),
                    meter("seven_day", 60.0, None),
                ],
            ),
            pool(
                "opus",
                QuotaPoolState::Exhausted,
                vec![
                    meter("seven_day", 100.0, Some(NOW - 1)),
                    // Even `opus/seven_day` is taken now: the first keeps it.
                    meter("seven_day", 5.0, None),
                ],
            ),
            pool(
                "extra_usage",
                QuotaPoolState::Unavailable,
                vec![meter("monthly", 50.0, None)],
            ),
            pool(
                "credits",
                QuotaPoolState::Available,
                // No share used to report: left out.
                vec![crate::QuotaMeter {
                    id: "balance".to_string(),
                    remaining: Some(5.0),
                    ..Default::default()
                }],
            ),
        ];
        let quota = quota_from_pools(&pools, NOW).expect("meters with a share were reported");

        assert_eq!(
            quota.keys().map(String::as_str).collect::<Vec<_>>(),
            ["five_hour", "monthly", "opus/seven_day", "seven_day"]
        );
        assert_eq!(quota["five_hour"].remaining_fraction, 0.7);
        assert_eq!(quota["five_hour"].reset_in_seconds, Some(120));
        assert_eq!(
            quota["seven_day"].remaining_fraction, 0.4,
            "the first pool to use an id keeps it bare"
        );
        assert_eq!(
            quota["opus/seven_day"].remaining_fraction, 0.0,
            "the first meter to claim a key keeps it"
        );
        assert_eq!(
            quota["opus/seven_day"].reset_in_seconds,
            Some(0),
            "a reset already past counts as now"
        );
        assert!(quota["monthly"].disabled, "unavailable pool");
        assert!(
            !quota["opus/seven_day"].disabled,
            "exhausted is not disabled"
        );

        let e = UsageExtras {
            quota: Some(quota),
            ..extras()
        };
        let v = json(&inputs(), &e);
        assert_eq!(v["quota"]["opus/seven_day"]["remaining_fraction"], 0.0);
        assert_eq!(v["quota"]["seven_day"]["remaining_fraction"], 0.4);
    }

    /// Pools whose meters report no share have nothing for hudr to draw, so
    /// the map is `None` and the payload omits `quota`.
    #[test]
    fn pools_without_a_share_used_emit_no_quota() {
        assert_eq!(quota_from_pools(&[], 0), None);
        let empty = pool("plan", QuotaPoolState::Available, Vec::new());
        assert_eq!(quota_from_pools(&[empty], 0), None);
    }

    /// A zero cost is not "free": unpriced calls leave it at zero with
    /// `cost_partial` set, so there is no figure for hudr to show.
    #[test]
    fn zero_cost_does_not_emit_the_compatibility_shape() {
        let e = UsageExtras {
            cost_usd: 0.0,
            cost_partial: true,
            ..extras()
        };
        let v = json(&inputs(), &e);

        assert!(v.get("cost").is_none(), "cost is absent");
        assert_eq!(v["cost_usd"], 0.0);
        assert_eq!(v["cost_partial"], true);
    }

    /// `dir` and `session` come from the extras, not from the bar's inputs: the
    /// bar's `dir` is `~`-collapsed for display, and hudr resolves Git from the
    /// payload's `dir`, which a collapsed path cannot answer.
    #[test]
    fn the_payload_dir_and_session_come_from_the_extras() {
        let i = StatusInputs {
            dir: "~/Projects/x",
            session: Some("display-name"),
            ..inputs()
        };
        let e = UsageExtras {
            cwd: "/home/me/Projects/x".to_string(),
            session: Some("real-session".to_string()),
            ..extras()
        };
        let v = json(&i, &e);
        assert_eq!(v["dir"], "/home/me/Projects/x");
        assert_eq!(v["session"], "real-session");
        assert_ne!(v["dir"], i.dir);
        assert_ne!(v["session"], "display-name");
    }

    /// An unset field is `null`, not omitted — the adapter reads a key that is
    /// always there and treats its null as unknown.
    #[test]
    fn unset_fields_serialise_as_null() {
        let i = StatusInputs {
            branch: None,
            session: None,
            provider: None,
            effort: None,
            sandbox: None,
            context_window: None,
            auto_compact_at: None,
            ttft: None,
            ..inputs()
        };
        let v = json(&i, &UsageExtras::default());
        for key in [
            "branch",
            "session",
            "provider",
            "effort",
            "sandbox",
            "vim_mode",
            "context_window",
            "auto_compact_at",
            "ttft",
            "terminal_width",
            "agent_state",
        ] {
            assert!(v.get(key).is_some(), "{key} is present");
            assert!(v[key].is_null(), "{key} is null");
        }
        // Defaults are still real values, not unknown ones.
        assert_eq!(v["cost_usd"], 0.0);
        assert_eq!(v["tokens_in"], 1200);
    }

    /// Counts and figures stay JSON numbers — a renderer reads them, so a
    /// stringified count would be a silent break.
    #[test]
    fn numbers_stay_numbers_and_the_document_is_one_line() {
        let v = json(&inputs(), &extras());
        for key in [
            "tokens_in",
            "tokens_out",
            "ctx_used",
            "context_window",
            "compaction_reserved",
            "auto_compact_at",
            "cache_read_tokens",
            "cache_write_tokens",
            "subagents_running",
            "background_running",
            "subagents_total",
            "task_count",
            "terminal_width",
        ] {
            assert!(v[key].is_number(), "{key} is a number");
        }
        assert_eq!(v["tokens_in"].as_u64(), Some(1200));
        assert_eq!(v["cost_usd"].as_f64(), Some(0.42));
        assert_eq!(v["ttft"].as_f64(), Some(1.5));

        let line = to_json(&payload(&inputs(), &extras()));
        assert!(!line.contains('\n'), "one line: {line}");
        assert!(!line.ends_with('\n'), "no trailing newline: {line}");
    }

    /// A NaN/infinite figure must not take the document with it: serde_json
    /// refuses those, so they go out as `null` and everything else survives.
    #[test]
    fn non_finite_floats_serialise_as_null() {
        let e = UsageExtras {
            cost_usd: f64::NAN,
            ..extras()
        };
        let i = StatusInputs {
            ttft: Some(f64::INFINITY),
            ..inputs()
        };
        let v = json(&i, &e);
        assert!(v["cost_usd"].is_null());
        assert!(v["ttft"].is_null());
        assert_eq!(v["tokens_in"], 1200);

        // An infinite cost has no figure to show, so the compatibility object
        // is left out rather than serialising a number serde_json would refuse.
        let e = UsageExtras {
            cost_usd: f64::INFINITY,
            ..extras()
        };
        let v = json(&inputs(), &e);
        assert!(v["cost_usd"].is_null());
        assert!(v.get("cost").is_none(), "cost is absent");
    }
}
