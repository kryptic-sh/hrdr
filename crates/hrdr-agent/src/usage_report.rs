//! The `/usage` report: the session's own figures and one card per connected
//! provider, as text. The TUI's `/usage` page and the `agent_usage` tool render
//! the provider cards with one builder ([`render_provider_cards`]), so what the
//! agent reads cannot drift from what the page shows.

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    SystemTime,
    UNIX_EPOCH,
};

use crate::acp::{
    AcpBilling,
    AcpBillingSource,
};
use crate::{
    PaneSet,
    PeriodTotals,
    PrepaidBalance,
    ProviderAuthKind,
    ProviderBilling,
    ProviderUsageSnapshot,
    QuotaMeter,
    QuotaMeterStatus,
    QuotaPool,
    QuotaPoolState,
    SessionUsage,
    UsageRoute,
    UsageSource,
};

/// Compact token count: `840`, `12.4k`, `1.8M`.
pub fn fmt_count(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Estimated-cost display: sub-cent totals keep four decimals so they don't
/// round to a lying "$0.00"; everything else shows cents ("$0.0042", "$1.24").
pub fn fmt_cost(usd: f64) -> String {
    if usd > 0.0 && usd < 0.01 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

/// [`fmt_cost`], flagged when the figure is only a floor because unpriced
/// (local/uncatalogued) usage was left out of it. A truthful total never
/// silently omits calls: `$1.24` when complete, `≥ $1.24 (excludes unpriced
/// usage)` when some calls this session couldn't be priced (only possible under
/// `allow_unpriced`).
pub fn fmt_cost_maybe_partial(usd: f64, partial: bool) -> String {
    if partial {
        format!("≥ {} (excludes unpriced usage)", fmt_cost(usd))
    } else {
        fmt_cost(usd)
    }
}

/// The provider cards a frontend last collected for `/usage`, shared with
/// every agent's `agent_usage` tool so the agent reads the figures the page
/// shows without a network call of its own. Cloning shares the cache: the
/// frontend keeps one handle, and [`crate::AgentConfig`] carries another into
/// the main agent and every sub-agent built from its config.
#[derive(Debug, Clone, Default)]
pub struct ProviderUsageCache(Arc<Mutex<Option<CachedProviderUsage>>>);

/// What [`ProviderUsageCache`] holds once a refresh has landed.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedProviderUsage {
    pub cards: Vec<ProviderUsageSnapshot>,
    /// Unix seconds when the cards were collected: the last `/usage` refresh.
    pub collected_at: u64,
}

impl ProviderUsageCache {
    /// A refresh landed: `cards` were collected at `collected_at`.
    pub fn store(&self, cards: Vec<ProviderUsageSnapshot>, collected_at: u64) {
        *self.lock() = Some(CachedProviderUsage {
            cards,
            collected_at,
        });
    }

    /// The cards changed between refreshes (a refused call put its limit on
    /// one): replace them and keep when they were collected. Before the first
    /// refresh there is nothing to update, and nothing is stored.
    pub fn update_cards(&self, cards: Vec<ProviderUsageSnapshot>) {
        if let Some(cached) = self.lock().as_mut() {
            cached.cards = cards;
        }
    }

    /// The cached cards, or `None` before the first refresh.
    pub fn load(&self) -> Option<CachedProviderUsage> {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<CachedProviderUsage>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Render the unified `/usage` page text (first line `"Usage"` is the page
/// heading read by `popup_title_and_body`): the session summary from `panes`,
/// then [`render_provider_cards`]. `refreshing` says a refresh is in flight;
/// `ascii` draws the bars in ASCII; `now` (Unix seconds) decides which pools
/// have lapsed, how far off a reset is and how old a card's figures are.
pub fn render_usage_page(
    panes: &PaneSet,
    cards: &[ProviderUsageSnapshot],
    refreshing: bool,
    ascii: bool,
    now: u64,
) -> String {
    let mut lines = vec!["Usage".to_string()];
    push_session_summary(&mut lines, panes);
    lines.push(String::new());
    push_provider_cards(&mut lines, cards, refreshing, ascii, now);
    lines.join("\n")
}

/// The `/usage` page's "Connected providers" section: one card per provider,
/// each saying where its remote figures come from, how old they are (`as
/// of`), what it reports and the error its last read met. The page and the
/// `agent_usage` tool both render it.
pub fn render_provider_cards(
    cards: &[ProviderUsageSnapshot],
    refreshing: bool,
    ascii: bool,
    now: u64,
) -> String {
    let mut lines = Vec::new();
    push_provider_cards(&mut lines, cards, refreshing, ascii, now);
    lines.join("\n")
}

fn push_session_summary(lines: &mut Vec<String>, panes: &PaneSet) {
    // ── Current session summary ──────────────────────────────────────────
    lines.push("Session".to_string());
    // The session's spend is every agent's, whichever pane is focused: the
    // main entry carries the live total (`AgentRegistry::record`). The rows
    // below each show one agent's own.
    let session_usage = &panes.main().state().usage;
    if session_usage.cost_usd > 0.0 {
        lines.push(format!(
            "  cost (every agent): est. {}",
            fmt_cost_maybe_partial(session_usage.cost_usd, session_usage.cost_partial)
        ));
    }
    // The main agent's own figures head the page whichever pane is focused,
    // and every sub-agent has a row below: each agent appears exactly once.
    let main = panes.main();
    lines.push(format!("  main: {}://{}", main.provider(), main.model()));
    lines.push(format!("  {}", format_tokens_line(session_usage)));
    lines.push(format!("  {}", format_context_line(session_usage)));

    let subs = panes.subs();
    if !subs.is_empty() {
        lines.push(format!("  sub-agents ({}):", subs.len()));
        for sub in subs {
            let u = &sub.state().usage;
            let mut row = format!(
                "    {} ({}://{}) · ↑{} ↓{}",
                sub.title(),
                sub.provider(),
                sub.model(),
                fmt_count(u.tokens_in),
                fmt_count(u.tokens_out),
            );
            if let Some(w) = u.context_window.filter(|&w| w > 0) {
                let pct = ((u.ctx_used() as f64 / w as f64) * 100.0).clamp(0.0, 100.0);
                row.push_str(&format!(
                    " · ctx {}/{} ({:.0}%)",
                    fmt_count(u.ctx_used()),
                    fmt_count(w as usize),
                    pct
                ));
            }
            if let Some(cost) = fmt_own_cost(u) {
                row.push_str(&format!(" · {cost}"));
            }
            lines.push(row);
        }
    }
}

fn push_provider_cards(
    lines: &mut Vec<String>,
    cards: &[ProviderUsageSnapshot],
    refreshing: bool,
    ascii: bool,
    now: u64,
) {
    // ── Connected providers ──────────────────────────────────────────────
    if refreshing {
        lines.push("Connected providers  (refreshing provider usage…)".to_string());
    } else {
        lines.push("Connected providers".to_string());
    }

    if cards.is_empty() {
        if !refreshing {
            lines.push("  (no connected providers reported)".to_string());
        }
    } else {
        for snap in cards {
            let auth_label = match snap.auth_kind {
                ProviderAuthKind::OAuth => "oauth",
                ProviderAuthKind::ApiKey => "api-key",
                ProviderAuthKind::Acp => "acp",
                ProviderAuthKind::Local => "local",
            };
            let tier_badge = match &snap.billing {
                ProviderBilling::Subscription { tier, .. } | ProviderBilling::Acp { tier, .. } => {
                    tier.as_deref().filter(|t| !t.trim().is_empty())
                }
                _ => None,
            };
            let mut header = format!("  {} ({auth_label})", snap.provider);
            if let Some(tier) = tier_badge {
                header.push_str(&format!(" · {tier}"));
            }
            lines.push(header);
            lines.push(format!("    {}", usage_source_line(snap)));
            if let Some(at) = snap.fetched_at {
                lines.push(format!("    as of: {}", format_age(at, now)));
            }
            if let Some(UsageRoute::Unread { url, note }) = &snap.usage_route {
                lines.push(format!("    usage route (not read yet): {url}"));
                if let Some(note) = note {
                    lines.push(format!("      {note}"));
                }
            }
            if let Some(url) = snap.console_url.as_deref() {
                lines.push(format!("    console: {url}"));
            }

            match &snap.billing {
                ProviderBilling::Subscription { pools, .. } => {
                    if pools.is_empty() && snap.error.is_none() && snap.fetched_at.is_some() {
                        lines.push("    no quota pools reported".to_string());
                    }
                    push_quota_pools(lines, pools, ascii, now);
                    if has_period_activity(&snap.weekly) || has_period_activity(&snap.monthly) {
                        lines.push(format!("    {}", format_period_totals("7d", &snap.weekly)));
                        lines.push(format!(
                            "    {}",
                            format_period_totals("30d", &snap.monthly)
                        ));
                    }
                }
                ProviderBilling::Prepaid { balances } => {
                    if balances.is_empty() && snap.error.is_none() {
                        lines.push("    balance: unavailable".to_string());
                    }
                    for b in balances {
                        lines.push(format!("    balance: {}", format_prepaid_balance(b)));
                    }
                    lines.push(format!("    {}", format_period_totals("7d", &snap.weekly)));
                    lines.push(format!(
                        "    {}",
                        format_period_totals("30d", &snap.monthly)
                    ));
                }
                ProviderBilling::Acp {
                    pools,
                    billing,
                    billing_source,
                    session_cost,
                    ..
                } => {
                    lines.extend(format_acp_cost_lines(
                        &snap.provider,
                        *billing,
                        *billing_source,
                        session_cost,
                    ));
                    if pools.is_empty() && snap.error.is_none() && snap.source == UsageSource::Acp {
                        lines.push("    no quota pools reported".to_string());
                    }
                    push_quota_pools(lines, pools, ascii, now);
                    lines.push(format!("    {}", format_period_totals("7d", &snap.weekly)));
                    lines.push(format!(
                        "    {}",
                        format_period_totals("30d", &snap.monthly)
                    ));
                }
                ProviderBilling::Metered => {
                    lines.push(format!("    {}", format_period_totals("7d", &snap.weekly)));
                    lines.push(format!(
                        "    {}",
                        format_period_totals("30d", &snap.monthly)
                    ));
                }
            }

            if let Some(today) = snap.today_cost_usd {
                lines.push(format!("    today (UTC): ${today:.2}"));
            }
            if let Some(err) = snap.error.as_deref().filter(|e| !e.trim().is_empty()) {
                lines.push(format!("    error: {err}"));
            }
        }
    }
}

fn format_tokens_line(u: &SessionUsage) -> String {
    let mut line = format!("tokens: ↑{} input · ↓{} output", u.tokens_in, u.tokens_out);
    if let Some(rate) = u.cache_hit_rate() {
        line.push_str(&format!(
            " · prompt cache: {:.0}% read ({}), {} written",
            rate * 100.0,
            fmt_count(u.cache_read_tokens),
            fmt_count(u.cache_write_tokens)
        ));
    }
    if let Some(cost) = fmt_own_cost(u) {
        line.push_str(&format!(" · {cost}"));
    }
    line
}

/// One agent's own spend for its `/usage` row: nothing before any call,
/// "cost unknown" when none of its calls was priced (an ACP agent reports no
/// cost at all), and a floor when only some were.
fn fmt_own_cost(u: &SessionUsage) -> Option<String> {
    if u.own_cost_usd > 0.0 {
        let s = fmt_cost_maybe_partial(u.own_cost_usd, u.own_cost_partial);
        Some(format!("est. {s}"))
    } else if u.own_cost_partial {
        Some("cost unknown".to_string())
    } else {
        None
    }
}

fn format_context_line(u: &SessionUsage) -> String {
    match u.context_window {
        Some(w) if w > 0 => {
            let pct = ((u.ctx_used() as f64 / w as f64) * 100.0).clamp(0.0, 100.0);
            format!(
                "context: {} / {} ({:.0}%)",
                fmt_count(u.ctx_used()),
                fmt_count(w as usize),
                pct
            )
        }
        _ => format!("context: {}", fmt_count(u.ctx_used())),
    }
}

/// The `/usage` card line saying where a provider's remote figures come from,
/// or that hrdr reads none for it, so no card is a bare ledger.
fn usage_source_line(snap: &ProviderUsageSnapshot) -> &'static str {
    match snap.source {
        UsageSource::ResponseHeaders | UsageSource::StreamEvent if snap.fetched_at.is_none() => {
            "remote usage: read off model responses; none has arrived yet"
        }
        UsageSource::ResponseHeaders | UsageSource::StreamEvent => {
            "remote usage: read off model responses"
        }
        UsageSource::Acp => "remote usage: the agent's ACP quota reports",
        UsageSource::HttpFetch => "remote usage: the provider's usage API",
        UsageSource::TooManyRequests => {
            "remote usage: only a limit a 429 named as used up; local ledger otherwise"
        }
        UsageSource::None => match &snap.billing {
            ProviderBilling::Acp { session_cost, .. } if session_cost.is_empty() => {
                "remote usage: none; tier and ledger only (the agent reports no quota)"
            }
            ProviderBilling::Acp { .. } => {
                "remote usage: the agent's reported cost; tier and ledger otherwise (the agent reports no quota)"
            }
            _ => match snap.usage_route {
                Some(UsageRoute::Unread { .. }) => "remote usage: not read yet; local ledger only",
                Some(UsageRoute::NoneDocumented) => {
                    "remote usage: none documented; local ledger only"
                }
                None => "remote usage: none read by hrdr; local ledger only",
            },
        },
    }
}

/// Append every pool and its meters to the `/usage` page: a heading per pool
/// (its state when exhausted or unavailable — an unknown state, like an
/// available one, adds nothing — its description and URL when given), then
/// one row per meter with a bar when a share used is known. A lapsed pool
/// (exhausted, and reset since) is left out.
fn push_quota_pools(lines: &mut Vec<String>, pools: &[QuotaPool], ascii: bool, now: u64) {
    for pool in pools.iter().filter(|p| !p.lapsed(now)) {
        let mut heading = format!("    {}", pool.display_label());
        match pool.state {
            None | Some(QuotaPoolState::Available) => {}
            Some(QuotaPoolState::Exhausted) => heading.push_str(" · exhausted"),
            Some(QuotaPoolState::Unavailable) => heading.push_str(" · unavailable"),
        }
        if let Some(desc) = pool.description.as_deref().filter(|d| !d.trim().is_empty()) {
            heading.push_str(&format!(" — {desc}"));
        }
        lines.push(heading);
        if let Some(url) = pool.url.as_deref().filter(|u| !u.trim().is_empty()) {
            lines.push(format!("      {url}"));
        }
        for meter in &pool.meters {
            lines.push(format_quota_meter(meter, ascii, now));
        }
    }
}

fn format_quota_meter(meter: &QuotaMeter, ascii: bool, now: u64) -> String {
    let mut row = format!("      {:<14}", meter.display_label());
    if let Some(pct) = meter.percent_used() {
        row.push_str(&format!(" {} {pct:>3.0}%", format_progress_bar(pct, ascii)));
    }
    let unit = meter.unit.as_deref().unwrap_or("");
    let amount = |v: f64| format_quota_amount(v, unit);
    let figures = match (meter.used, meter.limit, meter.remaining) {
        (Some(used), Some(limit), _) => Some(format!("{}/{}", amount(used), amount(limit))),
        (_, _, Some(remaining)) => Some(format!("{} left", amount(remaining))),
        (Some(used), None, None) => Some(format!("{} used", amount(used))),
        (None, _, None) => None,
    };
    if let Some(figures) = figures {
        row.push_str(&format!(" · {figures}"));
        if !unit.is_empty() {
            row.push_str(&format!(" {unit}"));
        }
    }
    match meter.status {
        Some(QuotaMeterStatus::Warning) => row.push_str(" · warning"),
        Some(QuotaMeterStatus::Exceeded) => row.push_str(" · exceeded"),
        Some(QuotaMeterStatus::Ok | QuotaMeterStatus::Unknown) | None => {}
    }
    if let Some(resets_at) = meter.resets_at {
        row.push_str(&format!(
            "  (resets in {})",
            format_reset_countdown(resets_at, now)
        ));
    }
    row.trim_end().to_string()
}

/// A meter figure: two decimals for a currency (an ISO 4217 code, three
/// uppercase letters), else a whole count abbreviated like token counts, else
/// two decimals.
fn format_quota_amount(value: f64, unit: &str) -> String {
    let is_currency = unit.len() == 3 && unit.bytes().all(|b| b.is_ascii_uppercase());
    if !is_currency && value >= 0.0 && value.fract() == 0.0 && value <= usize::MAX as f64 {
        fmt_count(value as usize)
    } else {
        format!("{value:.2}")
    }
}

fn format_progress_bar(used_pct: f64, ascii: bool) -> String {
    const BAR_WIDTH: usize = 10;
    let clamped = if used_pct.is_finite() {
        used_pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let filled = ((clamped / 100.0) * BAR_WIDTH as f64).round() as usize;
    let filled = filled.min(BAR_WIDTH);
    let empty = BAR_WIDTH - filled;
    let (fill_ch, empty_ch) = if ascii { ('#', '.') } else { ('█', '░') };
    let mut bar = String::with_capacity(BAR_WIDTH * 4 + 2);
    bar.push('[');
    for _ in 0..filled {
        bar.push(fill_ch);
    }
    for _ in 0..empty {
        bar.push(empty_ch);
    }
    bar.push(']');
    bar
}

fn format_reset_countdown(resets_at: u64, now: u64) -> String {
    match resets_at.saturating_sub(now) {
        0 => "now".to_string(),
        rem => format_span(rem),
    }
}

/// How long ago `at` was, for a card's `as of` row; a time not yet past (a
/// clock that moved back) reads as "just now".
fn format_age(at: u64, now: u64) -> String {
    match now.saturating_sub(at) {
        0 => "just now".to_string(),
        age => format!("{} ago", format_span(age)),
    }
}

/// A positive number of seconds in its two largest units: `2d 3h`, `4h 12m`,
/// `5m`, `42s`.
fn format_span(rem: u64) -> String {
    if rem >= 86_400 {
        let d = rem / 86_400;
        let h = (rem % 86_400) / 3600;
        if h > 0 {
            format!("{d}d {h}h")
        } else {
            format!("{d}d")
        }
    } else if rem >= 3600 {
        let h = rem / 3600;
        let m = (rem % 3600) / 60;
        if m > 0 {
            format!("{h}h {m}m")
        } else {
            format!("{h}h")
        }
    } else if rem >= 60 {
        format!("{}m", rem / 60)
    } else {
        format!("{rem}s")
    }
}

fn format_currency_amount(amount: f64, currency: &str) -> String {
    if currency.eq_ignore_ascii_case("USD") {
        format!("${amount:.2}")
    } else {
        format!("{amount:.2} {currency}")
    }
}

/// An ACP card's billing and the cost its live session reported. A
/// subscription's cost is "API-equivalent" and counts toward nothing; a
/// metered one's USD is the session's spend, and another currency is shown but
/// never summed with it. The billing row says when the billing was detected
/// from the agent's auth status or is only the preset default; Command Code's
/// figure is a list-price estimate, as its own `estimateSessionCostUsd` is.
fn format_acp_cost_lines(
    provider: &str,
    billing: Option<AcpBilling>,
    billing_source: Option<AcpBillingSource>,
    session_cost: &BTreeMap<String, f64>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(billing) = billing {
        let provenance = match billing_source {
            Some(AcpBillingSource::Detected) => " (detected)",
            Some(AcpBillingSource::Default) => " (default)",
            Some(AcpBillingSource::Configured) | None => "",
        };
        lines.push(format!("    billing: {}{provenance}", billing.as_str()));
    }
    if session_cost.is_empty() {
        return lines;
    }
    let amounts = session_cost
        .iter()
        .map(|(currency, amount)| format_currency_amount(*amount, currency))
        .collect::<Vec<_>>()
        .join(" · ");
    let counted = match billing {
        Some(AcpBilling::Subscription) => "API-equivalent, not counted as spend",
        Some(AcpBilling::Metered) if session_cost.keys().all(|c| c == "USD") => "counted as spend",
        Some(AcpBilling::Metered) => "only USD is counted as spend",
        None => "not counted as spend",
    };
    let note = if crate::ProviderName::new(provider).as_str() == "command-code-acp" {
        format!("list-price estimate, {counted}")
    } else {
        counted.to_string()
    };
    lines.push(format!("    agent session cost: {amounts} ({note})"));
    lines
}

fn format_prepaid_balance(b: &PrepaidBalance) -> String {
    let mut out = if b.currency.eq_ignore_ascii_case("USD") {
        format!("${:.2} USD", b.total)
    } else {
        format!("{:.2} {}", b.total, b.currency)
    };
    let mut parts = Vec::new();
    if let Some(granted) = b.granted {
        parts.push(format!(
            "granted {}",
            format_currency_amount(granted, &b.currency)
        ));
    }
    if let Some(topped_up) = b.topped_up {
        parts.push(format!(
            "topped-up {}",
            format_currency_amount(topped_up, &b.currency)
        ));
    }
    if !parts.is_empty() {
        out.push_str(&format!(" ({})", parts.join(" · ")));
    }
    if !b.is_available {
        out.push_str(" [unavailable]");
    }
    out
}

fn has_period_activity(p: &PeriodTotals) -> bool {
    p.requests > 0
        || p.cost_usd > 0.0
        || p.input_tokens > 0
        || p.output_tokens > 0
        || p.cache_read_tokens > 0
        || p.cache_write_tokens > 0
        || p.reasoning_tokens > 0
}

fn format_period_totals(label: &str, p: &PeriodTotals) -> String {
    let cost = if p.cost_usd.is_finite() && p.cost_usd > 0.0 {
        format!("${:.2}", p.cost_usd)
    } else {
        "$0.00".to_string()
    };
    let mut out = format!(
        "{label}: {cost} · ↑{} ↓{}",
        fmt_count(p.input_tokens as usize),
        fmt_count(p.output_tokens as usize),
    );
    if p.cache_read_tokens > 0 {
        out.push_str(&format!(
            " · cache {}",
            fmt_count(p.cache_read_tokens as usize)
        ));
    }
    if p.requests > 0 {
        let noun = if p.requests == 1 { "req" } else { "reqs" };
        out.push_str(&format!(" ({} {noun})", p.requests));
    }
    out
}

/// What `agent_usage` answers before any refresh has landed.
const AGENT_USAGE_NOTHING_COLLECTED: &str = "No provider usage has been collected this session. \
agent_usage reads only what the `/usage` page last collected and makes no network call; \
ask the user to open `/usage` to collect it.";

/// The `agent_usage` tool's answer: the provider cards as [`render_provider_cards`]
/// draws them on the `/usage` page, headed by how long ago they were collected.
/// The bars are ASCII: fewer tokens than block glyphs, and the same text
/// whatever the user's glyph mode.
pub(crate) fn render_agent_usage(cached: Option<&CachedProviderUsage>, now: u64) -> String {
    let Some(cached) = cached else {
        return AGENT_USAGE_NOTHING_COLLECTED.to_string();
    };
    format!(
        "Provider usage as the `/usage` page collected it {}. Cached, not live: this tool \
         makes no network call. A card's `as of` row says how old its remote figures are, and \
         a card without one holds no remote reading; an `error` row is its last read failing. \
         For fresher figures, ask the user to open `/usage`.\n\n{}",
        format_age(cached.collected_at, now),
        render_provider_cards(&cached.cards, false, true, now)
    )
}

/// `agent_usage`: the `/usage` page's provider cards, read from the
/// [`ProviderUsageCache`] the frontend fills, never fetched inside a turn.
pub(crate) struct AgentUsageTool {
    pub(crate) cache: ProviderUsageCache,
}

#[async_trait::async_trait]
impl hrdr_tools::Tool for AgentUsageTool {
    fn name(&self) -> &'static str {
        "agent_usage"
    }

    fn description(&self) -> &'static str {
        "The provider usage the user's `/usage` page shows: one card per connected provider — \
         subscription and quota windows (share used, time to reset), prepaid balances, an ACP \
         agent's billing and the cost it reported, and hrdr's local 7d/30d spend and token \
         totals. Cached, never live: it reads what `/usage` last collected and makes no network \
         call, so the result says how long ago that was, and each card's `as of` row how old its \
         remote figures are; an `error` row is a failed read. Call it before choosing a model or \
         provider for costly work, or when the user asks how much quota is left. When nothing \
         has been collected, or the figures are too old to go on, ask the user to open `/usage`. \
         Takes no arguments; read-only, and it shows no API keys or auth tokens."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Ok(render_agent_usage(self.cache.load().as_ref(), now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_count_ranges() {
        assert_eq!(fmt_count(840), "840");
        assert_eq!(fmt_count(12_400), "12.4k");
        assert_eq!(fmt_count(1_800_000), "1.8M");
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
    }

    #[test]
    fn fmt_cost_keeps_subcent_precision() {
        assert_eq!(fmt_cost(0.0042), "$0.0042");
        assert_eq!(fmt_cost(0.0), "$0.00");
        assert_eq!(fmt_cost(1.237), "$1.24");
    }

    #[test]
    fn fmt_cost_partial_marks_an_incomplete_total() {
        // Complete total is shown bare.
        assert_eq!(fmt_cost_maybe_partial(1.237, false), "$1.24");
        // A total that excluded unpriced usage is a floor, and says so — never a
        // bare figure that looks complete.
        assert_eq!(
            fmt_cost_maybe_partial(1.237, true),
            "≥ $1.24 (excludes unpriced usage)"
        );
    }

    /// A billing row names when billing was detected from the agent's auth
    /// status or is only the preset default, and stays plain when configured.
    #[test]
    fn acp_card_says_when_billing_was_detected_or_defaulted() {
        let no_cost = BTreeMap::new();
        assert_eq!(
            format_acp_cost_lines(
                "claude-acp",
                Some(AcpBilling::Subscription),
                Some(AcpBillingSource::Detected),
                &no_cost,
            ),
            ["    billing: subscription (detected)"]
        );
        assert_eq!(
            format_acp_cost_lines(
                "claude-acp",
                Some(AcpBilling::Subscription),
                Some(AcpBillingSource::Default),
                &no_cost,
            ),
            ["    billing: subscription (default)"]
        );
        assert_eq!(
            format_acp_cost_lines(
                "claude-acp",
                Some(AcpBilling::Metered),
                Some(AcpBillingSource::Configured),
                &no_cost,
            ),
            ["    billing: metered"]
        );
        let card = ProviderUsageSnapshot {
            provider: "claude-acp".to_string(),
            auth_kind: ProviderAuthKind::Acp,
            billing: ProviderBilling::Acp {
                tier: None,
                pools: Vec::new(),
                billing: Some(AcpBilling::Subscription),
                billing_source: Some(AcpBillingSource::Detected),
                session_cost: BTreeMap::from([("USD".to_string(), 2.0)]),
            },
            weekly: PeriodTotals::default(),
            monthly: PeriodTotals::default(),
            source: UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        };
        let out = render_provider_cards(&[card], false, true, 0);
        assert!(
            out.lines()
                .any(|line| line == "    billing: subscription (detected)"),
            "{out}"
        );
        assert!(
            out.lines().any(|line| {
                line == "    agent session cost: $2.00 (API-equivalent, not counted as spend)"
            }),
            "{out}"
        );
    }

    /// Command Code reports a list-price estimate: its cost row says so, for
    /// USD-only and mixed-currency totals alike; another agent's is plain spend.
    #[test]
    fn command_code_acp_cost_is_labelled_a_list_price_estimate() {
        let usd = BTreeMap::from([("USD".to_string(), 1.0)]);
        assert_eq!(
            format_acp_cost_lines(
                "command-code-acp",
                Some(AcpBilling::Metered),
                Some(AcpBillingSource::Configured),
                &usd,
            ),
            [
                "    billing: metered",
                "    agent session cost: $1.00 (list-price estimate, counted as spend)",
            ]
        );
        let mixed = BTreeMap::from([("USD".to_string(), 1.0), ("EUR".to_string(), 0.5)]);
        let lines = format_acp_cost_lines(
            "command-code-acp",
            Some(AcpBilling::Metered),
            Some(AcpBillingSource::Configured),
            &mixed,
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("(list-price estimate, only USD is counted as spend)")),
            "{lines:?}"
        );
        let other = format_acp_cost_lines(
            "opencode-acp",
            Some(AcpBilling::Metered),
            Some(AcpBillingSource::Default),
            &usd,
        );
        assert!(
            other
                .iter()
                .any(|line| line.ends_with("(counted as spend)")),
            "{other:?}"
        );
    }

    fn pool(state: Option<QuotaPoolState>, meter: QuotaMeter) -> QuotaPool {
        QuotaPool {
            id: "plan".to_string(),
            label: None,
            description: None,
            url: None,
            state,
            meters: vec![meter],
        }
    }

    /// A pool whose state the source did not report names no state on the
    /// page, as an available one does.
    #[test]
    fn a_pool_of_unknown_state_names_no_state_on_the_page() {
        let unknown = pool(
            None,
            QuotaMeter {
                id: "quota".to_string(),
                used_pct: Some(70.0),
                ..Default::default()
            },
        );
        let mut lines = Vec::new();
        push_quota_pools(&mut lines, std::slice::from_ref(&unknown), true, 0);
        assert_eq!(lines[0], "    plan", "no state word for an unknown state");
    }

    /// An exhausted pool shows on the page until its reset time, and not from
    /// then on.
    #[test]
    fn an_exhausted_pool_leaves_the_page_once_it_resets() {
        let spent = QuotaPool {
            id: "5_hour".to_string(),
            label: Some("5 hour".to_string()),
            ..pool(
                Some(QuotaPoolState::Exhausted),
                QuotaMeter {
                    id: "5_hour".to_string(),
                    label: Some("5 hour".to_string()),
                    used_pct: Some(100.0),
                    resets_at: Some(1_000),
                    ..Default::default()
                },
            )
        };
        let pools = std::slice::from_ref(&spent);
        let mut lines = Vec::new();
        push_quota_pools(&mut lines, pools, true, 999);
        assert_eq!(lines[0], "    5 hour · exhausted");

        let mut lines = Vec::new();
        push_quota_pools(&mut lines, pools, true, 1_000);
        assert!(lines.is_empty(), "{lines:?}");
    }

    const NOW: u64 = 1_800_000_000;

    /// Two cards as a refresh leaves them: a ChatGPT subscription whose window
    /// arrived five minutes ago, and a prepaid card whose read failed.
    fn fixture_cards() -> Vec<ProviderUsageSnapshot> {
        vec![
            ProviderUsageSnapshot {
                provider: "openai".to_string(),
                auth_kind: ProviderAuthKind::OAuth,
                billing: ProviderBilling::Subscription {
                    tier: Some("plus".to_string()),
                    pools: vec![QuotaPool {
                        id: "codex".to_string(),
                        label: Some("GPT-5.5".to_string()),
                        state: Some(QuotaPoolState::Available),
                        meters: vec![QuotaMeter {
                            id: "primary".to_string(),
                            label: Some("5h".to_string()),
                            used_pct: Some(30.0),
                            resets_at: Some(NOW + 2 * 3600),
                            ..Default::default()
                        }],
                        ..pool(None, QuotaMeter::default())
                    }],
                },
                weekly: PeriodTotals::default(),
                monthly: PeriodTotals::default(),
                source: UsageSource::ResponseHeaders,
                fetched_at: Some(NOW - 300),
                error: None,
                today_cost_usd: None,
                console_url: None,
                usage_route: None,
            },
            ProviderUsageSnapshot {
                provider: "deepseek".to_string(),
                auth_kind: ProviderAuthKind::ApiKey,
                billing: ProviderBilling::Prepaid {
                    balances: Vec::new(),
                },
                weekly: PeriodTotals::default(),
                monthly: PeriodTotals::default(),
                source: UsageSource::HttpFetch,
                fetched_at: None,
                error: Some("DeepSeek balance request failed with HTTP 500".to_string()),
                today_cost_usd: None,
                console_url: None,
                usage_route: None,
            },
        ]
    }

    fn fixture_cache() -> CachedProviderUsage {
        CachedProviderUsage {
            cards: fixture_cards(),
            collected_at: NOW - 120,
        }
    }

    /// The tool answers with the cached cards, saying how long ago they were
    /// collected and how old each card's remote figures are, and names a
    /// failed read rather than leaving the card silently empty.
    #[test]
    fn agent_usage_reports_the_cached_cards_with_their_age_and_errors() {
        let out = render_agent_usage(Some(&fixture_cache()), NOW);
        assert!(
            out.starts_with("Provider usage as the `/usage` page collected it 2m ago."),
            "{out}"
        );
        assert!(out.contains("makes no network call"), "{out}");
        let rows: Vec<&str> = out.lines().collect();
        let at = |prefix: &str| {
            rows.iter()
                .position(|l| l.starts_with(prefix))
                .unwrap_or_else(|| panic!("a `{prefix}` row:\n{out}"))
        };
        let openai = at("  openai (oauth) · plus");
        assert_eq!(
            rows[openai + 1],
            "    remote usage: read off model responses"
        );
        assert_eq!(rows[openai + 2], "    as of: 5m ago");
        assert!(
            out.contains("      5h             [###.......]  30%  (resets in 2h)"),
            "{out}"
        );
        let deepseek = at("  deepseek (api-key)");
        assert_eq!(
            rows[deepseek + 1],
            "    remote usage: the provider's usage API"
        );
        assert!(
            !rows[deepseek + 2].contains("as of"),
            "no remote reading, so no age: {out}"
        );
        assert!(
            out.contains("    error: DeepSeek balance request failed with HTTP 500"),
            "{out}"
        );
    }

    /// Before any refresh the tool says nothing was collected and how to get
    /// it, rather than answering with an empty report.
    #[test]
    fn agent_usage_says_so_when_nothing_was_collected() {
        assert_eq!(render_agent_usage(None, NOW), AGENT_USAGE_NOTHING_COLLECTED);
    }

    /// The `/usage` page and the tool render one report: the tool's cards are
    /// the page's "Connected providers" section, row for row.
    #[test]
    fn the_usage_page_and_agent_usage_render_the_same_cards() {
        let cached = fixture_cache();
        let page = render_usage_page(&PaneSet::new(), &cached.cards, false, true, NOW);
        let tool = render_agent_usage(Some(&cached), NOW);
        let (_, cards) = tool.split_once("\n\n").expect("a heading, then the cards");
        assert!(cards.starts_with("Connected providers\n"), "{tool}");
        assert!(
            page.ends_with(&format!("\n\n{cards}")),
            "page:\n{page}\n\ntool:\n{tool}"
        );
    }

    /// The tool is registered on every hrdr agent, read-only (so a read-only
    /// profile keeps it; jail's fixed tool set and a profile's `tools:` list
    /// without it drop it), reads the cache the config hands it as it
    /// stands at call time, and refuses an argument it does not take.
    #[tokio::test]
    async fn an_agent_reads_agent_usage_from_the_cache_its_config_carries() {
        let cache = ProviderUsageCache::default();
        let agent = crate::Agent::new(crate::AgentConfig {
            provider_usage_cache: cache.clone(),
            ..Default::default()
        })
        .unwrap();
        assert!(
            agent
                .tools
                .read_only_names()
                .contains(&"agent_usage".to_string()),
            "agent_usage is read-only"
        );
        let call = |args: serde_json::Value| agent.tools.execute("agent_usage", args, &agent.ctx);
        let before = call(serde_json::json!({})).await.unwrap();
        assert!(before.starts_with("<untrusted-content-"), "{before}");
        assert!(before.contains("source=\"agent_usage\""), "{before}");
        assert!(before.contains(AGENT_USAGE_NOTHING_COLLECTED), "{before}");

        cache.store(fixture_cards(), NOW);
        let after = call(serde_json::json!({})).await.unwrap();
        assert!(after.contains("  openai (oauth) · plus"), "{after}");
        assert!(after.contains("    error: DeepSeek balance"), "{after}");

        let refused = call(serde_json::json!({"provider": "openai"}))
            .await
            .expect_err("agent_usage takes no arguments");
        assert!(refused.to_string().contains("provider"), "{refused:#}");
    }

    /// A refusal between refreshes replaces the cards but not when they were
    /// collected; before the first refresh it stores nothing.
    #[test]
    fn updating_the_cards_keeps_when_they_were_collected() {
        let cache = ProviderUsageCache::default();
        cache.update_cards(fixture_cards());
        assert_eq!(cache.load(), None, "nothing collected, nothing to update");
        cache.store(Vec::new(), NOW - 60);
        cache.update_cards(fixture_cards());
        assert_eq!(
            cache.load(),
            Some(CachedProviderUsage {
                cards: fixture_cards(),
                collected_at: NOW - 60,
            })
        );
    }
}
