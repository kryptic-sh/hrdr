//! Provider usage and quota: the `/usage` page, the refresh behind it, and the
//! status bar's badge.

use super::*;

impl super::App {
    /// `/usage` (alias `/cost`): open the unified usage page immediately with
    /// the current session summary and any cached provider snapshots, then kick
    /// off a non-blocking background refresh across all connected providers.
    pub(super) fn usage_cmd(&mut self) {
        self.provider_usage_loading = true;
        let cols = self.usage_page_cols();
        let text = self.render_usage_page();
        self.popup = Some(NoticePopup::usage(text, cols));
        self.spawn_provider_usage_refresh();
    }

    /// Trigger a fresh non-blocking background refresh of connected provider
    /// usage/quota/balance snapshots (invoked by `/usage`, `/cost`, or pressing
    /// `r` while the `/usage` page is open).
    pub(super) fn refresh_provider_usage(&mut self) {
        self.provider_usage_loading = true;
        if self
            .popup
            .as_ref()
            .is_some_and(|p| p.kind == PopupKind::Usage)
        {
            let cols = self.usage_page_cols();
            let text = self.render_usage_page();
            if let Some(popup) = &mut self.popup {
                popup.text = text;
                popup.cols = cols;
            }
        }
        self.spawn_provider_usage_refresh();
    }

