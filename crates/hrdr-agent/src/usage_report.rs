//! The `/usage` report: the session's own figures and one card per connected
//! provider, as text. Every frontend renders this one report, so what the
//! page shows cannot drift between them.

use std::collections::BTreeMap;

use crate::acp::AcpBilling;
use crate::{
    PaneSet, PeriodTotals, PrepaidBalance, ProviderAuthKind, ProviderBilling,
    ProviderUsageSnapshot, QuotaMeter, QuotaMeterStatus, QuotaPool, QuotaPoolState, SessionUsage,
    UsageRoute, UsageSource,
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

/// Render the unified `/usage` page text (first line `"Usage"` is the page
/// heading read by `popup_title_and_body`): the session summary from `panes`,
/// then `cards`, one per connected provider. `refreshing` says a refresh is in
/// flight; `ascii` draws the bars in ASCII; `now` (Unix seconds) decides which
/// pools have lapsed and how far off a reset is.
pub fn render_usage_page(
    panes: &PaneSet,
    cards: &[ProviderUsageSnapshot],
    refreshing: bool,
    ascii: bool,
    now: u64,
) -> String {
    let mut lines = vec!["Usage".to_string()];
    push_session_summary(&mut lines, panes);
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
    lines.push(String::new());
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
                    session_cost,
                    ..
                } => {
                    lines.extend(format_acp_cost_lines(*billing, session_cost));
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
    let rem = resets_at.saturating_sub(now);
    if rem == 0 {
        return "now".to_string();
    }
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
/// never summed with it.
fn format_acp_cost_lines(
    billing: Option<AcpBilling>,
    session_cost: &BTreeMap<String, f64>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(billing) = billing {
        lines.push(format!("    billing: {}", billing.as_str()));
    }
    if session_cost.is_empty() {
        return lines;
    }
    let amounts = session_cost
        .iter()
        .map(|(currency, amount)| format_currency_amount(*amount, currency))
        .collect::<Vec<_>>()
        .join(" · ");
    let note = match billing {
        Some(AcpBilling::Subscription) => "API-equivalent, not counted as spend".to_string(),
        Some(AcpBilling::Metered) => {
            if session_cost.keys().all(|c| c == "USD") {
                "counted as spend".to_string()
            } else {
                "only USD is counted as spend".to_string()
            }
        }
        None => "not counted as spend".to_string(),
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
}