    fn spawn_provider_usage_refresh(&self) {
        let cfg = self.cfg.clone();
        let live_oauth_quota = self.live_oauth_quota();
        let acp_sources = self.collect_live_acp_quota();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // The collection runs on what each ACP connection holds now while
            // every agent is asked for a fresh snapshot, all at once, so the
            // refresh takes one timeout however many agents there are; the
            // fresh answers then fill their cards.
            let cached: std::collections::BTreeMap<String, hrdr_agent::AcpLiveQuota> = acp_sources
                .iter()
                .map(|(provider, source)| (provider.clone(), source.cached()))
                .collect();
            let refreshes = hrdr_agent::acp::quota::refresh_acp_quota(acp_sources);
            let collection = hrdr_app::collect_connected_provider_usage(
                &cfg,
                live_oauth_quota.as_deref(),
                &cached,
            );
            let (refreshed, mut snapshots) = tokio::join!(refreshes, collection);
            hrdr_agent::acp::quota::apply_acp_refresh(&mut snapshots, refreshed);
            let _ = tx.send(TurnMsg::ProviderUsageRefreshed(snapshots)).await;
        });
    }

    fn is_oauth_provider(&self, provider: &str) -> bool {
        let canonical = hrdr_agent::ProviderName::new(provider);
        provider.eq_ignore_ascii_case("chatgpt")
            || hrdr_agent::resolve_provider_in(&self.cfg.providers, canonical.as_str())
                .is_some_and(|r| r.kind == hrdr_agent::ResolvedProviderKind::ChatGptOAuth)
    }

    /// The quota report a ChatGPT-OAuth pane's last response carried: the
    /// active pane's, else the main pane's, else the first sub-agent's that has
    /// one.
    fn live_oauth_quota(&self) -> Option<std::sync::Arc<hrdr_app::QuotaReport>> {
        std::iter::once(self.panes.active_pane())
            .chain(std::iter::once(self.panes.main()))
            .chain(self.panes.subs())
            .filter(|pane| self.is_oauth_provider(pane.provider()))
            .find_map(|pane| pane.state().usage.quota.clone())
    }

    /// Put the limits refused calls reported (an OpenCode Go 429's, read off
    /// the call, never fetched) onto each provider's freshly collected
    /// snapshot: for each provider, the newest such report (by `received_at`)
    /// any of its panes holds — a later refusal knows more than an earlier one,
    /// whichever pane met it (see [`hrdr_app::apply_refusal_quota`]).
    pub(in crate::app) fn apply_refusal_quotas(&mut self) {
        let now = now_unix_secs();
        let mut newest: std::collections::BTreeMap<String, std::sync::Arc<hrdr_app::QuotaReport>> =
            std::collections::BTreeMap::new();
        for pane in std::iter::once(self.panes.main()).chain(self.panes.subs()) {
            let Some(report) = pane.state().usage.quota.clone() else {
                continue;
            };
            if report.source != hrdr_app::UsageSource::TooManyRequests {
                continue;
            }
            let provider = hrdr_agent::ProviderName::new(pane.provider())
                .as_str()
                .to_string();
            match newest.get(&provider) {
                Some(held) if held.received_at >= report.received_at => {}
                _ => {
                    newest.insert(provider, report);
                }
            }
        }
        for (provider, report) in newest {
            hrdr_app::apply_refusal_quota(&mut self.provider_usage, &provider, &report, now);
        }
    }

    /// A refresh landed: hand its cards, collected now, to the agents'
    /// `agent_usage` tool.
    pub(in crate::app) fn publish_provider_usage(&self) {
        self.provider_usage_cache
            .store(self.provider_usage.clone(), now_unix_secs());
    }

    /// A refused call just reported its limits (`AgentEvent::Quota`): put them
    /// on the cached cards, the agents' copy included, and redraw an open
    /// `/usage` page so it shows the refusal as it arrives rather than at the
    /// next refresh.
    pub(in crate::app) fn on_refusal_quota(&mut self) {
        self.apply_refusal_quotas();
        self.provider_usage_cache
            .update_cards(self.provider_usage.clone());
        if self
            .popup
            .as_ref()
            .is_some_and(|p| p.kind == PopupKind::Usage)
        {
            let cols = self.usage_page_cols();
            let text = self.render_usage_page();
            if let Some(popup) = &mut self.popup {
                popup.text = text;
                popup.cols = cols;
            }
        }
    }

    /// Every pane's live ACP session, by canonical provider name (the first
    /// pane on a provider keeps it): the source `/usage` asks for a fresh quota
    /// snapshot and falls back to the tier from. Read from the agent handle's
    /// lock-free quota slot, so a pane with a turn in flight still contributes
    /// its connection.
    pub(in crate::app) fn collect_live_acp_quota(
        &self,
    ) -> std::collections::BTreeMap<String, hrdr_agent::acp::AcpQuota> {
        let mut sources = std::collections::BTreeMap::new();
        let mut probe_pane = |pane: &hrdr_app::Pane| {
            if let Some(source) = self.live_acp_quota(pane) {
                let canonical = hrdr_agent::ProviderName::new(pane.provider())
                    .as_str()
                    .to_string();
                sources.entry(canonical).or_insert(source);
            }
        };
        probe_pane(self.panes.main());
        for sub in self.panes.subs() {
            probe_pane(sub);
        }
        sources
    }

    /// `pane`'s live ACP session, read from its agent handle without the agent's
    /// lock: a push that arrives during a running turn reaches the bar as it
    /// lands.
    fn live_acp_quota(&self, pane: &hrdr_app::Pane) -> Option<hrdr_agent::acp::AcpQuota> {
        // The quota is a live session's: a look at it loads nothing.
        self.registry.loaded_handle(pane.id.key())?.acp_quota()
    }

    /// The focused pane's quota-bearing billing for the status bar: its live
    /// ACP connection's snapshot when it holds one (pushes land there as they
    /// arrive), else the cached `/usage` snapshot for its provider.
    fn focused_quota_billing(&self) -> Option<std::borrow::Cow<'_, hrdr_app::ProviderBilling>> {
        let pane = self.panes.active_pane();
        if let Some(live) = self.live_acp_quota(pane).map(|q| q.cached())
            && let Some(pools) = live.pools
        {
            return Some(std::borrow::Cow::Owned(hrdr_app::ProviderBilling::Acp {
                tier: live.tier,
                pools,
                billing: live.billing,
                billing_source: live.billing_source,
                session_cost: live.session_cost,
            }));
        }
        self.provider_usage_for(pane.provider())
            .map(|snap| std::borrow::Cow::Borrowed(&snap.billing))
    }

    /// Look up the cached [`hrdr_app::ProviderUsageSnapshot`] for `provider`
    /// (matching by canonical provider name).
    pub(crate) fn provider_usage_for(
        &self,
        provider: &str,
    ) -> Option<&hrdr_app::ProviderUsageSnapshot> {
        let needle = hrdr_agent::ProviderName::new(provider);
        self.provider_usage
            .iter()
            .find(|snap| hrdr_agent::ProviderName::new(&snap.provider).as_str() == needle.as_str())
    }

    /// The quota buckets for the **currently focused pane's provider**, used by
    /// the hudr status bar and custom `statusline_command` JSON payload.
    ///
    /// Prefers the focused pane's own live `rate_limits`, then the pools of
    /// its own live quota report (a ChatGPT/Codex response's), then its quota
    /// pools from [`Self::focused_quota_billing`] (its agent's live ACP
    /// snapshot, else the cached pools for that same provider). Pools become
    /// buckets through [`hrdr_app::quota_from_pools`]: each meter keyed by its
    /// meter id unless an earlier meter took the id, and then by `pool/meter`.
    /// Never leaks another provider's quota onto a focused sub-agent.
    pub(crate) fn focused_provider_quota(
        &self,
    ) -> Option<std::collections::BTreeMap<String, hrdr_app::QuotaBucket>> {
        let pane = self.panes.active_pane();
        let usage = &pane.state().usage;
        if let Some(live) = usage
            .rate_limits
            .as_ref()
            .and_then(hrdr_app::quota_from_rate_limits)
        {
            return Some(live);
        }
        if let Some(live) = usage
            .quota
            .as_ref()
            .and_then(|report| hrdr_app::quota_from_pools(&report.pools, now_unix_secs()))
        {
            return Some(live);
        }
        let billing = self.focused_quota_billing()?;
        hrdr_app::quota_from_pools(quota_pools(&billing), now_unix_secs())
    }

    /// Compact provider quota/balance/tier badge for the **currently focused
    /// pane's provider**, rendered on the native status bar.
    pub(crate) fn focused_provider_usage_badge(&self) -> Option<String> {
        let pane = self.panes.active_pane();
        // The pane's own live plan windows first: they are the newest reading,
        // and a cached snapshot is only as fresh as the last `/usage` refresh.
        if let Some(badge) =
            pane.state().usage.quota.as_ref().and_then(|report| {
                pools_badge(report.tier.as_deref(), &report.pools, now_unix_secs())
            })
        {
            return Some(badge);
        }
        if let Some(billing) = self.focused_quota_billing() {
            match billing.as_ref() {
                hrdr_app::ProviderBilling::Subscription { tier, pools }
                | hrdr_app::ProviderBilling::Acp { tier, pools, .. } => {
                    if let Some(badge) = pools_badge(tier.as_deref(), pools, now_unix_secs()) {
                        return Some(badge);
                    }
                }
                hrdr_app::ProviderBilling::Prepaid { balances } => {
                    if let Some(b) = balances
                        .iter()
                        .find(|b| b.is_available)
                        .or_else(|| balances.first())
                    {
                        return Some(if b.currency.eq_ignore_ascii_case("USD") {
                            format!("bal ${:.2}", b.total)
                        } else {
                            format!("bal {:.2} {}", b.total, b.currency)
                        });
                    }
                }
                hrdr_app::ProviderBilling::Metered => {}
            }
        }
        let live = pane
            .state()
            .usage
            .rate_limits
            .as_ref()
            .and_then(hrdr_app::quota_from_rate_limits)?;
        let (name, bucket) = live
            .iter()
            .min_by(|(_, a), (_, b)| a.remaining_fraction.total_cmp(&b.remaining_fraction))?;
        let used_pct = (1.0 - bucket.remaining_fraction).clamp(0.0, 1.0) * 100.0;
        Some(format!("{name} {used_pct:.0}%"))
    }

    /// Render the unified `/usage` page text (first line `"Usage"` is the page
    /// heading read by `popup_title_and_body`). The rows are laid out at the
    /// width `terminal_width` holds — the modal's content width, which the
    /// modal gives the page's text — and at [`hrdr_agent::PAGE_ROW_COLS`]
    /// before the first frame has measured it.
    pub(crate) fn render_usage_page(&self) -> String {
        hrdr_agent::render_usage_page(
            &self.panes,
            &self.provider_usage,
            self.provider_usage_loading,
            self.glyphs.is_ascii(),
            now_unix_secs(),
            self.usage_page_cols() as usize,
        )
    }

    /// The row width the `/usage` page lays out at: the measured terminal's
    /// modal content width, or [`hrdr_agent::PAGE_ROW_COLS`] before the first
    /// frame has measured it.
    pub(crate) fn usage_page_cols(&self) -> u32 {
        match self.terminal_width as usize {
            0 => hrdr_agent::PAGE_ROW_COLS as u32,
            width => width as u32,
        }
    }
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The quota pools a snapshot's billing carries: none for prepaid and metered.
fn quota_pools(billing: &hrdr_app::ProviderBilling) -> &[hrdr_app::QuotaPool] {
    match billing {
        hrdr_app::ProviderBilling::Subscription { pools, .. }
        | hrdr_app::ProviderBilling::Acp { pools, .. } => pools,
        hrdr_app::ProviderBilling::Prepaid { .. } | hrdr_app::ProviderBilling::Metered => &[],
    }
}

/// The native bar's badge for a plan tier and its pools: the tier, the first
/// two meters with a share used, and the worst trouble, joined by ` · `.
/// `None` when there is nothing to show. `now` decides which pools have
/// lapsed.
fn pools_badge(tier: Option<&str>, pools: &[hrdr_app::QuotaPool], now: u64) -> Option<String> {
    // An unavailable pool's meters are left off, as hudr leaves off the
    // buckets they become (`hrdr_app::quota_from_pools`), and so is a lapsed one,
    // whose exhaustion has reset.
    let pools: Vec<&hrdr_app::QuotaPool> = pools
        .iter()
        .filter(|p| p.state != Some(hrdr_app::QuotaPoolState::Unavailable) && !p.lapsed(now))
        .collect();
    let summary = pools
        .iter()
        .flat_map(|pool| &pool.meters)
        .filter_map(|m| {
            m.percent_used()
                .map(|pct| format!("{} {pct:.0}%", m.display_label()))
        })
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let parts: Vec<&str> = [
        tier.filter(|t| !t.trim().is_empty()),
        Some(summary.as_str()).filter(|s| !s.is_empty()),
        worst_quota_status(&pools),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The worst trouble any pool reports, as the word the status bar shows: an
/// exhausted pool, else the worst meter status past `ok`. `None` when nothing
/// is wrong; an unknown status is neutral and never counts.
fn worst_quota_status(pools: &[&hrdr_app::QuotaPool]) -> Option<&'static str> {
    if pools
        .iter()
        .any(|p| p.state == Some(hrdr_app::QuotaPoolState::Exhausted))
    {
        return Some("exhausted");
    }
    let statuses = || {
        pools
            .iter()
            .flat_map(|p| &p.meters)
            .filter_map(|m| m.status)
    };
    if statuses().any(|s| s == hrdr_app::QuotaMeterStatus::Exceeded) {
        Some("exceeded")
    } else if statuses().any(|s| s == hrdr_app::QuotaMeterStatus::Warning) {
        Some("warning")
    } else {
        None
    }
}

#[cfg(test)]
mod quota_status_tests {
    use super::*;

    fn pool(
        state: Option<hrdr_app::QuotaPoolState>,
        statuses: &[hrdr_app::QuotaMeterStatus],
    ) -> hrdr_app::QuotaPool {
        hrdr_app::QuotaPool {
            id: "plan".to_string(),
            label: None,
            description: None,
            url: None,
            state,
            meters: statuses
                .iter()
                .map(|&status| hrdr_app::QuotaMeter {
                    id: "m".to_string(),
                    status: Some(status),
                    ..Default::default()
                })
                .collect(),
        }
    }

    #[test]
    fn the_worst_quota_status_ranks_exhausted_over_exceeded_over_warning_and_ignores_unknown() {
        use hrdr_app::QuotaMeterStatus::{
            Exceeded,
            Ok,
            Unknown,
            Warning,
        };
        use hrdr_app::QuotaPoolState::{
            Available,
            Exhausted,
        };
        assert_eq!(
            worst_quota_status(&[&pool(Some(Available), &[Warning, Exceeded, Ok])]),
            Some("exceeded")
        );
        assert_eq!(
            worst_quota_status(&[
                &pool(Some(Available), &[Warning]),
                &pool(Some(Exhausted), &[Ok])
            ]),
            Some("exhausted")
        );
        assert_eq!(
            worst_quota_status(&[&pool(Some(Available), &[Ok, Warning])]),
            Some("warning")
        );
        assert_eq!(
            worst_quota_status(&[&pool(Some(Available), &[Unknown])]),
            None
        );
        assert_eq!(worst_quota_status(&[&pool(Some(Available), &[Ok])]), None);
    }

    /// A pool whose state the source did not report is neither in trouble nor
    /// disabled: its meters count on the bar. The page's half is
    /// `a_pool_of_unknown_state_names_no_state_on_the_page` in hrdr-agent.
    #[test]
    fn a_pool_of_unknown_state_is_neutral_on_the_bar() {
        use hrdr_app::QuotaMeterStatus::Ok;
        let unknown = hrdr_app::QuotaPool {
            meters: vec![hrdr_app::QuotaMeter {
                id: "quota".to_string(),
                used_pct: Some(70.0),
                ..Default::default()
            }],
            ..pool(None, &[Ok])
        };
        assert_eq!(worst_quota_status(&[&unknown]), None);
        assert_eq!(
            pools_badge(None, std::slice::from_ref(&unknown), 0).as_deref(),
            Some("quota 70%")
        );
        let buckets =
            hrdr_app::quota_from_pools(std::slice::from_ref(&unknown), 0).expect("a bucket");
        assert!(!buckets["quota"].disabled, "unknown is not unavailable");

        let unavailable = hrdr_app::QuotaPool {
            state: Some(hrdr_app::QuotaPoolState::Unavailable),
            ..unknown.clone()
        };
        assert_eq!(
            pools_badge(None, std::slice::from_ref(&unavailable), 0),
            None
        );
        let buckets =
            hrdr_app::quota_from_pools(std::slice::from_ref(&unavailable), 0).expect("a bucket");
        assert!(buckets["quota"].disabled);
    }

    /// An exhausted pool shows on the bar and the badge until its reset time,
    /// and on neither from then on. The page's half is
    /// `an_exhausted_pool_leaves_the_page_once_it_resets` in hrdr-agent.
    #[test]
    fn an_exhausted_pool_leaves_the_bar_once_it_resets() {
        let spent = hrdr_app::QuotaPool {
            id: "5_hour".to_string(),
            label: Some("5 hour".to_string()),
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Exhausted),
            meters: vec![hrdr_app::QuotaMeter {
                id: "5_hour".to_string(),
                label: Some("5 hour".to_string()),
                used_pct: Some(100.0),
                resets_at: Some(1_000),
                ..Default::default()
            }],
        };
        let pools = std::slice::from_ref(&spent);

        let buckets = hrdr_app::quota_from_pools(pools, 999).expect("spent until 1000");
        assert_eq!(buckets["5_hour"].remaining_fraction, 0.0);
        assert_eq!(buckets["5_hour"].reset_in_seconds, Some(1));
        assert_eq!(
            pools_badge(None, pools, 999).as_deref(),
            Some("5 hour 100% · exhausted")
        );

        assert_eq!(
            hrdr_app::quota_from_pools(pools, 1_000),
            None,
            "reset at 1000"
        );
        assert_eq!(pools_badge(None, pools, 1_000), None);
    }
}
